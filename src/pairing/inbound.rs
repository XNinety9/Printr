//! Ce qui arrive sur nos sujets : les demandes de jumelage, les réponses à nos invitations, et les
//! messages des pairs (« Recipient side » dans docs/design/pairing.md).

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Local, Utc};
use serde::{Deserialize, Serialize};

use super::crypto::Freshness;
use super::messages::{Parsed, Payload, Reason, Status, new_id};
use super::outbound::{self, Kind};
use super::{Exchange, PairingData, Peer, crypto, handshake, ntfy, rules};
use crate::doc::Doc;
use crate::server::{App, Built};
use crate::store::Store;

/// Un ticket reçu qui attend : la fin des heures calmes, ou la validation d'un administrateur. Ses
/// opérations sont dans `pairing/inbox/<id>`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Held {
    /// Identifiant de protocole du ticket.
    pub id: String,
    /// Le pair qui l'a envoyé, et son nom.
    pub peer: String,
    pub name: String,
    /// Le compte qui l'a envoyé, chez lui.
    pub from: String,
    pub label: String,
    pub received: DateTime<Utc>,
    /// Heures calmes : imprimé à cette heure-là.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,
    /// Attend la validation d'un administrateur.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub approval: bool,
    /// Réponse à l'un de nos tickets : son libellé.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

enum Target {
    Invitation(String),
    Joining(String),
    Peer(String),
}

fn target(pairing: &PairingData, server: &str, topic: &str) -> Option<Target> {
    if let Some(peer) = pairing.peers.iter().find(|p| p.server == server && p.topic_in == topic) {
        return Some(Target::Peer(peer.id.clone()));
    }
    if pairing.invitations.iter().any(|i| i.server == server && i.id == topic) {
        return Some(Target::Invitation(topic.to_owned()));
    }
    if pairing.joining.iter().any(|j| j.server == server && j.topic == topic) {
        return Some(Target::Joining(topic.to_owned()));
    }
    None
}

/// Un message arrivé sur l'un de nos sujets de `client`.
pub fn handle(app: &App, client: &ntfy::Server, message: &ntfy::Message) {
    let target = target(&app.lock_store().data.pairing, client.base(), &message.topic);
    let Some(target) = target else { return };
    let text = match client.content(message) {
        Ok(text) => text,
        Err(e) => {
            eprintln!("{}", tr!("jumelage : message illisible ({e:#})", "pairing: unreadable message ({e:#})"));
            return;
        }
    };
    let result = match target {
        Target::Invitation(id) => on_hello(app, &id, &text),
        Target::Joining(topic) => on_accept(app, &topic, &text),
        Target::Peer(id) => on_envelope(app, &id, &text),
    };
    if let Err(e) = result {
        eprintln!("{}", tr!("jumelage : {e:#}", "pairing: {e:#}"));
    }
}

/// Une demande sur l'une de nos invitations (ou notre propre Accept, relu : ignoré).
fn on_hello(app: &App, invitation: &str, text: &str) -> Result<()> {
    let mut store = app.lock_store();
    let Some(inv) = store.data.pairing.invitations.iter().find(|i| i.id == invitation).cloned() else {
        return Ok(());
    };
    let Ok(request) = handshake::open_hello(&inv, text, Utc::now()) else { return Ok(()) };
    let pairing = &mut store.data.pairing;
    // Le même Hello, republié : déjà noté.
    if pairing.requests.iter().any(|r| r.invitation == request.invitation && r.fingerprint == request.fingerprint) {
        return Ok(());
    }
    eprintln!(
        "{}",
        tr!(
            "jumelage : « {} » demande à se jumeler (code {})",
            "pairing: \"{}\" asks to pair (code {})",
            request.name,
            request.check
        )
    );
    pairing.requests.push(request);
    store.save()
}

/// La réponse de l'instance qui nous a invités (ou notre propre Hello, relu : ignoré).
fn on_accept(app: &App, topic: &str, text: &str) -> Result<()> {
    let mut store = app.lock_store();
    let Some(joining) = store.data.pairing.joining.iter().find(|j| j.topic == topic).cloned() else {
        return Ok(());
    };
    let identity = store.data.pairing.identity()?;
    let Ok(peer) = handshake::finish(&joining, &identity, text, Utc::now()) else { return Ok(()) };
    eprintln!("{}", tr!("jumelage : jumelé avec « {} »", "pairing: paired with \"{}\"", peer.name));
    let pairing = &mut store.data.pairing;
    pairing.peers.retain(|p| p.id != peer.id);
    pairing.peers.push(peer);
    pairing.joining.retain(|j| j.topic != topic);
    outbound::remove(&mut store, |o| !(o.peer.is_none() && o.topic == topic));
    store.save()?;
    drop(store);
    super::service::topics_changed();
    Ok(())
}

fn ack(
    ticket: &str,
    status: Status,
    at: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    reason: Option<Reason>,
) -> Payload {
    Payload::Ack { id: new_id(), sent: Utc::now(), ticket: ticket.to_owned(), status, at, until, reason }
}

/// Un message d'un pair.
fn on_envelope(app: &App, peer_id: &str, text: &str) -> Result<()> {
    let mut store = app.lock_store();
    let me = store.data.pairing.identity()?.fingerprint();
    let Some(index) = store.data.pairing.peers.iter().position(|p| p.id == peer_id) else { return Ok(()) };
    let key = store.data.pairing.peers[index].key()?;
    // Pas pour nous, ou abîmé : ignoré sans réponse.
    let Ok(value) = crypto::open_envelope(&key, peer_id, &me, text) else { return Ok(()) };
    let Ok(parsed) = Payload::parse(value) else { return Ok(()) };
    let now = Utc::now();
    let peer = &mut store.data.pairing.peers[index];
    peer.last_seen = Some(now);
    let (id, sent) = match &parsed {
        Parsed::Known(p) => (p.id().to_owned(), p.sent()),
        Parsed::Unknown { id, sent, .. } => (id.clone(), *sent),
    };
    let fresh = peer.seen.check(&id, sent, now);
    let peer = peer.clone();
    match (parsed, fresh) {
        (_, Freshness::Stale) => {}
        // Renvoyé par l'expéditeur (notre accusé s'est perdu) : on redit où il en est.
        (Parsed::Known(Payload::Ticket { id, .. }), Freshness::Duplicate) => {
            let reply = current_status(&store, &peer.id, &id);
            outbound::send(&mut store, &peer, &reply, Kind::Once)?;
        }
        (_, Freshness::Duplicate) => {}
        (Parsed::Unknown { id, kind, .. }, Freshness::New) => {
            eprintln!("{}", tr!("jumelage : message « {kind} » inconnu", "pairing: unknown \"{kind}\" message"));
            outbound::send(&mut store, &peer, &Payload::refused(&id, Reason::Unsupported), Kind::Once)?;
        }
        (Parsed::Known(Payload::Ticket { id, from, label, doc, reply_to, .. }), Freshness::New) => {
            // Une réponse à l'un de nos tickets : l'historique dira lequel.
            let reply_to =
                reply_to.and_then(|m| outbound::sent_entry(&mut store, &peer.id, &m).map(|e| e.label.clone()));
            return on_ticket(app, store, peer, id, from, label, doc, reply_to);
        }
        (Parsed::Known(Payload::Ack { ticket, status, at, until, reason, .. }), Freshness::New) => {
            on_ack(&mut store, &peer, &ticket, status, at, until, reason);
        }
        (Parsed::Known(Payload::Caps { caps, .. }), Freshness::New) => {
            if let Some(p) = store.data.pairing.peers.iter_mut().find(|p| p.id == peer.id) {
                p.caps = caps;
            }
        }
        (Parsed::Known(Payload::Revoke { .. }), Freshness::New) => {
            eprintln!("{}", tr!("jumelage : « {} » a mis fin au jumelage", "pairing: \"{}\" unpaired", peer.name));
            forget(&mut store, &peer.id);
            store.save()?;
            drop(store);
            super::service::topics_changed();
            super::service::wake();
            return Ok(());
        }
    }
    store.save()?;
    drop(store);
    super::service::wake();
    Ok(())
}

/// Retire un pair et tout ce qui le concerne (les tickets en attente de lui sont jetés).
pub fn forget(store: &mut Store, peer: &str) {
    store.data.pairing.peers.retain(|p| p.id != peer);
    outbound::remove(store, |o| o.peer.as_deref() != Some(peer));
    store.data.pairing.inbox.retain(|h| {
        let kept = h.peer != peer;
        if !kept {
            outbound::remove_file("inbox", &h.id);
        }
        kept
    });
}

/// Où en est un ticket reçu de `peer` (pour un renvoi).
fn current_status(store: &Store, peer: &str, ticket: &str) -> Payload {
    if let Some(h) = store.data.pairing.inbox.iter().find(|h| h.peer == peer && h.id == ticket) {
        return if h.approval {
            ack(ticket, Status::AwaitingApproval, None, None, None)
        } else {
            ack(ticket, Status::Held, None, h.until, None)
        };
    }
    let entry = store
        .data
        .history
        .iter()
        .rev()
        .find(|e| e.pairing.as_ref().is_some_and(|x| !x.sent && x.peer == peer && x.message == ticket));
    match entry.and_then(|e| e.pairing.as_ref().map(|x| (e, x))) {
        Some((e, x)) => {
            ack(ticket, x.status.unwrap_or(Status::Received), e.printed_at.or(Some(e.at)), x.until, x.reason)
        }
        None => ack(ticket, Status::Received, None, None, None),
    }
}

/// Tickets reçus de `peer` dans l'heure (imprimés ou en attente), pour son quota.
fn last_hour(store: &Store, peer: &str, now: DateTime<Utc>) -> usize {
    let since = now - Duration::hours(1);
    let printed = store
        .data
        .history
        .iter()
        .filter(|e| e.at > since && e.pairing.as_ref().is_some_and(|x| !x.sent && x.peer == peer))
        .count();
    printed + store.data.pairing.inbox.iter().filter(|h| h.peer == peer && h.received > since).count()
}

#[allow(clippy::too_many_arguments)]
fn on_ticket(
    app: &App,
    mut store: std::sync::MutexGuard<'_, Store>,
    peer: Peer,
    id: String,
    from: String,
    label: String,
    wire: serde_json::Value,
    reply_to: Option<String>,
) -> Result<()> {
    let now = Utc::now();
    let from = super::clean_name(&from).unwrap_or_else(|| "?".to_owned());
    let label = super::clean_name(&label).unwrap_or_else(|| tr!("ticket", "ticket"));
    let limit = peer.rules.per_hour.unwrap_or(app.max_per_hour() as u32) as usize;
    let refusal = if peer.rules.paused {
        Some(Reason::NotAllowed)
    } else if limit > 0 && last_hour(&store, &peer.id, now) >= limit {
        Some(Reason::Quota)
    } else {
        None
    };
    let doc = match refusal {
        Some(_) => None,
        None => match Doc::from_wire(&wire, crate::raster::paper_dots()) {
            Ok(doc) => Some(doc),
            Err(e) => {
                eprintln!(
                    "{}",
                    tr!(
                        "jumelage : ticket de « {} » refusé : {e:#}",
                        "pairing: ticket from \"{}\" refused: {e:#}",
                        peer.name
                    )
                );
                None
            }
        },
    };
    let Some(doc) = doc else {
        let reason = refusal.unwrap_or(Reason::Invalid);
        outbound::send(&mut store, &peer, &Payload::refused(&id, reason), Kind::Once)?;
        store.save()?;
        drop(store);
        super::service::wake();
        return Ok(());
    };
    let until = rules::quiet_until(&peer.rules, &Local::now());
    if peer.rules.approval || until.is_some() {
        outbound::save_file("inbox", &id, &wire.to_string())?;
        store.data.pairing.inbox.push(Held {
            id: id.clone(),
            peer: peer.id.clone(),
            name: peer.name.clone(),
            from,
            label,
            received: now,
            until: until.filter(|_| !peer.rules.approval),
            approval: peer.rules.approval,
            reply_to,
        });
        let reply = if peer.rules.approval {
            ack(&id, Status::AwaitingApproval, None, None, None)
        } else {
            ack(&id, Status::Held, None, until, None)
        };
        outbound::send(&mut store, &peer, &reply, Kind::Once)?;
        store.save()?;
        drop(store);
        super::service::wake();
        return Ok(());
    }
    store.save()?;
    drop(store);
    print_received(app, &peer, &id, &from, &label, doc, reply_to)
}

/// Imprime un ticket reçu, note son état dans l'historique et le dit à l'expéditeur.
fn print_received(
    app: &App,
    peer: &Peer,
    id: &str,
    from: &str,
    label: &str,
    doc: Doc,
    reply_to: Option<String>,
) -> Result<()> {
    let by = format!("{from} ({})", peer.name);
    let printed = app.print_built(Built {
        doc,
        cut: false,
        errors: Vec::new(),
        blocks: Vec::new(),
        clear_shopping_before: None,
        by: &by,
        label,
        pairing: Some(Exchange {
            peer: peer.id.clone(),
            name: peer.name.clone(),
            sent: false,
            message: id.to_owned(),
            status: None,
            until: None,
            reason: None,
            reply_to,
        }),
    });
    let now = Utc::now();
    let (status, at, reason) = if printed.failure.is_some() {
        (Status::Refused, None, Some(Reason::Failed))
    } else if printed.queued.is_some() {
        (Status::Queued, None, None)
    } else if printed.stalled {
        (Status::Received, None, None)
    } else {
        (Status::Printed, Some(now), None)
    };
    let mut store = app.lock_store();
    set_received_status(&mut store, &peer.id, id, status, reason);
    if let Some(peer) = store.data.pairing.peers.iter().find(|p| p.id == peer.id).cloned() {
        outbound::send(&mut store, &peer, &ack(id, status, at, None, reason), Kind::Once)?;
    }
    store.save()?;
    drop(store);
    super::service::wake();
    Ok(())
}

fn set_received_status(store: &mut Store, peer: &str, ticket: &str, status: Status, reason: Option<Reason>) {
    let entry = store
        .data
        .history
        .iter_mut()
        .rev()
        .find(|e| e.pairing.as_ref().is_some_and(|x| !x.sent && x.peer == peer && x.message == ticket));
    if let Some(x) = entry.and_then(|e| e.pairing.as_mut()) {
        x.status = Some(status);
        x.reason = reason;
    }
}

/// Un accusé de réception de l'un de nos tickets : l'historique suit, et le ticket ne sera plus
/// republié.
fn on_ack(
    store: &mut Store,
    peer: &Peer,
    ticket: &str,
    status: Status,
    at: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    reason: Option<Reason>,
) {
    outbound::remove(store, |o| !(o.peer.as_deref() == Some(&peer.id) && o.message.as_deref() == Some(ticket)));
    let Some(entry) = outbound::sent_entry(store, &peer.id, ticket) else { return };
    if let Some(x) = entry.pairing.as_mut() {
        x.status = Some(status);
        x.until = until;
        x.reason = reason;
    }
    match status {
        Status::Printed => entry.printed_at = at.or(Some(Utc::now())),
        Status::Refused => {
            entry.ok = false;
            entry.errors.insert(0, reason_text(reason, &peer.name));
        }
        _ => {}
    }
}

/// Le motif d'un refus, pour l'historique de l'expéditeur.
pub fn reason_text(reason: Option<Reason>, name: &str) -> String {
    match reason {
        Some(Reason::Quota) => {
            tr!("refusé par {name} : trop de tickets cette heure-ci", "refused by {name}: too many tickets this hour")
        }
        Some(Reason::Rejected) => tr!("refusé par {name}", "rejected by {name}"),
        Some(Reason::Invalid) => tr!("refusé par {name} : ticket illisible", "refused by {name}: unreadable ticket"),
        Some(Reason::NotAllowed) => {
            tr!("{name} ne reçoit pas de tickets pour l'instant", "{name} is not taking tickets for now")
        }
        Some(Reason::Unsupported) => {
            tr!("{name} n'a pas une version assez récente de Printr", "{name} runs a version of Printr that is too old")
        }
        Some(Reason::Failed) => tr!("pas imprimé chez {name}", "not printed at {name}"),
        Some(Reason::Other) | None => tr!("refusé par {name}", "refused by {name}"),
    }
}

/// Imprime un ticket en attente : validé par un administrateur, ou à la fin des heures calmes.
pub fn release(app: &App, ticket: &str) -> Result<()> {
    let (held, peer, wire) = {
        let mut store = app.lock_store();
        let index = store
            .data
            .pairing
            .inbox
            .iter()
            .position(|h| h.id == ticket)
            .context(tr!("ticket introuvable", "ticket not found"))?;
        let held = store.data.pairing.inbox.remove(index);
        let wire = outbound::load_file("inbox", &held.id);
        outbound::remove_file("inbox", &held.id);
        let peer = store.data.pairing.peers.iter().find(|p| p.id == held.peer).cloned();
        store.save()?;
        (held, peer, wire)
    };
    let peer = peer.context(tr!("instance jumelée inconnue", "unknown paired instance"))?;
    let wire: serde_json::Value = serde_json::from_str(&wire.context("ticket perdu")?)?;
    let doc = Doc::from_wire(&wire, crate::raster::paper_dots())?;
    print_received(app, &peer, &held.id, &held.from, &held.label, doc, held.reply_to)
}

/// Refuse un ticket qui attendait la validation d'un administrateur.
pub fn reject(app: &App, ticket: &str) -> Result<()> {
    let mut store = app.lock_store();
    let index = store
        .data
        .pairing
        .inbox
        .iter()
        .position(|h| h.id == ticket)
        .context(tr!("ticket introuvable", "ticket not found"))?;
    let held = store.data.pairing.inbox.remove(index);
    outbound::remove_file("inbox", &held.id);
    if let Some(peer) = store.data.pairing.peers.iter().find(|p| p.id == held.peer).cloned() {
        outbound::send(&mut store, &peer, &Payload::refused(&held.id, Reason::Rejected), Kind::Once)?;
    }
    store.save()?;
    drop(store);
    super::service::wake();
    Ok(())
}

/// Les tickets dont les heures calmes sont finies.
pub fn quiet_over(app: &App) -> Vec<String> {
    let now = Utc::now();
    let store = app.lock_store();
    store
        .data
        .pairing
        .inbox
        .iter()
        .filter(|h| !h.approval && h.until.is_some_and(|u| u <= now))
        .map(|h| h.id.clone())
        .collect()
}

/// Les tickets reçus qui étaient en file d'attente ou en suspens, et qui sont sortis (ou ont
/// échoué) depuis : l'expéditeur en est prévenu.
pub fn sync_acks(app: &App) {
    let stalled = crate::output::Stalled::message();
    let mut store = app.lock_store();
    let mut replies = Vec::new();
    for e in store.data.history.iter_mut() {
        let Some(x) = e.pairing.as_mut() else { continue };
        if x.sent || !matches!(x.status, Some(Status::Queued | Status::Received)) {
            continue;
        }
        let (status, reason) = if e.printed_at.is_some() {
            (Status::Printed, None)
        } else if e.queued.is_none() && !e.ok && !e.errors.iter().any(|m| m == stalled) {
            (Status::Refused, Some(Reason::Failed))
        } else {
            continue;
        };
        x.status = Some(status);
        x.reason = reason;
        replies.push((x.peer.clone(), ack(&x.message, status, e.printed_at, None, reason)));
    }
    if replies.is_empty() {
        return;
    }
    for (peer, reply) in replies {
        if let Some(peer) = store.data.pairing.peers.iter().find(|p| p.id == peer).cloned()
            && let Err(e) = outbound::send(&mut store, &peer, &reply, Kind::Once)
        {
            eprintln!("{}", tr!("jumelage : {e:#}", "pairing: {e:#}"));
        }
    }
    let _ = store.save();
}
