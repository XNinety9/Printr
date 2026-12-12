# Pairing: printing on someone else's Printr

Design document for Printr 2.1 “Niépce”. Status: **draft, open for comments** (see
[issue #48](https://github.com/XNinety9/Printr/issues/48)).

## Goal

A family has a Printr at home. Grandma, an aunt or a partner far away has her own. Each can send a
ticket to the other's printer, as easily as to their own, without anybody opening a port, renting a
server or knowing what a domain name is.

- **Two full instances.** Each keeps its own accounts, tickets, admin and Claude key. Pairing only adds a
  trust link between them.
- **The recipient decides.** Who can print, when (quiet hours), how much (quota), and whether a ticket
  waits for approval. Rights are one-way: “Home can print at Sophie's” does not imply the reverse.
- **What you see is what prints.** The sender renders the ticket and sends the result. The recipient runs no
  block, holds no Claude key, and fetches nothing on the sender's behalf.
- **Works through any box or firewall.** Only outgoing HTTPS (port 443) is needed, the same as for
  the weather.
- **Nothing to host.** No relay run by the Printr project, so a broken home lab breaks nobody.

### Non-goals (for 2.1)

- Groups of more than two instances. Each pairing is a pair, but an instance can have several pairs.
- Rights per account on the recipient side. The recipient grants rights to the whole remote
  instance, and the sender's admin chooses which local accounts may use the pairing.
- Forward secrecy. The pair key is long-lived. Rekeying can come later (see [Future work](#future-work)).

## Transport: ntfy

Messages go through a public [ntfy](https://ntfy.sh) server, `https://ntfy.sh` by default.

ntfy is an open-source HTTP publish/subscribe service. A client publishes with a `POST` to
`https://ntfy.sh/<topic>`, and subscribers read a long-lived stream (`GET /<topic>/json`). They can
also fetch what they missed with `?since=<time>`, so the server holds messages for a recipient
that is offline. No account is needed: the topic name acts as a password.

### Why ntfy

We compared public, free, no-account services from a box on 13 November 2026. The scripts and
results are summed up below.

| Service | Kept for an offline recipient | Size | Verdict |
| --- | --- | --- | --- |
| **ntfy.sh** (and ntfy.envs.net, ntfy.adminforge.de) | 12 h (messages), 3 h (attachments) | 4 KB message, 2 MB attachment | A real service whose [terms](https://docs.ntfy.sh/terms/) allow anonymous free use, plain HTTPS |
| MQTT test brokers (HiveMQ, EMQX) | Persistent sessions, retention not published | 1 MB | Explicitly “not for production”, and no port 443 |
| MQTT test brokers (Mosquitto, Bevywise) | Session claimed, nothing delivered | 1 MB | Unsuitable |
| Nostr relays (39 tested) | Varies by relay | 64 KB to 4 MB | About ten accept and return data from an unknown key. Some big relays (damus, nostr.net) accept and then refuse to serve it, because their authentication is broken. Would need several relays and constant checking |
| iroh (peer-to-peer) | Nothing (both must be online) | — | n0's public relays are “not for production”, it needs UDP, and it pulls in an async stack |
| Tailscale | Nothing (both must be online) | — | An account per household, so not transparent |

The anonymous limits on ntfy.sh, as served by `https://ntfy.sh/v1/tiers` and counted per IP address:

| Limit | Value |
| --- | --- |
| Messages | 250 per day |
| Message retention | 12 h |
| Attachment size | 2 MB each, 20 MB in total |
| Attachment retention | 3 h |
| Download bandwidth | about 350 MB per day |

A family's traffic stays far below these limits. Subscribing does not count as publishing.

### Consequences for the design

- **The server is only a setting.** `PRINTR_PAIRING_SERVER` (`https://ntfy.sh` by default) can point at
  any ntfy, such as ntfy.envs.net or a self-hosted one. An optional `PRINTR_PAIRING_TOKEN` (empty by
  default) gives access to protected servers. Each pair records the server chosen when it was
  created, so changing the setting only affects new pairs.
- **The sender keeps every ticket until it is acknowledged** (see [Delivery](#delivery)). Retention on the
  server is a convenience, not a guarantee, so 12 h, 3 h or a server restart lose nothing. They only
  delay delivery.
- **ntfy sees metadata.** It sees IP addresses, topic names, timing and sizes. It never sees content,
  which is encrypted end to end.

## Identities and keys

Each instance creates, on first need:

- an **Ed25519 identity key**, which signs the pairing handshake. Its fingerprint (the first 10
  bytes of the SHA-256 of its public key, in base32, shown as `ABCD-EFGH-IJKL-MNOP`) identifies the
  instance in the app and in the protocol.
- an **instance name** chosen by the admin (“Home”, “Sophie's”), which is shown to peers.

Pairing derives one **pair key** of 32 bytes. Both sides store it. It encrypts and authenticates
every message of the pair.

Ed25519, ChaCha20-Poly1305 and HKDF-SHA256 come from `ring`, which Printr already uses for TLS. X25519
comes from `x25519-dalek`, because `ring` cannot save an X25519 private key, and a pending invitation
must survive a restart (automatic updates restart Printr).

`Expand` is HKDF-Expand alone (RFC 5869, §3.3), for keys that are already random: the invitation
secret and the pair key. Only the pair key itself goes through HKDF-Extract, from the X25519 shared
secret, salted with the hash of the transcript.

The identity key (PKCS#8), the pairs and their keys, and the pending invitations are stored in
`printr.json` under `pairing`, next to the password hashes and session tokens, which are just as
sensitive (mode 0660, shared with the `printr` group only). Backups (`backup.rs`) therefore include
them, so a restored instance stays paired. Restoring the same backup on two machines at once would
give them the same identity, which is why restoring is meant for replacing a machine.

## Pairing handshake

Pairing takes two admins and one invitation, sent however they like: a text message, an email, or a
ticket printed with a QR code and posted in an envelope.

```
 A (inviter)                         ntfy                          B (invitee)
 ───────────                         ────                          ───────────
 secret s, ephemeral X25519 eA
 subscribes to R = H(s, "rdv")
 invitation = {server, A's Ed25519 pub, eA pub, s}  ──── out of band ────▶
                                                                    ephemeral X25519 eB
                                                                    K_inv = Expand(s)
                               ◀── POST R: seal(K_inv, Hello) ──────
                                  Hello = {B's Ed25519 pub, eB pub, name, caps, versions}
                                  signed by B
 verifies, shows “Sophie's wants to pair”
 and a 6-digit check code
 admin accepts
 POST R: seal(K_inv, Accept) ────▶
   Accept = {name, caps, version} signed by A
                                                                    shows the same 6-digit code
 pair key = HKDF(X25519(eA, eB), transcript)  ==  pair key = HKDF(X25519(eB, eA), transcript)
```

1. **Invitation.** A's admin clicks *Invite a Printr*. A generates a random 128-bit secret `s` and an
   ephemeral X25519 key `eA`. The invitation is the text `PRINTR1:` followed by base32 of:
   - the code format version (1 byte);
   - the length of the server URL (1 byte), then the URL, left out when it is the default server;
   - A's Ed25519 public key (32 bytes);
   - `eA`'s public key (32 bytes);
   - `s` (16 bytes).

   It is about 140 characters long, in capitals so that a QR code stores it compactly. It is read
   regardless of case, spaces and dashes. The app also shows it as a QR code and can print it. It
   expires after 24 h or after one use. `s` and `eA` are kept in `Data.invitations` until then, so a
   restart does not kill it, and the admin can cancel it.
2. **Hello.** B's admin pastes or scans the invitation. B generates `eB` and publishes on the
   rendezvous topic `R = "r" + base32(Expand(s, "printr pairing rendezvous"))`. The message is a
   *Hello*, sealed with `K_inv = Expand(s, "printr pairing key")` (ChaCha20-Poly1305). Inside, its body
   is kept as the exact JSON text that B's identity key signed. It contains:
   - B's identity and ephemeral public keys;
   - B's name;
   - B's capabilities (see [Messages](#messages));
   - the protocol versions B supports.
3. **Check and accept.** A opens it, verifies the signature, and shows the request with a
   **6-digit check code** taken from the hash of the invitation and the Hello. A's admin accepts.
   A publishes an *Accept* on `R`, built the same way and signed with A's identity key: A's name,
   capabilities and chosen protocol version. B checks that signature against the key in the
   invitation, so only A can answer.
4. **Pair key.** Both sides compute
   `pair_key = HKDF(X25519(eA, eB), salt = SHA-256(transcript), info = "printr pair v1")`, where the
   transcript is the invitation, the Hello body and the Accept body, each preceded by its length. B
   shows its check code as soon as it sends the Hello. Admins
   who want certainty compare the codes on the phone. That catches a leaked invitation used by
   someone else first.

Only someone holding the invitation can produce a valid Hello. The check code then confirms that the
right person used it.

### Topics

Each direction of a pair has its own topic, derived from the pair key:
`topic(A→B) = "p" + base32(Expand(pair_key, "printr topic " + A_fp + ">" + B_fp))`, with 16 bytes of
output, in lower case (27 characters).

- **Unguessable**: about 128 bits.
- **Unlinkable**: two pairs share nothing, and the server cannot tell which topics belong to the
  same instance.
- **One stream per instance**: an instance subscribes to all its incoming topics at once, with
  `GET /<t1>,<t2>,…/json`.

### Revocation

Either admin can unpair at any time. Their side deletes the pair, stops subscribing, and sends a
best-effort *Revoke* so the other side can show “Sophie's unpaired”. Without that message, the
other side simply stops getting replies.

## Messages

### Envelope

Every message on a pair topic is one envelope, as text (base64url, no padding):

```
version (1 byte, = 1) | nonce (12 bytes, random) | ChaCha20-Poly1305(pair_key, nonce, payload, ad)
```

- **The associated data `ad`** is `"printr" | version | sender fingerprint | recipient fingerprint`,
  so a message cannot be replayed in the other direction or to another pair.
- **The payload** is deflate-compressed JSON (`flate2`, already a dependency). It is refused if it
  is larger than 2 MB once decompressed, or if the envelope is larger than 3 MB.
- **Envelopes up to 3,900 bytes** are published as the message body. **Larger ones** are uploaded
  as an attachment (`PUT` with a `Filename` header). The recipient downloads the attachment and
  handles it the same way.
- **Anything that fails to decrypt is dropped silently**: a stranger who learned a topic can only send
  noise.
- **Every payload carries a random 128-bit `id` and a `sent` time.** The recipient keeps the ids seen
  in the last 7 days and drops duplicates (retries, replays): a duplicate ticket is acknowledged again, never printed twice.
  It also drops anything sent more than 7 days ago, or dated more than a day ahead.

### Payload types

All payloads are JSON objects with `"type"`, `"id"` and `"sent"`. **Unknown types are acknowledged
as `unsupported` and otherwise ignored**, so a newer instance can talk to an older one.

| Type | Direction | Content |
| --- | --- | --- |
| `ticket` | sender → recipient | `from` (display name of the sending user), `label`, `doc` (see below), optional `reply_to` (id of a ticket received) |
| `ack` | recipient → sender | `ticket` (id), `status`: `received`, `queued` (printer away), `held` (quiet hours, until `until`), `awaiting_approval`, `printed` (with `at`), `refused` (with `reason`: `quota`, `rejected`, `invalid`, `not_allowed`, `unsupported`) |
| `caps` | both | `version`, `paper_dots` (512 or 576), `codepage` (858 or 850), `lang` (`fr` or `en`), `timezone`, `max_ticket_bytes`, `plain_headers` (true when `PRINTR_HEADER_STYLE=plain`, absent otherwise), and `printer` (`ready`, `missing`, `paper_out`, `cover_open`) |
| `revoke` | both | — |

`caps` is sent at pairing time, and again whenever one of its values changes. The printer state is
debounced, with at most one message per 10 minutes. It lets the sender show “Sophie's printer is
out of paper” before sending.

### The rendered ticket

The `doc` field is Printr's `Doc` (`src/doc.rs`) as data: a list of operations.

```json
[
  {"line": {"text": "Bonne fête, Sophie !", "bold": true, "size": 2, "align": "center"}},
  {"image": {"width": 512, "height": 300, "png": "<base64 of a 1-bit PNG>"}},
  {"qr": {"data": "https://…", "size": 6}},
  {"feed": 2},
  {"cut": true}
]
```

**The sender renders the ticket for the recipient's printer**, using the `caps` it received:
- text is wrapped at the recipient's paper width;
- characters are normalized for the recipient's code page;
- blocks are generated in the recipient's language.

The code supports this with `i18n::with_lang` and the thread-local override that `cp858` already
has; `raster::paper_dots()` needs the same override. The recipient renders the operations to ESC/POS
with its own settings, exactly as for a local ticket. The preview on the sender's side is that same
`Doc`, so it matches what will print.

Blocks therefore use the **sender's** data and settings: their weather location, their shopping
list, their family birthdays. That is intended. The sender composes the ticket, and the recipient
receives a finished page.

**The recipient checks every ticket before printing.** It refuses the ticket as `invalid` if any
limit is exceeded:

| Item | Limit |
| --- | --- |
| Operations | 4,000 |
| Line of text | 256 characters, then cut to the width of its style on this printer |
| Text size | 1 to 8 |
| Image width | at most `paper_dots` |
| Image height | 4,000 dots each, 12,000 in total |
| Image format | 1-bit grayscale PNG of at most 512 KB, decoded within its stated size |
| QR code | 1 KB of data, size 1 to 16 |
| Ticket length | about 2 m (15,000 dots, as estimated by `height_dots`) |
| Unknown operation or field | refused, not ignored |

Text is normalized again on arrival for the local code page, so control characters such as ESC
or GS, which would open ESC/POS commands, never reach the printer. A dithered 512 × 400 photo is
about 30 KB on the wire, so it goes as an attachment.

It never follows a URL and never runs a block.

## Delivery

### Sender side

A ticket for a peer goes into an **outbox**. Its rows are stored in `Data.outbox`, and the
envelopes in `outbox/`, next to the printer queue. It is published at once, then **republished until
a `received` ack arrives**: after 15 min, 1 h, 3 h, then every 6 h. After 3 days the sender gives up
and the history says “not delivered to Sophie's”.

Republishing reuses the same envelope and id, so the recipient prints it once. In a bad case, that
costs about 12 messages out of the 250 per day.

The history entry follows the acks, for example “Sent to Sophie's”, then “Waiting for quiet hours to
end (8:00)”, then “Printed at Sophie's at 8:02 ✓”.

### Recipient side

The pairing thread keeps one HTTP stream open on the pair server, for all its incoming topics. It
sends no keepalive of its own, because ntfy already sends one every 45 s. The stream is renewed
every 5 minutes, so that a connection silently dropped by a box is replaced quickly. After a
renewal or a disconnection, it subscribes again with backoff and `since=<time of the last message
seen>`. That catches up on anything published while it was away.

- **It resumes from a time, not a message id.** `since=<id>` only works within the topic that holds
  that message: on a stream of several topics, ntfy sends the other topics again from the start.
- **The time is inclusive**, so the thread also remembers the ids it has already handled at that
  second, and skips them.
- **A message published just before a new subscription can be missed**, because ntfy.sh writes its
  cache in batches. The sender's retries cover that case.

Each new envelope is decrypted, checked, then handled according to the pair's rules, in this
order:

1. **Allowed?** If the admin has paused this pair: `refused (not_allowed)`.
2. **Quota**: tickets per hour from this pair. The default is the same as `PRINTR_MAX_TICKETS_PER_HOUR`.
   When exceeded: `refused (quota)`.
3. **Quiet hours** (for example 21:00 to 8:00): `held`. The ticket waits on disk and prints when
   they end.
4. **Approval**, if enabled: `awaiting_approval`. The ticket appears in the app with *Print* and
   *Reject* buttons.
5. **Print**, through the usual path. If the printer is away, the existing queue applies and the
   status is `queued`, then `printed` once it comes out.

The local history shows the ticket as “from Pierre (Home)”, with the same preview rules as local
tickets.

## App

- **Settings → Pairing** (admin):
  - this instance's name and fingerprint;
  - *Invite a Printr*, which shows the code and QR, with a *Print the invitation* button;
  - *Join a Printr*, where the admin pastes or scans an invitation;
  - the list of pairs, each with its state (last seen, printer state), its rules (allowed, quiet
    hours, quota, approval), the local accounts allowed to send to it, and *Unpair*.
- **Composer and “little note”**: a *Print on* selector (*Home* / *Sophie's*), which only shows when
  pairs exist. The preview switches to the recipient's paper width.
- **History**: received tickets marked “from …”, sent tickets with their delivery status, and
  *Reply with a little note* on a received ticket.
- **Schedules**: a schedule can target a pair. It is rendered and sent at the scheduled time, so the
  weather is fresh. It is shown in the recipient's time zone (from `caps`). If the recipient is
  offline, the ticket arrives when it comes back, marked as late, as with the local queue.

## Threat model

| Who | Can | Cannot |
| --- | --- | --- |
| The ntfy server, or anyone on the network | See that two IP addresses exchange messages, their size and timing. Delay or drop messages, which the sender then shows as “not delivered” | Read or forge a ticket, link two pairs, or learn names |
| A stranger who learns a topic | Publish noise, which is dropped after a failed decryption | Print anything, or make the instance download from elsewhere: attachments are only fetched from the pair server's own `/file/` path |
| Someone who intercepts an invitation | Pair first, if they use it before the invitee. That is detected by the check code, and the admin rejects it | Use it twice, or use it after 24 h |
| Someone who sends a crafted invitation | Make the invitee talk to the ntfy server of their choice, which then sees its traffic for that pair | Make it reach the local network: a server that comes from an invitation is only contacted on public addresses, like the blocks' web requests |
| A paired peer, compromised or abusive | Send tickets within the recipient's rules (quota, quiet hours, approval) | Run code or blocks, make the recipient fetch a URL, exceed the decoding limits, or see the recipient's data. The recipient can revoke at any time |
| Someone with the recipient's data directory | Impersonate it to its peers | — (same exposure as the existing accounts and keys; revoke and pair again) |

## Configuration

| Variable | Default | Role |
| --- | --- | --- |
| `PRINTR_PAIRING` | `on` | `off` disables pairing entirely (no thread, no stream) |
| `PRINTR_PAIRING_SERVER` | `https://ntfy.sh` | ntfy server for new pairs |
| `PRINTR_PAIRING_TOKEN` | (empty) | Access token for a protected ntfy server |

All three variables can also be set in the app's advanced settings.

## Testing

- **Unit tests**:
  - handshake transcript and check code (both sides compute the same key);
  - envelope round trip, wrong key, wrong direction, replay, expired message;
  - every `Doc` limit;
  - `Doc` serialization round trip, where rendering the ESC/POS of the original and of the decoded
    copy gives identical bytes.
- **Two-instance lab** (`scripts/labo-jumelage.sh`), like the update lab:
  - two instances on one machine, with separate data directories, ports and `Dump` printers;
  - a local ntfy (`scripts/ntfy-local.sh`, a pinned binary whose checksum is verified), so tests spend
    no ntfy.sh quota and can shorten its retention to test outages.

  It scripts the following:
  1. invite, join, accept;
  2. send, ack, print;
  3. quiet hours;
  4. stopping the recipient for 13 h, by setting the cache retention of the local ntfy to a few
     minutes, to check that retries deliver;
  5. a large ticket sent as an attachment;
  6. revocation.
- **Real test**: two Raspberry Pis with two printers, one at home and one on a separate network
  behind a box with no port forwarded, over ntfy.sh.

## Implementation plan

1. `Doc` as data: serialization, limits, and the paper width override.
2. Identity, envelope, pair storage, and the handshake. Tested without a network.
3. The ntfy client: stream, `since`, attachments (`scripts/ntfy-local.sh` runs a local server).
4. Delivery: outbox, acks, recipient rules, history.
5. App: pairing settings, *Print on*, statuses, reply, schedules to a peer.
6. Docs (guide in both languages, CHANGELOG), and the real test on two printers.

## Future work

- **Rekeying** with a fresh ephemeral exchange while both sides are online, for forward secrecy.
- **Short invitation codes** (like `7-crane-ocean`), using a PAKE so they can be read over the phone.
- **Moving a pair to another server** with a signed `move` message.
- **Rights per account on the recipient side.**
- **Direct delivery** when the recipient is reachable, for example behind a domain or on a tailnet,
  with ntfy kept as the fallback.

## Open questions

- **Ack for approval-required tickets**: should the sender see “Waiting for Sophie's approval”, or
  is that too revealing?
- **Default quiet hours**: none, or 21:00 to 8:00 on new pairs?
