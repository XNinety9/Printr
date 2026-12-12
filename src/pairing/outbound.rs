//! Ce qui part vers les pairs : la boîte d'envoi, ses renvois, et l'envoi d'un ticket.
//!
//! Chaque message à publier est une ligne de `PairingData::outbox`, son enveloppe dans un fichier à
//! part (`pairing/outbox/<id>`). Un ticket est republié tant que son destinataire n'a pas répondu
//! (« Delivery » dans docs/design/pairing.md) ; les autres messages, seulement si la publication a
//! échoué.

use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use super::messages::{Payload, new_id};
use super::{Exchange, Peer, crypto, ntfy};
use crate::blocks::{Ctx, Silent, Ticket};
use crate::layout::Layout;
use crate::server::App;
use crate::store::{HistoryEntry, Store};

/// Un ticket non acquitté au bout de ce délai est abandonné.
const TICKET_DAYS: i64 = 3;
/// Un autre message dont la publication échoue est abandonné au bout de ce délai.
const ONCE_HOURS: i64 = 24;
/// Délai entre deux publications d'un Hello, tant que l'invitation n'a pas de réponse.
const HELLO_HOURS: i64 = 6;
/// Enveloppe publiée, au plus : la pièce jointe la plus lourde qu'accepte ntfy.sh sans compte.
pub const MAX_PUBLISHED: usize = 2 * 1024 * 1024 - 4096;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Republié jusqu'à l'accusé de réception.
    Ticket,
    /// Publié une fois (republié seulement en cas d'échec).
    Once,
    /// Republié toutes les `HELLO_HOURS` heures, tant que l'invitation utilisée n'a pas de réponse.
    Hello,
}

/// Un message qui attend d'être publié.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Outgoing {
    pub id: String,
    pub kind: Kind,
    /// Le pair destinataire ; `None` pour un message de jumelage (sujet de rendez-vous).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    pub server: String,
    pub topic: String,
    pub created: DateTime<Utc>,
    pub next_try: DateTime<Utc>,
    #[serde(default)]
    pub attempts: u32,
    pub expires: DateTime<Utc>,
    /// Identifiant de protocole du ticket envoyé (`Kind::Ticket`) : son accusé de réception le cite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Dossier des fichiers du jumelage (`outbox`, `inbox`).
pub fn dir(kind: &str) -> Option<PathBuf> {
    crate::store::data_dir().map(|d| d.join("pairing").join(kind))
}

/// Fichier d'un message : l'identifiant ne contient que des caractères base32 en minuscules.
pub fn file(kind: &str, id: &str) -> Option<PathBuf> {
    let valid = !id.is_empty() && id.len() <= 64 && id.chars().all(|c| matches!(c, 'a'..='z' | '2'..='7'));
    valid.then(|| dir(kind)).flatten().map(|d| d.join(id))
}

pub fn save_file(kind: &str, id: &str, text: &str) -> Result<()> {
    let path = file(kind, id).context("identifiant de message invalide")?;
    std::fs::create_dir_all(path.parent().expect("dossier"))?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

pub fn load_file(kind: &str, id: &str) -> Option<String> {
    std::fs::read_to_string(file(kind, id)?).ok()
}

pub fn remove_file(kind: &str, id: &str) {
    if let Some(path) = file(kind, id) {
        let _ = std::fs::remove_file(path);
    }
}

/// Met un message dans la boîte d'envoi (à enregistrer par l'appelant, qui réveille ensuite le
/// service).
pub fn enqueue(
    store: &mut Store,
    kind: Kind,
    peer: Option<&str>,
    server: &str,
    topic: &str,
    envelope: &str,
    message: Option<&str>,
) -> Result<String> {
    ensure!(
        envelope.len() <= MAX_PUBLISHED,
        "{}",
        tr!("ticket trop lourd pour être envoyé", "ticket too heavy to send")
    );
    let id = new_id();
    save_file("outbox", &id, envelope)?;
    let now = Utc::now();
    let expires = match kind {
        Kind::Ticket => now + Duration::days(TICKET_DAYS),
        Kind::Once => now + Duration::hours(ONCE_HOURS),
        Kind::Hello => now + Duration::hours(super::handshake::INVITATION_HOURS),
    };
    store.data.pairing.outbox.push(Outgoing {
        id: id.clone(),
        kind,
        peer: peer.map(str::to_owned),
        server: server.to_owned(),
        topic: topic.to_owned(),
        created: now,
        next_try: now,
        attempts: 0,
        expires,
        message: message.map(str::to_owned),
    });
    Ok(id)
}

/// Chiffre un message pour un pair et le met dans la boîte d'envoi.
pub fn send(store: &mut Store, peer: &Peer, payload: &Payload, kind: Kind) -> Result<String> {
    let me = store.data.pairing.identity()?.fingerprint();
    let envelope = crypto::seal_envelope(&peer.key()?, &me, &peer.id, &payload.to_value())?;
    let message = (kind == Kind::Ticket).then(|| payload.id());
    enqueue(store, kind, Some(&peer.id), &peer.server, &peer.topic_out, &envelope, message)
}

/// Retire de la boîte d'envoi (un ticket acquitté, les messages d'un pair révoqué…).
pub fn remove(store: &mut Store, keep: impl Fn(&Outgoing) -> bool) {
    store.data.pairing.outbox.retain(|o| {
        let kept = keep(o);
        if !kept {
            remove_file("outbox", &o.id);
        }
        kept
    });
}

/// Laboratoire (`scripts/labo-jumelage.sh`, `PRINTR_PAIRING_LAB=1`) : les délais en minutes passent
/// en secondes, pour voir les renvois en quelques minutes.
fn minutes(n: i64) -> Duration {
    if std::env::var("PRINTR_PAIRING_LAB").is_ok_and(|v| v == "1") {
        Duration::seconds(n)
    } else {
        Duration::minutes(n)
    }
}

/// Prochain essai d'un ticket après `attempts` publications : 15 min, 1 h, 3 h, puis toutes les 6 h.
fn ticket_delay(attempts: u32) -> Duration {
    match attempts {
        0 => Duration::zero(),
        1 => minutes(15),
        2 => minutes(60),
        3 => minutes(180),
        _ => minutes(360),
    }
}

/// Après un échec de publication : une minute, puis de plus en plus, jusqu'à dix minutes.
fn failure_delay(attempts: u32) -> Duration {
    Duration::minutes(i64::from(attempts.clamp(1, 10)))
}

/// Publie ce qui est dû. `client` donne le client ntfy d'un serveur.
pub fn publish_due(app: &App, client: &dyn Fn(&str) -> ntfy::Server) {
    let now = Utc::now();
    let due: Vec<Outgoing> = {
        let mut store = app.lock_store();
        // Abandonnés : un ticket jamais acquitté est noté dans l'historique.
        let expired: Vec<Outgoing> = store.data.pairing.outbox.iter().filter(|o| o.expires <= now).cloned().collect();
        for o in &expired {
            if o.kind == Kind::Ticket {
                give_up(&mut store, o);
            }
        }
        if !expired.is_empty() {
            remove(&mut store, |o| o.expires > now);
            let _ = store.save();
        }
        store.data.pairing.outbox.iter().filter(|o| o.next_try <= now).cloned().collect()
    };
    for item in due {
        let Some(envelope) = load_file("outbox", &item.id) else {
            let mut store = app.lock_store();
            remove(&mut store, |o| o.id != item.id);
            let _ = store.save();
            continue;
        };
        let result = client(&item.server).publish(&item.topic, &envelope);
        let mut store = app.lock_store();
        let Some(o) = store.data.pairing.outbox.iter_mut().find(|o| o.id == item.id) else { continue };
        match result {
            Ok(_) => {
                o.attempts += 1;
                match o.kind {
                    Kind::Ticket => o.next_try = Utc::now() + ticket_delay(o.attempts),
                    Kind::Hello => o.next_try = Utc::now() + minutes(HELLO_HOURS * 60),
                    Kind::Once => {
                        let id = o.id.clone();
                        remove(&mut store, |o| o.id != id);
                    }
                }
            }
            Err(e) => {
                o.attempts += 1;
                let wait = match e.downcast_ref::<ntfy::RateLimited>() {
                    Some(ntfy::RateLimited(Some(seconds))) => Duration::seconds(*seconds as i64 + 1),
                    _ => failure_delay(o.attempts),
                };
                o.next_try = Utc::now() + wait;
                eprintln!("{}", tr!("jumelage : envoi reporté ({e:#})", "pairing: sending postponed ({e:#})"));
            }
        }
        let _ = store.save();
    }
}

/// Un ticket jamais acquitté : l'historique de l'expéditeur le dit.
fn give_up(store: &mut Store, o: &Outgoing) {
    let (Some(peer_id), Some(message)) = (&o.peer, &o.message) else { return };
    let name = store.data.pairing.peers.iter().find(|p| &p.id == peer_id).map(|p| p.name.clone());
    if let Some(entry) = sent_entry(store, peer_id, message)
        && entry.pairing.as_ref().is_some_and(|x| x.status.is_none())
    {
        entry.ok = false;
        let name = name.unwrap_or_else(|| peer_id.clone());
        entry.errors.insert(0, tr!("non remis à {name}", "not delivered to {name}"));
    }
}

/// L'entrée d'historique d'un ticket envoyé à `peer`.
pub fn sent_entry<'a>(store: &'a mut Store, peer: &str, message: &str) -> Option<&'a mut HistoryEntry> {
    store
        .data
        .history
        .iter_mut()
        .rev()
        .find(|e| e.pairing.as_ref().is_some_and(|x| x.sent && x.peer == peer && x.message == message))
}

/// Ce qu'on donne à l'expéditeur après un envoi.
pub struct Sent {
    pub message: String,
    pub errors: Vec<String>,
}

/// Construit un ticket pour l'imprimante de `peer_id`, le chiffre et le met dans la boîte
/// d'envoi ; l'historique le note comme envoyé.
pub fn send_ticket(
    app: &App,
    peer_id: &str,
    ticket: &Ticket,
    by: &str,
    user_id: Option<&str>,
    label: &str,
    reply_to: Option<String>,
) -> Result<Sent> {
    let peer = {
        let store = app.lock_store();
        let peer = store.data.pairing.peers.iter().find(|p| p.id == peer_id).cloned();
        peer.context(tr!("instance jumelée inconnue", "unknown paired instance"))?
    };
    if let Some(allowed) = &peer.senders
        && !user_id.is_some_and(|me| allowed.iter().any(|a| a == me))
    {
        bail!("{}", tr!("tu ne peux pas envoyer de ticket à {}", "you cannot send tickets to {}", peer.name));
    }
    if let Some(refused) = app.quota_message(by) {
        bail!("{refused}");
    }
    let layout = layout_for(&peer);
    let (mut doc, reports) = layout.apply(|| ticket.build(&Ctx::web(false), &mut Silent));
    // La coupe finale fait partie du ticket : le destinataire imprime ce qu'il reçoit, tel quel.
    if ticket.cut && !doc.ends_with_cut() {
        doc.feed(3).cut();
    }
    let wire = layout.apply(|| doc.to_wire())?;
    let errors: Vec<String> =
        reports.iter().filter_map(|r| r.error.as_ref().map(|e| format!("{} : {e}", r.label))).collect();
    let message = new_id();
    // Une planification part au nom de son auteur : « planification » ne dirait rien à l'autre.
    let from = match user_id {
        Some(id) if by == "planification" => app.lock_store().user(id).map(|u| u.name.clone()),
        _ => None,
    }
    .unwrap_or_else(|| by.to_owned());
    let payload = Payload::Ticket {
        id: message.clone(),
        sent: Utc::now(),
        from,
        label: label.to_owned(),
        doc: wire,
        reply_to: reply_to.clone(),
    };
    let preview = layout.apply(|| crate::store::save_preview(&doc.to_json()));
    let mut store = app.lock_store();
    // Une réponse : le libellé du ticket reçu de ce pair, pour l'historique.
    let reply_label = reply_to.as_ref().and_then(|m| {
        store.data.history.iter().rev().find_map(|e| {
            let x = e.pairing.as_ref()?;
            (!x.sent && x.peer == peer_id && &x.message == m).then(|| e.label.clone())
        })
    });
    // Le pair a pu être révoqué pendant la construction.
    let peer = store.data.pairing.peers.iter().find(|p| p.id == peer_id).cloned().context("instance révoquée")?;
    send(&mut store, &peer, &payload, Kind::Ticket)?;
    store.record(HistoryEntry {
        preview,
        queued: None,
        printed_at: None,
        at: Utc::now(),
        by: by.to_owned(),
        label: label.to_owned(),
        ok: true,
        errors: errors.clone(),
        blocks: ticket.blocks.iter().map(|b| b.name().to_owned()).collect(),
        paper_mm: None,
        pairing: Some(Exchange {
            peer: peer.id.clone(),
            name: peer.name.clone(),
            sent: true,
            message: message.clone(),
            status: None,
            until: None,
            reason: None,
            reply_to: reply_label,
        }),
    });
    store.save()?;
    drop(store);
    super::service::wake();
    Ok(Sent { message, errors })
}

/// La mise en page de l'imprimante d'un pair.
pub fn layout_for(peer: &Peer) -> Layout {
    let here = Layout::current();
    Layout {
        lang: crate::i18n::Lang::parse(&peer.caps.lang).unwrap_or(here.lang),
        paper_dots: peer.caps.paper_dots,
        pc850: peer.caps.codepage == 850,
        plain_headers: peer.caps.plain_headers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays() {
        let total: i64 = (0..12).map(|n| ticket_delay(n).num_minutes()).sum();
        // Environ douze publications en trois jours, au pire : bien en deçà des 250 par jour.
        assert!(total < TICKET_DAYS * 24 * 60);
        assert_eq!(failure_delay(0), Duration::minutes(1));
        assert_eq!(failure_delay(50), Duration::minutes(10));
    }

    #[test]
    fn file_names() {
        assert!(file("outbox", "abc234").is_some() || crate::store::data_dir().is_none());
        assert!(file("outbox", "../etc").is_none());
        assert!(file("outbox", "ABC").is_none());
        assert!(file("outbox", "").is_none());
    }
}
