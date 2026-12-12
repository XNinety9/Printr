//! Les actions de l'administrateur sur le jumelage, appelées par l'API (`server.rs`) : nommer
//! l'instance, inviter, utiliser une invitation, accepter ou refuser une demande, régler et
//! révoquer un pair, valider un ticket reçu. Et ce que l'appli en montre.

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use super::messages::{Payload, new_id};
use super::outbound::{self, Kind};
use super::service::{self, local_caps};
use super::{Rules, clean_name, crypto, handshake, inbound, rules};
use crate::server::App;

fn require_name(app: &App) -> Result<String> {
    let name = app.lock_store().data.pairing.name.clone();
    ensure!(
        !name.is_empty(),
        "{}",
        tr!("donne d'abord un nom à cette instance (« Maison »…)", "first give this instance a name (\"Home\"…)")
    );
    Ok(name)
}

/// L'état du jumelage, pour l'administrateur.
pub fn snapshot(app: &App) -> Result<Value> {
    let mut store = app.lock_store();
    let fresh = store.data.pairing.identity.is_none();
    let fingerprint = store.data.pairing.identity()?.fingerprint();
    if fresh {
        store.save()?;
    }
    let p = &store.data.pairing;
    Ok(json!({
        "enabled": service::enabled(),
        "name": p.name,
        "fingerprint": crypto::display_fingerprint(&fingerprint),
        "server": service::configured_server(),
        "peers": p.peers.iter().map(|peer| json!({
            "id": peer.id,
            "fingerprint": crypto::display_fingerprint(&peer.id),
            "name": peer.name,
            "server": peer.server,
            "paired_at": peer.paired_at,
            "last_seen": peer.last_seen,
            "caps": peer.caps,
            "rules": peer.rules,
            "senders": peer.senders,
            "pending": p.outbox.iter().filter(|o| o.kind == Kind::Ticket && o.peer.as_deref() == Some(&peer.id)).count(),
        })).collect::<Vec<_>>(),
        "invitations": p.invitations.iter().map(|i| json!({
            "id": i.id, "code": i.code, "server": i.server, "created": i.created, "expires": i.expires,
        })).collect::<Vec<_>>(),
        "requests": p.requests.iter().map(|r| json!({
            "invitation": r.invitation,
            "fingerprint": r.fingerprint,
            "display_fingerprint": crypto::display_fingerprint(&r.fingerprint),
            "name": r.name,
            "check": r.check,
            "received": r.received,
            "already_paired": p.peers.iter().any(|peer| peer.id == r.fingerprint),
        })).collect::<Vec<_>>(),
        "joining": p.joining.iter().map(|j| json!({
            "topic": j.topic,
            "fingerprint": crypto::display_fingerprint(&j.fingerprint),
            "check": j.check,
            "started": j.started,
            "expires": j.expires,
        })).collect::<Vec<_>>(),
        "inbox": p.inbox.iter().map(|h| json!({
            "id": h.id, "peer": h.peer, "name": h.name, "from": h.from, "label": h.label,
            "received": h.received, "until": h.until, "approval": h.approval,
        })).collect::<Vec<_>>(),
    }))
}

/// Les pairs à qui ce compte peut envoyer des tickets, pour le composeur.
pub fn peers_for(app: &App, user_id: Option<&str>) -> Value {
    let store = app.lock_store();
    let peers: Vec<Value> = store
        .data
        .pairing
        .peers
        .iter()
        .filter(|p| p.senders.as_ref().is_none_or(|s| user_id.is_some_and(|me| s.iter().any(|a| a == me))))
        .map(|p| {
            json!({
                "id": p.id,
                "name": p.name,
                "paper_dots": p.caps.paper_dots,
                "timezone": p.caps.timezone,
                "printer": p.caps.printer,
                "last_seen": p.last_seen,
                "quiet": rules::quiet_until(&p.rules, &chrono::Local::now()).is_some(),
            })
        })
        .collect();
    json!({ "enabled": service::enabled(), "name": store.data.pairing.name, "peers": peers })
}

pub fn set_name(app: &App, name: &str) -> Result<()> {
    let name = clean_name(name).context(tr!("nom vide", "empty name"))?;
    let mut store = app.lock_store();
    store.data.pairing.name = name;
    store.save()
}

fn require_enabled() -> Result<()> {
    ensure!(
        service::enabled(),
        "{}",
        tr!("le jumelage est désactivé (PRINTR_PAIRING=off)", "pairing is off (PRINTR_PAIRING=off)")
    );
    Ok(())
}

/// Crée une invitation, sur le serveur configuré ici.
pub fn invite(app: &App) -> Result<handshake::Invitation> {
    require_enabled()?;
    require_name(app)?;
    let mut store = app.lock_store();
    let identity = store.data.pairing.identity()?;
    let invitation = handshake::invite(&identity, &service::configured_server(), Utc::now())?;
    store.data.pairing.invitations.push(invitation.clone());
    store.save()?;
    drop(store);
    service::topics_changed();
    Ok(invitation)
}

pub fn cancel_invitation(app: &App, id: &str) -> Result<()> {
    let mut store = app.lock_store();
    let before = store.data.pairing.invitations.len();
    store.data.pairing.invitations.retain(|i| i.id != id);
    ensure!(store.data.pairing.invitations.len() < before, "{}", tr!("invitation introuvable", "invitation not found"));
    store.data.pairing.requests.retain(|r| r.invitation != id);
    store.save()?;
    drop(store);
    service::topics_changed();
    Ok(())
}

/// Utilise une invitation reçue : le Hello part, et on attend la réponse.
pub fn join(app: &App, code: &str) -> Result<handshake::Joining> {
    require_enabled()?;
    let name = require_name(app)?;
    let caps = local_caps(app);
    let mut store = app.lock_store();
    let identity = store.data.pairing.identity()?;
    let joining = handshake::join(&identity, code, &name, caps, Utc::now())?;
    if store.data.pairing.joining.iter().any(|j| j.topic == joining.topic) {
        bail!("{}", tr!("invitation déjà utilisée ici", "invitation already used here"));
    }
    outbound::enqueue(&mut store, Kind::Hello, None, &joining.server, &joining.topic, &joining.hello_sealed, None)?;
    store.data.pairing.joining.push(joining.clone());
    store.save()?;
    drop(store);
    service::topics_changed();
    Ok(joining)
}

pub fn cancel_join(app: &App, topic: &str) -> Result<()> {
    let mut store = app.lock_store();
    store.data.pairing.joining.retain(|j| j.topic != topic);
    outbound::remove(&mut store, |o| !(o.kind == Kind::Hello && o.topic == topic));
    store.save()?;
    drop(store);
    service::topics_changed();
    Ok(())
}

/// Accepte une demande : le pair est créé, et la réponse part sur le sujet de rendez-vous.
pub fn accept(app: &App, invitation: &str, fingerprint: &str) -> Result<String> {
    require_enabled()?;
    let name = require_name(app)?;
    let caps = local_caps(app);
    let mut store = app.lock_store();
    let pairing = &store.data.pairing;
    let inv = pairing.invitations.iter().find(|i| i.id == invitation).cloned();
    let inv = inv.context(tr!("invitation introuvable ou expirée", "invitation not found or expired"))?;
    let request = pairing.requests.iter().find(|r| r.invitation == invitation && r.fingerprint == fingerprint).cloned();
    let request = request.context(tr!("demande introuvable", "request not found"))?;
    let identity = store.data.pairing.identity()?;
    let (peer, accept) = handshake::accept(&inv, &request, &identity, &name, caps.clone(), Utc::now())?;
    outbound::enqueue(&mut store, Kind::Once, None, &inv.server, &inv.id, &accept, None)?;
    let pairing = &mut store.data.pairing;
    pairing.peers.retain(|p| p.id != peer.id);
    let peer_name = peer.name.clone();
    pairing.peers.push(peer);
    // Une invitation ne sert qu'une fois.
    pairing.invitations.retain(|i| i.id != invitation);
    pairing.requests.retain(|r| r.invitation != invitation);
    store.save()?;
    drop(store);
    eprintln!("{}", tr!("jumelage : jumelé avec « {peer_name} »", "pairing: paired with \"{peer_name}\""));
    service::topics_changed();
    Ok(peer_name)
}

pub fn reject_request(app: &App, invitation: &str, fingerprint: &str) -> Result<()> {
    let mut store = app.lock_store();
    store.data.pairing.requests.retain(|r| !(r.invitation == invitation && r.fingerprint == fingerprint));
    store.save()
}

/// Ce qu'on peut changer sur un pair ; un champ absent n'est pas modifié.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PeerUpdate {
    #[serde(default)]
    pub rules: Option<Rules>,
    /// `null` : tous les comptes ; une liste : ces comptes seulement.
    #[serde(default, with = "double_option")]
    pub senders: Option<Option<Vec<String>>>,
}

/// Distingue un champ absent (`None`) d'un champ à `null` (`Some(None)`).
mod double_option {
    use serde::{Deserialize, Deserializer};

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
        Option::<T>::deserialize(d).map(Some)
    }
}

pub fn update_peer(app: &App, id: &str, update: PeerUpdate) -> Result<()> {
    if let Some(r) = &update.rules {
        for time in [&r.quiet_from, &r.quiet_to].into_iter().flatten() {
            ensure!(rules::parse_time(time).is_some(), "{}", tr!("heure invalide : {time}", "invalid time: {time}"));
        }
        ensure!(
            r.quiet_from.is_some() == r.quiet_to.is_some(),
            "{}",
            tr!("heures calmes incomplètes", "incomplete quiet hours")
        );
    }
    let mut store = app.lock_store();
    if let Some(Some(senders)) = &update.senders {
        for s in senders {
            ensure!(store.user(s).is_some(), "{}", tr!("compte inconnu : {s}", "unknown account: {s}"));
        }
    }
    let peer = store.data.pairing.peers.iter_mut().find(|p| p.id == id);
    let peer = peer.context(tr!("instance jumelée inconnue", "unknown paired instance"))?;
    if let Some(rules) = update.rules {
        peer.rules = rules;
    }
    if let Some(senders) = update.senders {
        peer.senders = senders;
    }
    store.save()
}

/// Met fin au jumelage avec un pair, et le lui dit.
pub fn revoke(app: &App, id: &str) -> Result<()> {
    let mut store = app.lock_store();
    let peer = store.data.pairing.peers.iter().find(|p| p.id == id).cloned();
    let peer = peer.context(tr!("instance jumelée inconnue", "unknown paired instance"))?;
    let me = store.data.pairing.identity()?.fingerprint();
    let revoke = Payload::Revoke { id: new_id(), sent: Utc::now() };
    let envelope = crypto::seal_envelope(&peer.key()?, &me, &peer.id, &revoke.to_value())?;
    inbound::forget(&mut store, &peer.id);
    // Publié sans pair : il vient d'être oublié.
    outbound::enqueue(&mut store, Kind::Once, None, &peer.server, &peer.topic_out, &envelope, None)?;
    store.save()?;
    drop(store);
    service::topics_changed();
    Ok(())
}

pub fn approve(app: &App, ticket: &str) -> Result<()> {
    inbound::release(app, ticket)
}

pub fn reject_ticket(app: &App, ticket: &str) -> Result<()> {
    inbound::reject(app, ticket)
}
