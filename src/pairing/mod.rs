//! Jumelage d'instances : imprimer sur le Printr de quelqu'un d'autre (docs/design/pairing.md).
//!
//! Chaque instance a son identité (Ed25519). Deux instances se jumellent par une invitation
//! (`handshake`) et partagent ensuite une clé, qui chiffre leurs messages (`crypto`). Ceux-ci
//! passent par un serveur ntfy public, qui ne voit que des enveloppes chiffrées.

pub mod admin;
pub mod crypto;
pub mod handshake;
pub mod inbound;
pub mod messages;
pub mod ntfy;
pub mod outbound;
pub mod rules;
pub mod service;

use anyhow::Result;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crypto::{B64, Identity, Seen};

/// Version du protocole parlée par cette instance.
pub const PROTOCOL: u32 = 1;
/// Serveur ntfy par défaut (`PRINTR_PAIRING_SERVER`).
pub const DEFAULT_SERVER: &str = "https://ntfy.sh";
/// Nom d'instance, au plus.
pub const NAME_CHARS: usize = 40;

/// Ce que l'instance sait faire, annoncé à ses pairs : l'expéditeur met le ticket en page pour
/// cette imprimante-là.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Caps {
    pub version: u32,
    /// Largeur du papier en points (512 ou 576).
    pub paper_dots: u32,
    /// Page de code (858 ou 850).
    pub codepage: u16,
    /// Langue des tickets (« fr », « en »).
    pub lang: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Ticket reçu, au plus, en octets (JSON décompressé).
    pub max_ticket_bytes: u32,
    /// Bandeaux de section en noir sur blanc (`PRINTR_HEADER_STYLE=plain`) : absent avant la 2.1.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plain_headers: bool,
    /// État de l'imprimante (« ready », « away », « no_paper », « cover_open »).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub printer: Option<String>,
}

impl Caps {
    /// Les capacités de cette instance (l'état de l'imprimante est ajouté par l'appelant).
    pub fn local() -> Self {
        Self {
            version: PROTOCOL,
            paper_dots: crate::raster::paper_dots(),
            codepage: if crate::cp858::is_pc850() { 850 } else { 858 },
            lang: crate::i18n::lang().code().to_owned(),
            timezone: local_timezone(),
            max_ticket_bytes: crypto::MAX_PAYLOAD as u32,
            plain_headers: crate::doc::plain_headers(),
            printer: None,
        }
    }
}

/// Fuseau horaire du système (`TZ`, ou le lien `/etc/localtime`), au format IANA.
fn local_timezone() -> Option<String> {
    let valid = |name: &str| name.parse::<chrono_tz::Tz>().is_ok().then(|| name.to_owned());
    if let Ok(tz) = std::env::var("TZ") {
        return valid(tz.trim_start_matches(':'));
    }
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let target = target.to_string_lossy();
    valid(target.split("zoneinfo/").nth(1)?)
}

/// Règles du destinataire pour les tickets d'un pair (voir « Recipient side » dans le document).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Rules {
    /// Tickets refusés tant que l'administrateur n'a pas réactivé le pair.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    /// Heures calmes, « HH:MM » : les tickets attendent la fin de la période.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_to: Option<String>,
    /// Tickets par heure (par défaut, `PRINTR_MAX_TICKETS_PER_HOUR`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_hour: Option<u32>,
    /// Chaque ticket attend la validation d'un administrateur.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub approval: bool,
}

/// Une instance jumelée.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Peer {
    /// Empreinte de son identité (16 caractères base32).
    pub id: String,
    pub name: String,
    /// Sa clé publique d'identité (base64url).
    pub identity: String,
    /// Clé de la paire (base64url) : chiffre les messages dans les deux sens.
    pub key: String,
    /// Serveur ntfy de la paire.
    pub server: String,
    /// Sujet de ses messages vers nous, et des nôtres vers lui.
    pub topic_in: String,
    pub topic_out: String,
    pub caps: Caps,
    pub paired_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen: Option<DateTime<Utc>>,
    #[serde(default)]
    pub rules: Rules,
    /// Comptes d'ici autorisés à lui envoyer des tickets (identifiants) ; `None` : tous.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub senders: Option<Vec<String>>,
    /// Identifiants des messages reçus ces derniers jours.
    #[serde(default)]
    pub seen: Seen,
}

impl Peer {
    pub fn key(&self) -> Result<[u8; 32]> {
        let bytes = B64.decode(&self.key)?;
        bytes.try_into().map_err(|_| anyhow::anyhow!("clé de paire invalide"))
    }
}

/// Un ticket envoyé à une instance jumelée, ou reçu d'elle, dans l'historique.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Exchange {
    /// Empreinte du pair.
    pub peer: String,
    /// Son nom à ce moment-là.
    pub name: String,
    /// Envoyé (`true`) ou reçu.
    pub sent: bool,
    /// Identifiant du ticket dans le protocole.
    pub message: String,
    /// Où il en est chez le destinataire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<messages::Status>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<messages::Reason>,
    /// Réponse à un ticket échangé avec ce pair : son libellé.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

/// Le jumelage, tel qu'enregistré dans les données (`Data::pairing`).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct PairingData {
    /// Clé d'identité (PKCS#8, base64url), créée au premier besoin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// Nom de l'instance, montré aux pairs.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<Peer>,
    /// Invitations faites ici, en attente.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invitations: Vec<handshake::Invitation>,
    /// Demandes reçues sur ces invitations, à accepter ou refuser par l'administrateur.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<handshake::Request>,
    /// Invitations reçues et utilisées ici, en attente de l'acceptation de l'autre côté.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joining: Vec<handshake::Joining>,
    /// Messages à publier (`outbound`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outbox: Vec<outbound::Outgoing>,
    /// Tickets reçus qui attendent : fin des heures calmes, ou validation (`inbound`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inbox: Vec<inbound::Held>,
    /// Où reprendre la lecture, par serveur ntfy.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub cursors: std::collections::BTreeMap<String, ntfy::Cursor>,
    /// Nos capacités telles qu'annoncées en dernier aux pairs, et quand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announced: Option<Caps>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announced_at: Option<DateTime<Utc>>,
}

impl PairingData {
    pub fn is_empty(&self) -> bool {
        self.identity.is_none() && self.name.is_empty()
    }

    /// L'identité de l'instance, créée si besoin (à enregistrer ensuite).
    pub fn identity(&mut self) -> Result<Identity> {
        if let Some(saved) = &self.identity {
            return Identity::from_pkcs8(&B64.decode(saved)?);
        }
        let identity = Identity::generate();
        self.identity = Some(B64.encode(identity.pkcs8()));
        Ok(identity)
    }

    /// Retire les invitations et demandes expirées.
    pub fn prune(&mut self, now: DateTime<Utc>) {
        self.invitations.retain(|i| i.expires > now);
        let open: Vec<String> = self.invitations.iter().map(|i| i.id.clone()).collect();
        self.requests.retain(|r| open.contains(&r.invitation));
        self.joining.retain(|j| j.expires > now);
    }
}

/// Nom d'instance reçu ou saisi : sans caractère de contrôle, espaces réduits, 40 caractères au plus.
pub fn clean_name(name: &str) -> Option<String> {
    let name: String = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(NAME_CHARS)
        .collect();
    (!name.is_empty()).then_some(name)
}

/// Base32 (RFC 4648, sans `=`), en majuscules : invitations, empreintes et sujets.
pub mod base32 {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

    pub fn encode(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
        let (mut buffer, mut bits) = (0u32, 0u32);
        for &b in bytes {
            buffer = (buffer << 8) | u32::from(b);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                out.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
            }
        }
        if bits > 0 {
            out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
        }
        out
    }

    /// Décode sans tenir compte de la casse ; les espaces et tirets (groupes lisibles) sont ignorés.
    pub fn decode(text: &str) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(text.len() * 5 / 8);
        let (mut buffer, mut bits) = (0u32, 0u32);
        for c in text.chars().filter(|c| !c.is_whitespace() && *c != '-') {
            let c = c.to_ascii_uppercase() as u8;
            let v = ALPHABET.iter().position(|&a| a == c)? as u32;
            buffer = (buffer << 5) | v;
            bits += 5;
            if bits >= 8 {
                bits -= 8;
                out.push((buffer >> bits) as u8);
            }
            buffer &= (1 << bits) - 1;
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base32_round_trip() {
        assert_eq!(base32::encode(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32::decode("mzxw6ytboi").unwrap(), b"foobar");
        assert_eq!(base32::decode("MZXW-6YTB OI").unwrap(), b"foobar");
        assert!(base32::decode("MZXW1").is_none());
        for n in 0..40 {
            let bytes: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(base32::decode(&base32::encode(&bytes)).unwrap(), bytes);
        }
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("  Chez\u{1b} Sophie \n").as_deref(), Some("Chez Sophie"));
        assert_eq!(clean_name("x".repeat(60).as_str()).unwrap().len(), NAME_CHARS);
        assert!(clean_name(" \t ").is_none());
    }

    #[test]
    fn identity_is_created_once() {
        let mut data = PairingData::default();
        let first = data.identity().unwrap();
        assert!(!data.is_empty());
        assert_eq!(data.identity().unwrap().public(), first.public());
    }

    #[test]
    fn local_caps() {
        let caps = Caps::local();
        assert_eq!(caps.paper_dots, 512);
        assert_eq!(caps.codepage, 858);
        assert_eq!(caps.lang, "fr");
    }
}
