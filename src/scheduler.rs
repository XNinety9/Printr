//! Planificateur : imprime les presets à l'heure prévue, ici ou chez une instance jumelée.
//!
//! Une échéance manquée de plus de `GRACE` (Pi éteint, imprimante débranchée…) n'est pas
//! rattrapée : un horoscope du matin ne doit pas sortir l'après-midi.

use std::sync::Arc;
use std::time::Duration as StdDuration;

use chrono::{Duration, Local, Utc};

use crate::blocks::Ticket;
use crate::server::App;

const GRACE: Duration = Duration::minutes(15);
const TICK: StdDuration = StdDuration::from_secs(20);

pub fn spawn(app: Arc<App>) {
    std::thread::spawn(move || {
        loop {
            run_due(&app);
            std::thread::sleep(TICK);
        }
    });
}

/// Une échéance à honorer : le ticket d'un preset, ici ou chez une instance jumelée.
struct Due {
    name: String,
    ticket: serde_json::Value,
    owner: String,
    peer: Option<String>,
}

fn run_due(app: &App) {
    let now = Local::now();
    // Repère les échéances et les marque comme faites avant d'imprimer : un ticket lent
    // à construire ne doit jamais partir deux fois.
    let due: Vec<Due> = {
        let mut store = app.lock_store();
        let peers = store.data.pairing.peers.clone();
        let mut due = Vec::new();
        for preset in &mut store.data.presets {
            for schedule in &mut preset.schedules {
                // Vers un pair : l'heure de chez lui, s'il a dit son fuseau.
                let peer = schedule.peer.as_ref().map(|id| peers.iter().find(|p| &p.id == id));
                let tz = peer.flatten().and_then(|p| p.caps.timezone.as_deref()?.parse::<chrono_tz::Tz>().ok());
                let is_due = match tz {
                    Some(tz) => schedule.due(Utc::now().with_timezone(&tz), GRACE),
                    None => schedule.due(now, GRACE),
                };
                if is_due.is_none() {
                    continue;
                }
                schedule.last_run = Some(Utc::now());
                if matches!(peer, Some(None)) {
                    eprintln!(
                        "{}",
                        tr!(
                            "planification « {} » : le jumelage n'existe plus, rien n'est envoyé",
                            "schedule \"{}\": the pairing no longer exists, nothing is sent",
                            preset.name
                        )
                    );
                    continue;
                }
                due.push(Due {
                    name: preset.name.clone(),
                    ticket: preset.ticket.clone(),
                    owner: preset.owner.clone(),
                    peer: schedule.peer.clone(),
                });
            }
        }
        if !due.is_empty()
            && let Err(e) = store.save()
        {
            eprintln!("{}", tr!("planification non enregistrée : {e:#}", "schedule not saved: {e:#}"));
        }
        due
    };

    for Due { name, ticket, owner, peer } in due {
        let ticket = match serde_json::from_value::<Ticket>(ticket) {
            Ok(ticket) => ticket,
            Err(e) => {
                eprintln!(
                    "{}",
                    tr!(
                        "planification « {name} » : ticket invalide ({e})",
                        "schedule \"{name}\": invalid ticket ({e})"
                    )
                );
                continue;
            }
        };
        if let Some(peer) = peer {
            // Construit maintenant (la météo est fraîche), puis livré comme tout ticket envoyé.
            match crate::pairing::outbound::send_ticket(app, &peer, &ticket, "planification", Some(&owner), &name, None)
            {
                Ok(_) => eprintln!("{}", tr!("planification « {name} » envoyée", "schedule \"{name}\" sent")),
                Err(e) => eprintln!(
                    "{}",
                    tr!("planification « {name} » non envoyée : {e:#}", "schedule \"{name}\" not sent: {e:#}")
                ),
            }
            continue;
        }
        let printed = app.print(&ticket, "planification", &name);
        match printed.failure {
            None if printed.queued.is_some() => eprintln!(
                "{}",
                tr!(
                    "planification « {name} » en attente de l'imprimante",
                    "schedule \"{name}\" waiting for the printer"
                )
            ),
            None => eprintln!("{}", tr!("planification « {name} » imprimée", "schedule \"{name}\" printed")),
            Some(e) => {
                eprintln!("{}", tr!("planification « {name} » en échec : {e}", "schedule \"{name}\" failed: {e}"))
            }
        }
    }
}
