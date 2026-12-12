//! Client ntfy du jumelage : publier une enveloppe sur un sujet, lire ce qui arrive sur les nôtres.
//!
//! ntfy (https://ntfy.sh) est un service public de publication / abonnement en HTTP : on publie
//! par `POST /<sujet>`, on lit un flux JSON (`GET /<s1>,<s2>/json`), et `since` rend ce qui est
//! arrivé pendant une absence (12 h sur ntfy.sh). Il ne voit que des enveloppes chiffrées.
//!
//! On reprend à l'heure du dernier message vu (`Cursor`), pas à son identifiant : sur un abonnement
//! à plusieurs sujets, ntfy ne trouve l'identifiant que dans son propre sujet et renvoie tout le
//! reste depuis le début.

use std::io::{BufRead, BufReader, Read};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::crypto::MAX_ENVELOPE;

/// Au-delà, l'enveloppe part en pièce jointe (ntfy limite le texte d'un message à 4096 octets).
pub const INLINE_MAX: usize = 3900;
/// Durée d'un abonnement : passé ce délai, on se réabonne avec `since`. Une connexion morte sans
/// le dire (box qui oublie la connexion) est ainsi remplacée en quelques minutes, sans rien perdre.
pub const STREAM_LIFETIME: Duration = Duration::from_secs(5 * 60);
/// Ligne du flux, au plus (un message fait au plus 4 Ko de texte, plus son JSON).
const LINE_MAX: u64 = 64 * 1024;

/// Un événement du flux ntfy.
#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: String,
    pub time: i64,
    /// « open », « keepalive », « message », « poll_request ».
    pub event: String,
    #[serde(default)]
    pub topic: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub attachment: Option<Attachment>,
}

#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub url: String,
    #[serde(default)]
    pub size: Option<u64>,
}

/// Où reprendre la lecture : l'heure du dernier message vu (incluse par `since`), et les
/// identifiants déjà vus à cette heure-là, pour ne pas les traiter deux fois.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Cursor {
    pub time: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<String>,
}

impl Cursor {
    /// Reprendre à cette heure-là (date Unix) : à la création d'une paire, par exemple.
    pub fn at(time: i64) -> Self {
        Self { time, ids: Vec::new() }
    }

    pub fn since(&self) -> String {
        self.time.to_string()
    }

    /// Un message nouveau, à traiter ? Avance le curseur.
    pub fn advance(&mut self, message: &Message) -> bool {
        if message.event != "message" || message.time < self.time || self.ids.contains(&message.id) {
            return false;
        }
        if message.time > self.time {
            self.time = message.time;
            self.ids.clear();
        }
        self.ids.push(message.id.clone());
        true
    }
}

/// Limite de publication atteinte (`429`), avec le délai suggéré par le serveur.
#[derive(Debug)]
pub struct RateLimited(pub Option<u64>);

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(s) => write!(f, "limite du serveur ntfy atteinte, réessayer dans {s} s"),
            None => write!(f, "limite du serveur ntfy atteinte"),
        }
    }
}

impl std::error::Error for RateLimited {}

/// Un serveur ntfy.
pub struct Server {
    base: String,
    token: Option<String>,
    agent: ureq::Agent,
    stream: ureq::Agent,
}

impl Server {
    /// `public_only` : refuser toute adresse non publique (serveur venu d'une invitation, que
    /// l'administrateur n'a pas choisi lui-même).
    pub fn new(base: &str, token: Option<&str>, public_only: bool) -> Self {
        Self::with_stream_lifetime(base, token, public_only, STREAM_LIFETIME)
    }

    /// Pareil, avec une autre durée d'abonnement (tests, laboratoire).
    pub fn with_stream_lifetime(base: &str, token: Option<&str>, public_only: bool, lifetime: Duration) -> Self {
        let config = |body: Duration| {
            ureq::Agent::config_builder()
                .http_status_as_error(false)
                .timeout_connect(Some(Duration::from_secs(15)))
                .timeout_recv_response(Some(Duration::from_secs(30)))
                .timeout_send_body(Some(Duration::from_secs(60)))
                .timeout_recv_body(Some(body))
                .user_agent(concat!("printr/", env!("CARGO_PKG_VERSION")))
                .build()
        };
        Self {
            base: base.trim_end_matches('/').to_owned(),
            token: token.map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned),
            agent: crate::net::agent_with_config(public_only, config(Duration::from_secs(60))),
            stream: crate::net::agent_with_config(public_only, config(lifetime)),
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    fn auth<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.token {
            Some(token) => request.header("Authorization", format!("Bearer {token}")),
            None => request,
        }
    }

    /// Publie une enveloppe : en texte si elle est courte, en pièce jointe sinon. Rend l'identifiant
    /// du message.
    pub fn publish(&self, topic: &str, envelope: &str) -> Result<String> {
        let url = format!("{}/{topic}", self.base);
        let response = if envelope.len() <= INLINE_MAX {
            self.auth(self.agent.post(&url)).send(envelope)
        } else {
            self.auth(self.agent.put(&url)).header("Filename", "printr").send(envelope)
        }
        .with_context(|| format!("publication sur {}", self.base))?;
        let status = response.status().as_u16();
        if status == 429 {
            let retry = response.headers().get("Retry-After").and_then(|v| v.to_str().ok()?.trim().parse().ok());
            return Err(RateLimited(retry).into());
        }
        let mut body = response.into_body();
        ensure!((200..300).contains(&status), "publication refusée par {} ({status})", self.base);
        let message: Message = body.read_json().context("réponse de ntfy illisible")?;
        Ok(message.id)
    }

    /// Ce qui est arrivé sur ces sujets depuis `since` (une date Unix, ou « all »), sans attendre
    /// (le service s'abonne : la relecture ne sert qu'aux tests contre un vrai serveur).
    #[cfg(test)]
    pub fn poll(&self, topics: &[String], since: &str) -> Result<Vec<Message>> {
        let url = format!("{}/{}/json", self.base, topics.join(","));
        let response = self
            .auth(self.agent.get(&url))
            .query("poll", "1")
            .query("since", since)
            .call()
            .with_context(|| format!("lecture de {}", self.base))?;
        let status = response.status().as_u16();
        ensure!((200..300).contains(&status), "lecture refusée par {} ({status})", self.base);
        let mut out = Vec::new();
        read_lines(response.into_body().into_with_config().limit(u64::MAX).reader(), |m| {
            out.push(m);
            true
        })?;
        Ok(out)
    }

    /// S'abonne à ces sujets depuis `since` et passe chaque événement à `f`, jusqu'à ce que `f`
    /// rende `false`, que le serveur coupe, ou que `STREAM_LIFETIME` soit écoulé (fin normale :
    /// l'appelant se réabonne depuis son `Cursor`).
    pub fn stream(&self, topics: &[String], since: &str, f: impl FnMut(Message) -> bool) -> Result<()> {
        ensure!(!topics.is_empty(), "aucun sujet");
        let url = format!("{}/{}/json", self.base, topics.join(","));
        let response = self
            .auth(self.stream.get(&url))
            .query("since", since)
            .call()
            .with_context(|| format!("abonnement à {}", self.base))?;
        let status = response.status().as_u16();
        ensure!((200..300).contains(&status), "abonnement refusé par {} ({status})", self.base);
        match read_lines(response.into_body().into_with_config().limit(u64::MAX).reader(), f) {
            // Délai écoulé : la fin prévue d'un abonnement.
            Err(e) if is_timeout(&e) => Ok(()),
            other => other,
        }
    }

    /// Le texte d'un message : son corps, ou sa pièce jointe, téléchargée seulement si elle est
    /// sur ce serveur (un message publié par un inconnu peut annoncer n'importe quelle adresse).
    pub fn content(&self, message: &Message) -> Result<String> {
        let Some(attachment) = &message.attachment else {
            return Ok(message.message.clone().unwrap_or_default());
        };
        ensure!(attachment.url.starts_with(&format!("{}/file/", self.base)), "pièce jointe hors du serveur");
        ensure!(attachment.size.unwrap_or(0) <= MAX_ENVELOPE as u64, "pièce jointe trop grande");
        let response = self.auth(self.agent.get(&attachment.url)).call()?;
        let status = response.status().as_u16();
        if status == 404 {
            bail!("pièce jointe expirée");
        }
        ensure!((200..300).contains(&status), "pièce jointe refusée ({status})");
        Ok(response.into_body().into_with_config().limit(MAX_ENVELOPE as u64).read_to_string()?)
    }
}

fn is_timeout(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<ureq::Error>().is_some_and(|e| matches!(e, ureq::Error::Timeout(_)))
            || c.downcast_ref::<std::io::Error>().is_some_and(|e| {
                matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)
                    || e.get_ref().is_some_and(|inner| {
                        inner.downcast_ref::<ureq::Error>().is_some_and(|e| matches!(e, ureq::Error::Timeout(_)))
                    })
            })
    })
}

/// Lit un flux JSON ligne par ligne ; les lignes illisibles sont ignorées, les trop longues
/// interrompent la lecture.
fn read_lines(reader: impl Read, mut f: impl FnMut(Message) -> bool) -> Result<()> {
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    loop {
        line.clear();
        let n = (&mut reader).take(LINE_MAX).read_line(&mut line)?;
        if n == 0 {
            return Ok(());
        }
        ensure!(line.ends_with('\n') || (n as u64) < LINE_MAX, "ligne trop longue dans le flux ntfy");
        let Ok(message) = serde_json::from_str::<Message>(line.trim()) else { continue };
        if !f(message) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_stream() {
        let stream = concat!(
            r#"{"id":"o1","time":1,"event":"open","topic":"a,b"}"#,
            "\n",
            "pas du JSON\n",
            r#"{"id":"m1","time":2,"event":"message","topic":"a","message":"hello"}"#,
            "\n",
            r#"{"id":"m2","time":3,"event":"message","topic":"b","message":"You received a file: printr","attachment":{"name":"printr","url":"https://ntfy.sh/file/m2.txt","size":5000}}"#,
            "\n",
            r#"{"id":"k1","time":4,"event":"keepalive","topic":"a,b"}"#,
        );
        let mut got = Vec::new();
        read_lines(stream.as_bytes(), |m| {
            got.push(m);
            true
        })
        .unwrap();
        assert_eq!(got.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["o1", "m1", "m2", "k1"]);
        assert_eq!(got[1].message.as_deref(), Some("hello"));
        assert_eq!(got[2].attachment.as_ref().unwrap().size, Some(5000));
        // S'arrête quand on le demande.
        let mut n = 0;
        read_lines(stream.as_bytes(), |_| {
            n += 1;
            n < 2
        })
        .unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn cursor() {
        let m = |id: &str, time: i64| Message {
            id: id.into(),
            time,
            event: "message".into(),
            topic: "t".into(),
            message: None,
            attachment: None,
        };
        let mut c = Cursor::at(10);
        assert!(!c.advance(&m("old", 9)));
        assert!(c.advance(&m("a", 10)));
        assert!(c.advance(&m("b", 10)));
        assert!(!c.advance(&m("a", 10)));
        assert!(c.advance(&m("c", 11)));
        assert_eq!(c, Cursor { time: 11, ids: vec!["c".into()] });
        assert!(!c.advance(&m("b", 10)));
        assert!(!c.advance(&Message { event: "keepalive".into(), ..m("k", 12) }));
        assert_eq!(c.since(), "11");
    }

    #[test]
    fn refuses_endless_lines() {
        let line = "x".repeat(LINE_MAX as usize + 10);
        assert!(read_lines(line.as_bytes(), |_| true).is_err());
    }

    #[test]
    fn attachments_must_be_on_the_server() {
        let server = Server::new("https://ntfy.sh/", None, true);
        assert_eq!(server.base(), "https://ntfy.sh");
        let message = |url: &str| Message {
            id: "m".into(),
            time: 0,
            event: "message".into(),
            topic: "t".into(),
            message: Some("You received a file".into()),
            attachment: Some(Attachment { url: url.into(), size: Some(10) }),
        };
        for url in ["http://192.168.1.1/admin", "https://ntfy.sh.evil.example/file/x", "https://evil.example/file/x"] {
            let e = server.content(&message(url)).unwrap_err().to_string();
            assert!(e.contains("hors du serveur"), "{url}: {e}");
        }
        let big = Message {
            attachment: Some(Attachment { url: "https://ntfy.sh/file/x".into(), size: Some(9 << 20) }),
            ..message("")
        };
        assert!(server.content(&big).is_err());
        let plain = Message { attachment: None, message: Some("enveloppe".into()), ..message("") };
        assert_eq!(server.content(&plain).unwrap(), "enveloppe");
    }

    /// Contre un vrai serveur ntfy (`scripts/ntfy-local.sh`) :
    /// `PRINTR_TEST_NTFY=http://127.0.0.1:2586 cargo test ntfy -- --ignored`
    #[test]
    #[ignore]
    fn against_a_real_server() {
        let base = std::env::var("PRINTR_TEST_NTFY").unwrap_or_else(|_| "http://127.0.0.1:2586".into());
        let server = Server::new(&base, None, false);
        let topic =
            format!("ptest{}", crate::pairing::base32::encode(&crate::pairing::crypto::random::<10>()).to_lowercase());
        let other = format!("{topic}x");
        let small = "a".repeat(100);
        let large = "b".repeat(200_000);
        server.publish(&topic, &small).unwrap();
        server.publish(&other, &large).unwrap();

        // Rattrapage : tout depuis le début, en texte ou en pièce jointe. ntfy.sh écrit ses messages
        // par lots : un message tout juste publié n'est relu qu'au bout d'un instant.
        std::thread::sleep(Duration::from_secs(2));
        let topics = vec![topic.clone(), other.clone()];
        let all = server.poll(&topics, "all").unwrap();
        let contents: Vec<String> = all.iter().map(|m| server.content(m).unwrap()).collect();
        assert_eq!(contents, [small.clone(), large.clone()]);
        // Le curseur ne laisse passer chaque message qu'une fois, même relu depuis la même seconde.
        let mut cursor = Cursor::default();
        assert!(all.iter().all(|m| cursor.advance(m)));
        let again = server.poll(&topics, &cursor.since()).unwrap();
        assert!(!again.is_empty() && again.iter().all(|m| !cursor.advance(m)));

        // Flux : un message publié pendant l'abonnement arrive.
        let publisher = {
            let (base, topic) = (base.clone(), topic.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(500));
                Server::new(&base, None, false).publish(&topic, "en direct").unwrap()
            })
        };
        let mut seen = Vec::new();
        server
            .stream(&topics, &cursor.since(), |m| {
                if cursor.advance(&m) {
                    seen.push(server.content(&m).unwrap());
                }
                seen.is_empty()
            })
            .unwrap();
        publisher.join().unwrap();
        assert_eq!(seen, ["en direct"]);

        // Un abonnement sans rien de neuf s'arrête de lui-même au bout de sa durée, sans erreur.
        let short = Server::with_stream_lifetime(&base, None, false, Duration::from_secs(2));
        let start = std::time::Instant::now();
        short.stream(&topics, &cursor.since(), |m| !cursor.clone().advance(&m)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
