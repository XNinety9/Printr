//! Jumelage de deux instances par invitation (« Pairing handshake » dans docs/design/pairing.md).
//!
//! 1. A crée une invitation : un secret `s`, une clé X25519 éphémère `eA`, et un code à transmettre
//!    comme on veut (message, courriel, ticket avec QR code).
//! 2. B l'utilise : il publie sur le sujet de rendez-vous un *Hello* signé, chiffré avec une clé
//!    tirée de `s`, qui porte sa clé éphémère `eB`. Les deux côtés affichent un code de contrôle.
//! 3. A accepte : il répond par un *Accept* signé. Chacun calcule la clé de la paire à partir de
//!    X25519(eA, eB) et de tout l'échange.
//!
//! Ces fonctions ne touchent ni au réseau ni au disque : l'appelant publie, reçoit et enregistre.

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use x25519_dalek::{PublicKey, StaticSecret};

use super::crypto::{self, B64, Identity};
use super::{Caps, DEFAULT_SERVER, PROTOCOL, Peer, Rules, base32, clean_name};

/// Préfixe des codes d'invitation, et version de leur format.
const CODE_PREFIX: &str = "PRINTR1:";
const CODE_VERSION: u8 = 1;
/// Durée de validité d'une invitation.
pub const INVITATION_HOURS: i64 = 24;

const AD_HELLO: &[u8] = b"printr pairing hello v1";
const AD_ACCEPT: &[u8] = b"printr pairing accept v1";

/// Invitation faite ici, en attente d'une réponse.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Invitation {
    /// Sujet de rendez-vous, qui sert aussi d'identifiant.
    pub id: String,
    pub server: String,
    /// Le code à transmettre (`PRINTR1:…`).
    pub code: String,
    /// Clé X25519 éphémère (secrète, base64url).
    ephemeral: String,
    pub created: DateTime<Utc>,
    pub expires: DateTime<Utc>,
}

/// Contenu d'un code d'invitation.
struct Code {
    raw: Vec<u8>,
    server: String,
    inviter: [u8; 32],
    ephemeral: [u8; 32],
    secret: [u8; 16],
}

fn encode_code(server: &str, inviter: &[u8; 32], ephemeral: &[u8; 32], secret: &[u8; 16]) -> Vec<u8> {
    let mut raw = vec![CODE_VERSION];
    // Le serveur par défaut n'est pas écrit : un code plus court.
    let server = if server == DEFAULT_SERVER { "" } else { server };
    raw.push(server.len() as u8);
    raw.extend(server.as_bytes());
    raw.extend(inviter);
    raw.extend(ephemeral);
    raw.extend(secret);
    raw
}

fn parse_code(text: &str) -> Result<Code> {
    let text = text.trim();
    let body = text
        .get(..CODE_PREFIX.len())
        .filter(|p| p.eq_ignore_ascii_case(CODE_PREFIX))
        .map(|_| &text[CODE_PREFIX.len()..])
        .context("ce n'est pas une invitation Printr")?;
    let raw = base32::decode(body).context("invitation illisible")?;
    let (&version, rest) = raw.split_first().context("invitation vide")?;
    ensure!(version == CODE_VERSION, "invitation d'une version plus récente de Printr");
    let (&len, rest) = rest.split_first().context("invitation tronquée")?;
    let len = len as usize;
    ensure!(rest.len() == len + 32 + 32 + 16, "invitation tronquée");
    let server = std::str::from_utf8(&rest[..len]).context("invitation illisible")?;
    let server = if server.is_empty() { DEFAULT_SERVER.to_owned() } else { valid_server(server)? };
    let rest = &rest[len..];
    Ok(Code {
        server,
        inviter: rest[..32].try_into()?,
        ephemeral: rest[32..64].try_into()?,
        secret: rest[64..].try_into()?,
        raw,
    })
}

/// Adresse de serveur ntfy acceptée : https (http seulement en local, pour le laboratoire).
pub fn valid_server(url: &str) -> Result<String> {
    let url = url.trim().trim_end_matches('/');
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://").filter(|r| r.starts_with("127.0.0.1") || r.starts_with("localhost")));
    let host = rest.context("le serveur doit commencer par https://")?;
    ensure!(
        !host.is_empty() && host.len() <= 200 && host.chars().all(|c| c.is_ascii_graphic()),
        "adresse de serveur invalide"
    );
    Ok(url.to_owned())
}

fn rendezvous(secret: &[u8; 16]) -> String {
    format!("r{}", base32::encode(&crypto::hkdf::<16>(secret, b"", b"printr pairing rendezvous")).to_lowercase())
}

fn invitation_key(secret: &[u8; 16]) -> [u8; 32] {
    crypto::hkdf(secret, b"", b"printr pairing key")
}

/// Sujet des messages de `from` vers `to` (empreintes), tiré de la clé de la paire.
pub fn topic(pair_key: &[u8; 32], from: &str, to: &str) -> String {
    let info = format!("printr topic {from}>{to}");
    format!("p{}", base32::encode(&crypto::hkdf::<16>(pair_key, b"", info.as_bytes())).to_lowercase())
}

/// Un message signé : le corps JSON tel quel (les octets signés), et sa signature.
#[derive(Serialize, Deserialize)]
struct Signed {
    body: String,
    sig: String,
}

fn sign(identity: &Identity, context: &[u8], body: &serde_json::Value) -> Result<Signed> {
    let body = serde_json::to_string(body)?;
    let sig = identity.sign(&[context, body.as_bytes()].concat());
    Ok(Signed { body, sig: B64.encode(sig) })
}

fn seal_signed(key: &[u8; 32], ad: &[u8], signed: &Signed) -> Result<String> {
    Ok(B64.encode(crypto::seal(key, ad, &serde_json::to_vec(signed)?)))
}

fn open_signed(key: &[u8; 32], ad: &[u8], text: &str) -> Result<Signed> {
    ensure!(text.len() <= 64 * 1024, "message trop grand");
    let sealed = B64.decode(text.trim().as_bytes()).context("message illisible")?;
    Ok(serde_json::from_slice(&crypto::open(key, ad, &sealed)?)?)
}

fn verify_signed(signed: &Signed, public: &[u8], context: &[u8]) -> Result<()> {
    let sig = B64.decode(&signed.sig).context("signature illisible")?;
    crypto::verify(public, &[context, signed.body.as_bytes()].concat(), &sig)
}

#[derive(Serialize, Deserialize)]
struct Hello {
    v: u32,
    versions: Vec<u32>,
    identity: String,
    ephemeral: String,
    name: String,
    caps: Caps,
}

#[derive(Serialize, Deserialize)]
struct Accept {
    v: u32,
    version: u32,
    name: String,
    caps: Caps,
}

fn key32(text: &str) -> Result<[u8; 32]> {
    B64.decode(text)?.try_into().map_err(|_| anyhow!("clé invalide"))
}

/// Code de contrôle à six chiffres, affiché des deux côtés : il dépend de l'invitation et du Hello.
fn check_code(code_raw: &[u8], hello_body: &str) -> String {
    let hash = crypto::sha256(&[b"printr check".as_slice(), code_raw, hello_body.as_bytes()].concat());
    let n = u32::from_be_bytes(hash[..4].try_into().expect("4 octets")) % 1_000_000;
    format!("{:03} {:03}", n / 1000, n % 1000)
}

/// Clé de la paire : X25519 des deux clés éphémères, salée par l'empreinte de tout l'échange.
fn pair_key(shared: &[u8; 32], code_raw: &[u8], hello_body: &str, accept_body: &str) -> [u8; 32] {
    let mut transcript = Vec::new();
    for part in [code_raw, hello_body.as_bytes(), accept_body.as_bytes()] {
        transcript.extend((part.len() as u32).to_be_bytes());
        transcript.extend(part);
    }
    crypto::hkdf(shared, &crypto::sha256(&transcript), b"printr pair v1")
}

fn diffie_hellman(secret: &StaticSecret, public: &[u8; 32]) -> Result<[u8; 32]> {
    let shared = secret.diffie_hellman(&PublicKey::from(*public));
    // Une clé publique de petit ordre donnerait un secret connu de tous.
    ensure!(shared.was_contributory(), "clé éphémère invalide");
    Ok(*shared.as_bytes())
}

fn new_peer(
    name: String,
    identity: &[u8; 32],
    key: [u8; 32],
    server: &str,
    mine: &str,
    caps: Caps,
    now: DateTime<Utc>,
) -> Peer {
    let theirs = crypto::fingerprint(identity);
    Peer {
        topic_in: topic(&key, &theirs, mine),
        topic_out: topic(&key, mine, &theirs),
        id: theirs,
        name,
        identity: B64.encode(identity),
        key: B64.encode(key),
        server: server.to_owned(),
        caps,
        paired_at: now,
        last_seen: Some(now),
        rules: Rules::default(),
        senders: None,
        seen: Default::default(),
    }
}

// ---- Côté A : l'invitation ----

/// Crée une invitation vers `server`, valable `INVITATION_HOURS` heures.
pub fn invite(identity: &Identity, server: &str, now: DateTime<Utc>) -> Result<Invitation> {
    let server = valid_server(server)?;
    let secret: [u8; 16] = crypto::random();
    let ephemeral = StaticSecret::from(crypto::random::<32>());
    let raw = encode_code(&server, &identity.public(), PublicKey::from(&ephemeral).as_bytes(), &secret);
    Ok(Invitation {
        id: rendezvous(&secret),
        server,
        code: format!("{CODE_PREFIX}{}", base32::encode(&raw)),
        ephemeral: B64.encode(ephemeral.to_bytes()),
        created: now,
        expires: now + Duration::hours(INVITATION_HOURS),
    })
}

/// Demande reçue sur une invitation : à accepter ou refuser par l'administrateur.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Request {
    /// L'invitation concernée (son sujet de rendez-vous).
    pub invitation: String,
    pub name: String,
    /// Empreinte de l'instance qui demande.
    pub fingerprint: String,
    pub check: String,
    pub caps: Caps,
    pub received: DateTime<Utc>,
    identity: String,
    ephemeral: String,
    hello: String,
}

/// Ouvre un message reçu sur le sujet de rendez-vous de `invitation`. Une erreur veut dire « pas un
/// Hello valide » : on l'ignore.
pub fn open_hello(invitation: &Invitation, text: &str, now: DateTime<Utc>) -> Result<Request> {
    ensure!(invitation.expires > now, "invitation expirée");
    let code = parse_code(&invitation.code)?;
    let signed = open_signed(&invitation_key(&code.secret), AD_HELLO, text)?;
    let hello: Hello = serde_json::from_str(&signed.body)?;
    ensure!(hello.versions.contains(&PROTOCOL), "aucune version du protocole en commun");
    let identity = key32(&hello.identity)?;
    verify_signed(&signed, &identity, AD_HELLO)?;
    key32(&hello.ephemeral)?;
    ensure!(identity != code.inviter, "invitation utilisée par l'instance qui l'a créée");
    Ok(Request {
        invitation: invitation.id.clone(),
        name: clean_name(&hello.name).context("nom manquant")?,
        fingerprint: crypto::fingerprint(&identity),
        check: check_code(&code.raw, &signed.body),
        caps: hello.caps,
        received: now,
        identity: hello.identity,
        ephemeral: hello.ephemeral,
        hello: signed.body,
    })
}

/// Accepte une demande : le nouveau pair, et l'*Accept* à publier sur le sujet de rendez-vous.
/// L'invitation est alors consommée (à retirer par l'appelant).
pub fn accept(
    invitation: &Invitation,
    request: &Request,
    identity: &Identity,
    name: &str,
    caps: Caps,
    now: DateTime<Utc>,
) -> Result<(Peer, String)> {
    ensure!(request.invitation == invitation.id, "demande d'une autre invitation");
    let code = parse_code(&invitation.code)?;
    let body = serde_json::to_value(Accept {
        v: PROTOCOL,
        version: PROTOCOL,
        name: clean_name(name).context("nom de l'instance manquant")?,
        caps,
    })?;
    let signed = sign(identity, AD_ACCEPT, &body)?;
    let ephemeral = StaticSecret::from(key32(&invitation.ephemeral)?);
    let shared = diffie_hellman(&ephemeral, &key32(&request.ephemeral)?)?;
    let key = pair_key(&shared, &code.raw, &request.hello, &signed.body);
    let peer = new_peer(
        request.name.clone(),
        &key32(&request.identity)?,
        key,
        &invitation.server,
        &identity.fingerprint(),
        request.caps.clone(),
        now,
    );
    Ok((peer, seal_signed(&invitation_key(&code.secret), AD_ACCEPT, &signed)?))
}

// ---- Côté B : l'invitation reçue ----

/// Invitation utilisée ici : le Hello est parti, on attend l'*Accept*.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Joining {
    /// Sujet de rendez-vous, où arrivera la réponse.
    pub topic: String,
    pub server: String,
    /// Empreinte de l'instance qui invite.
    pub fingerprint: String,
    pub check: String,
    pub started: DateTime<Utc>,
    pub expires: DateTime<Utc>,
    /// Le Hello chiffré, à republier si besoin.
    pub hello_sealed: String,
    code: String,
    ephemeral: String,
    hello: String,
}

/// Utilise une invitation : l'état à garder, avec le Hello chiffré à publier sur `Joining::topic`.
pub fn join(identity: &Identity, code_text: &str, name: &str, caps: Caps, now: DateTime<Utc>) -> Result<Joining> {
    let code = parse_code(code_text)?;
    if code.inviter == identity.public() {
        bail!("c'est une invitation de cette instance");
    }
    let ephemeral = StaticSecret::from(crypto::random::<32>());
    let body = serde_json::to_value(Hello {
        v: PROTOCOL,
        versions: vec![PROTOCOL],
        identity: B64.encode(identity.public()),
        ephemeral: B64.encode(PublicKey::from(&ephemeral).as_bytes()),
        name: clean_name(name).context("nom de l'instance manquant")?,
        caps,
    })?;
    let signed = sign(identity, AD_HELLO, &body)?;
    Ok(Joining {
        topic: rendezvous(&code.secret),
        server: code.server.clone(),
        fingerprint: crypto::fingerprint(&code.inviter),
        check: check_code(&code.raw, &signed.body),
        started: now,
        expires: now + Duration::hours(INVITATION_HOURS),
        hello_sealed: seal_signed(&invitation_key(&code.secret), AD_HELLO, &signed)?,
        code: code_text.trim().to_owned(),
        ephemeral: B64.encode(ephemeral.to_bytes()),
        hello: signed.body,
    })
}

/// Ouvre la réponse de l'instance qui invite : le nouveau pair. Une erreur veut dire « pas un
/// Accept valide » (notre propre Hello, relu sur le même sujet, par exemple) : on l'ignore.
pub fn finish(joining: &Joining, identity: &Identity, text: &str, now: DateTime<Utc>) -> Result<Peer> {
    ensure!(joining.expires > now, "invitation expirée");
    let code = parse_code(&joining.code)?;
    let signed = open_signed(&invitation_key(&code.secret), AD_ACCEPT, text)?;
    verify_signed(&signed, &code.inviter, AD_ACCEPT)?;
    let accept: Accept = serde_json::from_str(&signed.body)?;
    ensure!(accept.version == PROTOCOL, "version du protocole inconnue");
    let ephemeral = StaticSecret::from(key32(&joining.ephemeral)?);
    let shared = diffie_hellman(&ephemeral, &code.ephemeral)?;
    let key = pair_key(&shared, &code.raw, &joining.hello, &signed.body);
    Ok(new_peer(
        clean_name(&accept.name).context("nom manquant")?,
        &code.inviter,
        key,
        &code.server,
        &identity.fingerprint(),
        accept.caps,
        now,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(dots: u32) -> Caps {
        Caps { paper_dots: dots, ..Caps::local() }
    }

    /// Tout le jumelage, chaque message passant par du texte, comme sur ntfy.
    fn pair(server: &str) -> (Identity, Identity, Peer, Peer, Invitation, Joining, Request) {
        let now = Utc::now();
        let (a, b) = (Identity::generate(), Identity::generate());
        let invitation = invite(&a, server, now).unwrap();
        // Enregistrée puis relue : l'invitation survit à un redémarrage.
        let invitation: Invitation = serde_json::from_str(&serde_json::to_string(&invitation).unwrap()).unwrap();
        let joining = join(&b, &invitation.code.to_lowercase(), "Chez Sophie", caps(576), now).unwrap();
        assert_eq!(joining.topic, invitation.id);
        assert_eq!(joining.server, invitation.server);
        let request = open_hello(&invitation, &joining.hello_sealed, now).unwrap();
        let (peer_b, accept_sealed) = accept(&invitation, &request, &a, "Maison", caps(512), now).unwrap();
        let peer_a = finish(&joining, &b, &accept_sealed, now).unwrap();
        (a, b, peer_a, peer_b, invitation, joining, request)
    }

    #[test]
    fn both_sides_derive_the_same_pair() {
        let (a, b, peer_a, peer_b, _, joining, request) = pair(DEFAULT_SERVER);
        assert_eq!(peer_a.key, peer_b.key);
        assert_eq!(peer_a.id, a.fingerprint());
        assert_eq!(peer_b.id, b.fingerprint());
        assert_eq!((peer_a.name.as_str(), peer_b.name.as_str()), ("Maison", "Chez Sophie"));
        assert_eq!((peer_a.caps.paper_dots, peer_b.caps.paper_dots), (512, 576));
        // Le sujet de l'un est celui de l'autre, à l'envers, et les deux sens diffèrent.
        assert_eq!(peer_a.topic_out, peer_b.topic_in);
        assert_eq!(peer_a.topic_in, peer_b.topic_out);
        assert_ne!(peer_a.topic_in, peer_a.topic_out);
        assert!(peer_a.topic_in.len() <= 64 && peer_a.topic_in.chars().all(|c| c.is_ascii_alphanumeric()));
        // Le même code de contrôle des deux côtés.
        assert_eq!(joining.check, request.check);
        assert_eq!(request.fingerprint, b.fingerprint());
        assert_eq!(joining.fingerprint, a.fingerprint());
        // Et les enveloppes passent.
        let key = peer_a.key().unwrap();
        let env =
            crypto::seal_envelope(&key, &b.fingerprint(), &a.fingerprint(), &serde_json::json!({"x": 1})).unwrap();
        assert!(crypto::open_envelope(&peer_b.key().unwrap(), &peer_b.id, &a.fingerprint(), &env).is_ok());
    }

    #[test]
    fn two_pairings_share_nothing() {
        let (_, _, p1, ..) = pair(DEFAULT_SERVER);
        let (_, _, p2, ..) = pair(DEFAULT_SERVER);
        assert_ne!(p1.key, p2.key);
        assert_ne!(p1.topic_in, p2.topic_in);
    }

    #[test]
    fn invitation_codes() {
        let a = Identity::generate();
        let now = Utc::now();
        let default = invite(&a, DEFAULT_SERVER, now).unwrap();
        assert!(default.code.starts_with("PRINTR1:"));
        assert!(default.code.len() < 145, "{}", default.code.len());
        // Lisible même découpé, en minuscules, avec des espaces.
        let spaced: String = default
            .code
            .chars()
            .enumerate()
            .flat_map(|(i, c)| (i > 8 && i % 4 == 0).then_some(' ').into_iter().chain(std::iter::once(c)))
            .collect();
        assert!(parse_code(&format!("  {}  ", spaced.to_lowercase())).is_ok());
        // Un autre serveur fait partie du code.
        let other = invite(&a, "https://ntfy.envs.net/", now).unwrap();
        assert_eq!(other.server, "https://ntfy.envs.net");
        assert_eq!(parse_code(&other.code).unwrap().server, "https://ntfy.envs.net");
        assert!(invite(&a, "http://ntfy.example.com", now).is_err());
        assert!(invite(&a, "http://127.0.0.1:2586", now).is_ok());
        // Codes abîmés.
        assert!(parse_code("PRINTR1:").is_err());
        assert!(parse_code("bonjour").is_err());
        assert!(parse_code(&default.code[..default.code.len() - 4]).is_err());
    }

    #[test]
    fn expired_invitation() {
        let now = Utc::now();
        let (a, b) = (Identity::generate(), Identity::generate());
        let invitation = invite(&a, DEFAULT_SERVER, now).unwrap();
        let joining = join(&b, &invitation.code, "B", Caps::local(), now).unwrap();
        let later = now + Duration::hours(INVITATION_HOURS + 1);
        assert!(open_hello(&invitation, &joining.hello_sealed, later).is_err());
    }

    #[test]
    fn hello_needs_the_invitation() {
        let now = Utc::now();
        let (a, b) = (Identity::generate(), Identity::generate());
        let invitation = invite(&a, DEFAULT_SERVER, now).unwrap();
        let other = invite(&a, DEFAULT_SERVER, now).unwrap();
        // Un Hello fait pour une autre invitation ne s'ouvre pas avec celle-ci.
        let joining = join(&b, &other.code, "B", Caps::local(), now).unwrap();
        assert!(open_hello(&invitation, &joining.hello_sealed, now).is_err());
        // On ne s'invite pas soi-même.
        assert!(join(&a, &invitation.code, "A", Caps::local(), now).is_err());
        // Un nom vide est refusé.
        assert!(join(&b, &invitation.code, "   ", Caps::local(), now).is_err());
    }

    #[test]
    fn forged_messages_are_refused() {
        let now = Utc::now();
        let (a, b, mallory) = (Identity::generate(), Identity::generate(), Identity::generate());
        let invitation = invite(&a, DEFAULT_SERVER, now).unwrap();
        let code = parse_code(&invitation.code).unwrap();
        let joining = join(&b, &invitation.code, "B", Caps::local(), now).unwrap();
        let k = invitation_key(&code.secret);

        // Un Hello dont la signature ne correspond pas à l'identité annoncée.
        let mut signed = open_signed(&k, AD_HELLO, &joining.hello_sealed).unwrap();
        signed.sig = B64.encode(mallory.sign(&[AD_HELLO, signed.body.as_bytes()].concat()));
        assert!(open_hello(&invitation, &seal_signed(&k, AD_HELLO, &signed).unwrap(), now).is_err());

        // Un Accept signé par une autre clé que celle de l'invitation (quelqu'un qui connaît le
        // code mais n'est pas A) : B le refuse.
        let request = open_hello(&invitation, &joining.hello_sealed, now).unwrap();
        let (_, accept_sealed) = accept(&invitation, &request, &mallory, "Faux", Caps::local(), now).unwrap();
        assert!(finish(&joining, &b, &accept_sealed, now).is_err());

        // Son propre Hello, relu sur le sujet de rendez-vous, n'est pas un Accept.
        assert!(finish(&joining, &b, &joining.hello_sealed, now).is_err());
        // Ni l'inverse.
        let (_, good) = accept(&invitation, &request, &a, "A", Caps::local(), now).unwrap();
        assert!(open_hello(&invitation, &good, now).is_err());
        assert!(finish(&joining, &b, &good, now).is_ok());
    }

    #[test]
    fn small_order_keys_are_refused() {
        let secret = StaticSecret::from(crypto::random::<32>());
        assert!(diffie_hellman(&secret, &[0u8; 32]).is_err());
    }
}
