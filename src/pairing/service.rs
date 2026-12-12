//! Le service du jumelage, lancé avec le serveur :
//!
//! - un fil par serveur ntfy, qui lit nos sujets (pairs, invitations en cours) et passe chaque
//!   message à `inbound` ;
//! - un fil de travail, réveillé à chaque événement et toutes les 10 secondes : il publie la boîte
//!   d'envoi, imprime les tickets dont les heures calmes sont finies, tient les expéditeurs au
//!   courant, annonce nos capacités et lance les fils de lecture qui manquent.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use chrono::Utc;

use super::messages::{Payload, new_id};
use super::outbound::{self, Kind};
use super::{Caps, DEFAULT_SERVER, PairingData, handshake, inbound, ntfy};
use crate::server::App;

const TICK: Duration = Duration::from_secs(10);
/// État de l'imprimante annoncé aux pairs au plus souvent toutes les 10 minutes.
const PRINTER_ANNOUNCE_MINUTES: i64 = 10;

struct Service {
    app: Arc<App>,
    /// Change à chaque modification de nos sujets : les fils de lecture se réabonnent.
    generation: AtomicU64,
    wake: (Mutex<bool>, Condvar),
    /// Serveurs dont un fil de lecture tourne.
    readers: Mutex<BTreeSet<String>>,
}

static SERVICE: OnceLock<Service> = OnceLock::new();

/// Jumelage activé (`PRINTR_PAIRING`, activé par défaut) ?
pub fn enabled() -> bool {
    !std::env::var("PRINTR_PAIRING").is_ok_and(|v| matches!(v.trim(), "off" | "false" | "0" | "no" | "non"))
}

/// Serveur ntfy des nouvelles paires (`PRINTR_PAIRING_SERVER`).
pub fn configured_server() -> String {
    std::env::var("PRINTR_PAIRING_SERVER")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .and_then(|v| handshake::valid_server(&v).ok())
        .unwrap_or_else(|| DEFAULT_SERVER.to_owned())
}

/// Le client d'un serveur : le jeton (`PRINTR_PAIRING_TOKEN`) ne sert qu'au serveur configuré ici,
/// et un serveur venu d'une invitation n'est joint que sur des adresses publiques.
pub fn client(server: &str) -> ntfy::Server {
    let configured = server == configured_server();
    let token = std::env::var("PRINTR_PAIRING_TOKEN").ok().filter(|_| configured);
    ntfy::Server::new(server, token.as_deref(), !configured)
}

pub fn spawn(app: Arc<App>) {
    if !enabled() {
        return;
    }
    let service = Service {
        app,
        generation: AtomicU64::new(0),
        wake: (Mutex::new(false), Condvar::new()),
        readers: Mutex::new(BTreeSet::new()),
    };
    if SERVICE.set(service).is_err() {
        return;
    }
    std::thread::spawn(work);
}

/// Réveille le fil de travail (un message à publier, par exemple).
pub fn wake() {
    if let Some(service) = SERVICE.get() {
        let (lock, condvar) = &service.wake;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        condvar.notify_one();
    }
}

/// Nos sujets ont changé (nouveau pair, invitation…) : les fils de lecture se réabonnent.
pub fn topics_changed() {
    if let Some(service) = SERVICE.get() {
        service.generation.fetch_add(1, Ordering::SeqCst);
    }
    wake();
}

fn work() {
    let service = SERVICE.get().expect("service lancé");
    loop {
        tick(&service.app);
        let (lock, condvar) = &service.wake;
        let mut woken = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !*woken {
            woken = condvar.wait_timeout(woken, TICK).unwrap_or_else(|e| e.into_inner()).0;
        }
        *woken = false;
    }
}

fn tick(app: &Arc<App>) {
    prune(app);
    for ticket in inbound::quiet_over(app) {
        if let Err(e) = inbound::release(app, &ticket) {
            eprintln!("{}", tr!("jumelage : {e:#}", "pairing: {e:#}"));
        }
    }
    inbound::sync_acks(app);
    announce_caps(app);
    outbound::publish_due(app, &client);
    ensure_readers(app);
}

/// Invitations et demandes expirées, et les Hello qui n'ont plus lieu d'être republiés.
fn prune(app: &App) {
    let mut store = app.lock_store();
    let before = (store.data.pairing.invitations.len(), store.data.pairing.joining.len());
    store.data.pairing.prune(Utc::now());
    let joining: Vec<String> = store.data.pairing.joining.iter().map(|j| j.topic.clone()).collect();
    let stale_hello = store.data.pairing.outbox.iter().any(|o| o.kind == Kind::Hello && !joining.contains(&o.topic));
    if stale_hello {
        outbound::remove(&mut store, |o| o.kind != Kind::Hello || joining.contains(&o.topic));
    }
    let after = (store.data.pairing.invitations.len(), store.data.pairing.joining.len());
    if before != after || stale_hello {
        let _ = store.save();
        drop(store);
        topics_changed();
    }
}

/// Nos capacités du moment, état de l'imprimante compris.
pub fn local_caps(app: &App) -> Caps {
    Caps { printer: Some(app.printer_status().code().to_owned()), ..Caps::local() }
}

/// Annonce nos capacités aux pairs quand elles changent : tout de suite pour la mise en page, au
/// plus toutes les 10 minutes pour l'état de l'imprimante.
fn announce_caps(app: &App) {
    let caps = local_caps(app);
    let now = Utc::now();
    let mut store = app.lock_store();
    let pairing = &store.data.pairing;
    if pairing.peers.is_empty() || pairing.announced.as_ref() == Some(&caps) {
        return;
    }
    let layout_changed = pairing
        .announced
        .as_ref()
        .is_none_or(|a| Caps { printer: None, ..a.clone() } != Caps { printer: None, ..caps.clone() });
    let recent = pairing.announced_at.is_some_and(|at| now - at < chrono::Duration::minutes(PRINTER_ANNOUNCE_MINUTES));
    if !layout_changed && recent {
        return;
    }
    let peers = store.data.pairing.peers.clone();
    for peer in &peers {
        let payload = Payload::Caps { id: new_id(), sent: now, caps: caps.clone() };
        if let Err(e) = outbound::send(&mut store, peer, &payload, Kind::Once) {
            eprintln!("{}", tr!("jumelage : {e:#}", "pairing: {e:#}"));
        }
    }
    store.data.pairing.announced = Some(caps);
    store.data.pairing.announced_at = Some(now);
    let _ = store.save();
}

/// Nos sujets sur `server`.
fn topics(pairing: &PairingData, server: &str) -> Vec<String> {
    let mut topics: Vec<String> =
        pairing.peers.iter().filter(|p| p.server == server).map(|p| p.topic_in.clone()).collect();
    topics.extend(pairing.invitations.iter().filter(|i| i.server == server).map(|i| i.id.clone()));
    topics.extend(pairing.joining.iter().filter(|j| j.server == server).map(|j| j.topic.clone()));
    topics.sort();
    topics.dedup();
    topics
}

fn servers(pairing: &PairingData) -> BTreeSet<String> {
    pairing
        .peers
        .iter()
        .map(|p| &p.server)
        .chain(pairing.invitations.iter().map(|i| &i.server))
        .chain(pairing.joining.iter().map(|j| &j.server))
        .cloned()
        .collect()
}

fn ensure_readers(app: &Arc<App>) {
    let Some(service) = SERVICE.get() else { return };
    let wanted = servers(&app.lock_store().data.pairing);
    let mut readers = service.readers.lock().unwrap_or_else(|e| e.into_inner());
    for server in wanted {
        if readers.insert(server.clone()) {
            let app = Arc::clone(app);
            std::thread::spawn(move || read(app, server));
        }
    }
}

/// Lit nos sujets sur `server`, tant qu'il y en a.
fn read(app: Arc<App>, server: String) {
    let service = SERVICE.get().expect("service lancé");
    let client = client(&server);
    let mut backoff = Duration::from_secs(5);
    loop {
        let (topics, mut cursor) = {
            let store = app.lock_store();
            let pairing = &store.data.pairing;
            let cursor = pairing.cursors.get(&server).cloned();
            (topics(pairing, &server), cursor)
        };
        if topics.is_empty() {
            let mut readers = service.readers.lock().unwrap_or_else(|e| e.into_inner());
            readers.remove(&server);
            return;
        }
        // Première lecture sur ce serveur : ce qui vient d'être publié (un Hello, par exemple).
        let mut cursor = cursor.take().unwrap_or_else(|| ntfy::Cursor::at(Utc::now().timestamp() - 60));
        let generation = service.generation.load(Ordering::SeqCst);
        let result = client.stream(&topics, &cursor.since(), |message| {
            if cursor.advance(&message) {
                inbound::handle(&app, &client, &message);
                let mut store = app.lock_store();
                store.data.pairing.cursors.insert(server.clone(), cursor.clone());
                let _ = store.save();
            }
            service.generation.load(Ordering::SeqCst) == generation
        });
        match result {
            Ok(()) => backoff = Duration::from_secs(5),
            Err(e) => {
                eprintln!(
                    "{}",
                    tr!(
                        "jumelage : lecture de {server} interrompue ({e:#}), reprise dans {} s",
                        "pairing: reading {server} interrupted ({e:#}), retrying in {} s",
                        backoff.as_secs()
                    )
                );
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(300));
            }
        }
    }
}
