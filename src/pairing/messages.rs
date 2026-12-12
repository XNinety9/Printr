//! Messages échangés entre deux instances jumelées, une fois l'enveloppe ouverte (« Payload types »
//! dans docs/design/pairing.md). Un type inconnu (version plus récente en face) n'est pas une
//! erreur : on répond `unsupported` et on l'ignore.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{Caps, base32, crypto};

/// Identifiant d'un message : 16 octets aléatoires, en base32.
pub fn new_id() -> String {
    base32::encode(&crypto::random::<16>()).to_lowercase()
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Payload {
    Ticket {
        id: String,
        sent: DateTime<Utc>,
        /// Nom du compte qui envoie (« Pierre »).
        from: String,
        label: String,
        /// Opérations du ticket (`Doc::to_wire`), mises en page pour le destinataire.
        doc: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<String>,
    },
    Ack {
        id: String,
        sent: DateTime<Utc>,
        /// Le ticket concerné.
        ticket: String,
        status: Status,
        /// Imprimé à cette heure-là (`printed`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<DateTime<Utc>>,
        /// Attend jusqu'à cette heure-là (`held`, heures calmes).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until: Option<DateTime<Utc>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<Reason>,
    },
    Caps {
        id: String,
        sent: DateTime<Utc>,
        caps: Caps,
    },
    Revoke {
        id: String,
        sent: DateTime<Utc>,
    },
}

/// Où en est un ticket chez le destinataire.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Received,
    /// Imprimante absente : dans la file d'attente.
    Queued,
    /// Heures calmes : attend leur fin.
    Held,
    AwaitingApproval,
    Printed,
    Refused,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Quota,
    Rejected,
    Invalid,
    NotAllowed,
    Unsupported,
    /// Accepté, mais l'impression a échoué (imprimante absente trop longtemps, par exemple).
    Failed,
    /// Un motif d'une version plus récente.
    #[serde(other)]
    Other,
}

/// Ce qu'on tire d'un message déchiffré.
#[derive(Debug, PartialEq)]
pub enum Parsed {
    Known(Payload),
    /// Un type que cette version ne connaît pas : à acquitter comme `unsupported`.
    Unknown {
        id: String,
        sent: DateTime<Utc>,
        kind: String,
    },
}

impl Payload {
    pub fn parse(value: serde_json::Value) -> Result<Parsed> {
        let kind = value.get("type").and_then(|t| t.as_str()).context("message sans type")?.to_owned();
        if ["ticket", "ack", "caps", "revoke"].contains(&kind.as_str()) {
            return Ok(Parsed::Known(serde_json::from_value(value)?));
        }
        #[derive(Deserialize)]
        struct Head {
            id: String,
            sent: DateTime<Utc>,
        }
        let head: Head = serde_json::from_value(value)?;
        Ok(Parsed::Unknown { id: head.id, sent: head.sent, kind })
    }

    pub fn id(&self) -> &str {
        match self {
            Payload::Ticket { id, .. }
            | Payload::Ack { id, .. }
            | Payload::Caps { id, .. }
            | Payload::Revoke { id, .. } => id,
        }
    }

    pub fn sent(&self) -> DateTime<Utc> {
        match self {
            Payload::Ticket { sent, .. }
            | Payload::Ack { sent, .. }
            | Payload::Caps { sent, .. }
            | Payload::Revoke { sent, .. } => *sent,
        }
    }

    /// Accusé de réception de `ticket`.
    pub fn ack(ticket: &str, status: Status) -> Self {
        Payload::Ack {
            id: new_id(),
            sent: Utc::now(),
            ticket: ticket.to_owned(),
            status,
            at: None,
            until: None,
            reason: None,
        }
    }

    pub fn refused(ticket: &str, reason: Reason) -> Self {
        match Self::ack(ticket, Status::Refused) {
            Payload::Ack { id, sent, ticket, status, .. } => {
                Payload::Ack { id, sent, ticket, status, at: None, until: None, reason: Some(reason) }
            }
            _ => unreachable!(),
        }
    }

    pub fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("message sérialisable")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_shape() {
        let ticket = Payload::Ticket {
            id: new_id(),
            sent: Utc::now(),
            from: "Pierre".into(),
            label: "Petit mot".into(),
            doc: serde_json::json!([{ "line": { "text": "Coucou" } }]),
            reply_to: None,
        };
        let value = ticket.to_value();
        assert_eq!(value["type"], "ticket");
        assert!(value.get("reply_to").is_none());
        assert_eq!(Payload::parse(value).unwrap(), Parsed::Known(ticket));

        let refused = Payload::refused("t1", Reason::Quota).to_value();
        assert_eq!((refused["status"].as_str(), refused["reason"].as_str()), (Some("refused"), Some("quota")));
        assert_eq!(Payload::ack("t1", Status::AwaitingApproval).to_value()["status"], "awaiting_approval");
    }

    #[test]
    fn unknown_types_are_not_errors() {
        let now = Utc::now();
        let value = serde_json::json!({ "type": "photo_album", "id": "x", "sent": now, "pages": 3 });
        assert_eq!(
            Payload::parse(value).unwrap(),
            Parsed::Unknown { id: "x".into(), sent: now, kind: "photo_album".into() }
        );
        // Un type connu mais mal formé, ou sans type : erreur.
        assert!(Payload::parse(serde_json::json!({ "type": "ticket", "id": "x" })).is_err());
        assert!(Payload::parse(serde_json::json!({ "id": "x" })).is_err());
        // Un champ inconnu dans un type connu est ignoré : une version plus récente peut en ajouter.
        let ack = serde_json::json!({ "type": "ack", "id": "a", "sent": now, "ticket": "t", "status": "printed", "extra": 1 });
        assert!(matches!(Payload::parse(ack).unwrap(), Parsed::Known(Payload::Ack { .. })));
        // Un motif de refus inconnu ne fait pas perdre l'accusé.
        let ack = serde_json::json!({ "type": "ack", "id": "a", "sent": now, "ticket": "t", "status": "refused", "reason": "too_sunny" });
        assert!(matches!(
            Payload::parse(ack).unwrap(),
            Parsed::Known(Payload::Ack { reason: Some(Reason::Other), .. })
        ));
    }
}
