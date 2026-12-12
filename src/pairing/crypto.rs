//! Primitives du jumelage : identité Ed25519, dérivations HKDF-SHA256, chiffrement
//! ChaCha20-Poly1305, enveloppes des messages entre deux instances jumelées.
//!
//! Tout vient de `ring` (déjà utilisé pour TLS), sauf X25519 (`x25519-dalek`, voir `handshake`).

use std::collections::BTreeMap;
use std::io::{Read, Write};

use anyhow::{Context, Result, anyhow, ensure};
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{self, Ed25519KeyPair, KeyPair};
use ring::{aead, digest, hkdf};
use serde::{Deserialize, Serialize};

use super::base32;

pub const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// Version des enveloppes (premier octet).
pub const ENVELOPE_VERSION: u8 = 1;
/// Message déchiffré et décompressé, au plus.
pub const MAX_PAYLOAD: usize = 2 * 1024 * 1024;
/// Enveloppe reçue, au plus (texte base64).
pub const MAX_ENVELOPE: usize = 3 * 1024 * 1024;
/// Message plus ancien : refusé, même jamais vu.
pub const MAX_AGE_DAYS: i64 = 7;

pub fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    SystemRandom::new().fill(&mut bytes).expect("générateur aléatoire du système");
    bytes
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    digest::digest(&digest::SHA256, data).as_ref().try_into().expect("32 octets")
}

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

/// HKDF-SHA256 : `N` octets tirés de `ikm`, pour l'usage décrit par `info`.
pub fn hkdf<const N: usize>(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; N] {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(ikm);
    let mut out = [0u8; N];
    prk.expand(&[info], Len(N)).and_then(|okm| okm.fill(&mut out)).expect("longueur HKDF valide");
    out
}

/// HKDF-Expand seul (RFC 5869, §3.3) : `key` est déjà une clé aléatoire (le secret d'une invitation,
/// la clé de la paire), l'extraction n'y ajouterait rien. `N` octets pour l'usage décrit par `info`.
pub fn expand<const N: usize>(key: &[u8], info: &[u8]) -> [u8; N] {
    let prk = hkdf::Prk::new_less_safe(hkdf::HKDF_SHA256, key);
    let mut out = [0u8; N];
    prk.expand(&[info], Len(N)).and_then(|okm| okm.fill(&mut out)).expect("longueur HKDF valide");
    out
}

fn aead_key(key: &[u8; 32]) -> aead::LessSafeKey {
    aead::LessSafeKey::new(aead::UnboundKey::new(&aead::CHACHA20_POLY1305, key).expect("clé de 32 octets"))
}

/// Chiffre et authentifie : nonce aléatoire (12 octets), puis texte chiffré et étiquette.
pub fn seal(key: &[u8; 32], ad: &[u8], plain: &[u8]) -> Vec<u8> {
    let nonce: [u8; 12] = random();
    let mut buf = plain.to_vec();
    aead_key(key)
        .seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::from(ad), &mut buf)
        .expect("chiffrement");
    let mut out = nonce.to_vec();
    out.extend(buf);
    out
}

/// Déchiffre ce que `seal` a produit avec la même clé et les mêmes données associées.
pub fn open(key: &[u8; 32], ad: &[u8], sealed: &[u8]) -> Result<Vec<u8>> {
    ensure!(sealed.len() >= 12 + 16, "message trop court");
    let (nonce, rest) = sealed.split_at(12);
    let nonce = aead::Nonce::try_assume_unique_for_key(nonce).map_err(|_| anyhow!("nonce invalide"))?;
    let mut buf = rest.to_vec();
    let plain = aead_key(key)
        .open_in_place(nonce, aead::Aad::from(ad), &mut buf)
        .map_err(|_| anyhow!("déchiffrement impossible"))?;
    Ok(plain.to_vec())
}

/// Empreinte d'une clé publique d'identité : 10 octets de son SHA-256, en base32 (16 caractères).
pub fn fingerprint(public: &[u8]) -> String {
    base32::encode(&sha256(public)[..10])
}

/// Empreinte lisible, par groupes de quatre : `ABCD-EFGH-IJKL-MNOP`.
pub fn display_fingerprint(fp: &str) -> String {
    fp.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join("-")
}

/// Identité de l'instance : paire de clés Ed25519, gardée en PKCS#8.
pub struct Identity {
    pkcs8: Vec<u8>,
    pair: Ed25519KeyPair,
}

impl Identity {
    pub fn generate() -> Self {
        let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).expect("génération de la clé Ed25519");
        Self::from_pkcs8(doc.as_ref()).expect("clé tout juste générée")
    }

    pub fn from_pkcs8(pkcs8: &[u8]) -> Result<Self> {
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8).map_err(|e| anyhow!("clé d'identité illisible : {e}"))?;
        Ok(Self { pkcs8: pkcs8.to_vec(), pair })
    }

    pub fn pkcs8(&self) -> &[u8] {
        &self.pkcs8
    }

    pub fn public(&self) -> [u8; 32] {
        self.pair.public_key().as_ref().try_into().expect("clé publique Ed25519")
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.public())
    }

    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.pair.sign(message).as_ref().to_vec()
    }
}

pub fn verify(public: &[u8], message: &[u8], sig: &[u8]) -> Result<()> {
    signature::UnparsedPublicKey::new(&signature::ED25519, public)
        .verify(message, sig)
        .map_err(|_| anyhow!("signature invalide"))
}

fn envelope_ad(from: &str, to: &str) -> Vec<u8> {
    let mut ad = b"printr".to_vec();
    ad.push(ENVELOPE_VERSION);
    ad.extend(from.as_bytes());
    ad.push(b'>');
    ad.extend(to.as_bytes());
    ad
}

/// Enveloppe d'un message de `from` vers `to` (empreintes) : JSON compressé, chiffré avec la clé
/// de la paire, en base64url. Les données associées lient l'enveloppe au sens et à la paire.
pub fn seal_envelope(key: &[u8; 32], from: &str, to: &str, payload: &serde_json::Value) -> Result<String> {
    let mut deflate = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    deflate.write_all(&serde_json::to_vec(payload)?)?;
    let mut bytes = vec![ENVELOPE_VERSION];
    bytes.extend(seal(key, &envelope_ad(from, to), &deflate.finish()?));
    Ok(B64.encode(bytes))
}

/// Ouvre une enveloppe reçue de `from`. Toute erreur veut dire « pas pour nous » : l'appelant
/// l'ignore sans répondre.
pub fn open_envelope(key: &[u8; 32], from: &str, to: &str, text: &str) -> Result<serde_json::Value> {
    ensure!(text.len() <= MAX_ENVELOPE, "enveloppe trop grande");
    let bytes = B64.decode(text.trim().as_bytes()).context("enveloppe illisible")?;
    let (&version, sealed) = bytes.split_first().context("enveloppe vide")?;
    ensure!(version == ENVELOPE_VERSION, "version d'enveloppe inconnue ({version})");
    let compressed = open(key, &envelope_ad(from, to), sealed)?;
    let mut json = Vec::new();
    flate2::read::DeflateDecoder::new(compressed.as_slice()).take(MAX_PAYLOAD as u64 + 1).read_to_end(&mut json)?;
    ensure!(json.len() <= MAX_PAYLOAD, "message trop grand");
    Ok(serde_json::from_slice(&json)?)
}

/// Ce qu'on sait d'un message reçu, d'après son identifiant et sa date d'envoi.
#[derive(Debug, PartialEq, Eq)]
pub enum Freshness {
    New,
    /// Déjà reçu (renvoi de l'expéditeur, ou rejeu) : on peut redire l'accusé, pas réimprimer.
    Duplicate,
    /// Trop ancien, ou daté de trop loin dans le futur.
    Stale,
}

/// Identifiants reçus ces derniers jours, par paire : contre les doublons et les rejeux.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Seen(BTreeMap<String, DateTime<Utc>>);

impl Seen {
    pub fn check(&mut self, id: &str, sent: DateTime<Utc>, now: DateTime<Utc>) -> Freshness {
        let horizon = now - Duration::days(MAX_AGE_DAYS);
        self.0.retain(|_, at| *at >= horizon);
        if sent < horizon || sent > now + Duration::days(1) {
            return Freshness::Stale;
        }
        if self.0.contains_key(id) {
            return Freshness::Duplicate;
        }
        self.0.insert(id.to_owned(), sent);
        Freshness::New
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_and_open() {
        let key: [u8; 32] = random();
        let sealed = seal(&key, b"ad", b"bonjour");
        assert_eq!(open(&key, b"ad", &sealed).unwrap(), b"bonjour");
        assert!(open(&key, b"autre", &sealed).is_err());
        assert!(open(&random(), b"ad", &sealed).is_err());
        let mut tampered = sealed.clone();
        tampered[14] ^= 1;
        assert!(open(&key, b"ad", &tampered).is_err());
        assert!(open(&key, b"ad", &sealed[..20]).is_err());
        // Deux chiffrements du même texte ne se ressemblent pas.
        assert_ne!(sealed, seal(&key, b"ad", b"bonjour"));
    }

    #[test]
    fn identity_round_trip() {
        let id = Identity::generate();
        let again = Identity::from_pkcs8(id.pkcs8()).unwrap();
        assert_eq!(id.public(), again.public());
        let sig = id.sign(b"message");
        assert!(verify(&id.public(), b"message", &sig).is_ok());
        assert!(verify(&id.public(), b"messagE", &sig).is_err());
        assert!(verify(&Identity::generate().public(), b"message", &sig).is_err());
        assert_eq!(id.fingerprint().len(), 16);
        assert_eq!(display_fingerprint("ABCDEFGHIJKLMNOP"), "ABCD-EFGH-IJKL-MNOP");
    }

    #[test]
    fn envelopes_are_bound_to_their_direction() {
        let key: [u8; 32] = random();
        let payload = serde_json::json!({ "type": "ticket", "id": "x", "text": "é".repeat(1000) });
        let env = seal_envelope(&key, "AAAA", "BBBB", &payload).unwrap();
        assert!(env.len() < 200, "compressé : {}", env.len());
        assert_eq!(open_envelope(&key, "AAAA", "BBBB", &env).unwrap(), payload);
        // Renvoyé dans l'autre sens, ou à une autre paire : refusé.
        assert!(open_envelope(&key, "BBBB", "AAAA", &env).is_err());
        assert!(open_envelope(&key, "AAAA", "CCCC", &env).is_err());
        assert!(open_envelope(&random(), "AAAA", "BBBB", &env).is_err());
        assert!(open_envelope(&key, "AAAA", "BBBB", "pas une enveloppe !").is_err());
    }

    #[test]
    fn envelopes_refuse_decompression_bombs() {
        let key: [u8; 32] = random();
        // 3 Mo d'espaces : quelques kilo-octets compressés, mais trop grand une fois ouvert.
        let bomb = serde_json::json!({ "pad": " ".repeat(MAX_PAYLOAD + 1000) });
        let env = seal_envelope(&key, "A", "B", &bomb).unwrap();
        assert!(env.len() < 20_000);
        assert!(open_envelope(&key, "A", "B", &env).is_err());
    }

    #[test]
    fn seen_ids() {
        let now = Utc::now();
        let mut seen = Seen::default();
        assert_eq!(seen.check("a", now, now), Freshness::New);
        assert_eq!(seen.check("a", now, now), Freshness::Duplicate);
        assert_eq!(seen.check("b", now - Duration::days(8), now), Freshness::Stale);
        assert_eq!(seen.check("c", now + Duration::days(2), now), Freshness::Stale);
        // Oublié au bout de sept jours, mais alors trop vieux de toute façon.
        let later = now + Duration::days(8);
        assert_eq!(seen.check("a", now, later), Freshness::Stale);
        assert!(seen.0.is_empty());
    }
}
