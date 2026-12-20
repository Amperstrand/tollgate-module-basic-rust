//! Session tickets: a server-signed, memory-only HANDLE onto a session.
//!
//! Port of Go `src/merchant/session_ticket.go` at `0ebff6ff`: the envelope
//! (`ticketSigner`), the handle store (`ticketState`) and the errors that
//! name a ticket's own fault.
//!
//! A client's MAC is the session key, the byte meter's key and the gate's
//! delivery address at once, so a device that rotates its private address
//! arrives as a different customer and loses the session it paid for. A
//! ticket is the handle that lets a rebind move that session to the new
//! address. Two properties are deliberate, as in Go:
//!
//! - The ticket carries a handle and its lifetime, nothing else: no
//!   allotment, no metric, no MAC. It names a session; it never contains
//!   one. A ticket carrying the entitlement would be a portable credential
//!   worth stealing.
//! - The signing key is drawn from the OS when the process starts and
//!   written nowhere, and the store is process memory. A restart therefore invalidates every
//!   ticket by construction: the customer's access lives in the session
//!   record, the gate and the meter, none of which are in the ticket.
//!
//! The binding of a handle to a SESSION (the session record's own
//! `ticket_handle`) and the move itself live in [`super::SessionManager`].

use std::collections::HashMap;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;

/// Go `sessionTicketVersion`. Versioning the format is what lets a future
/// payload change be refused instead of misread.
pub const TICKET_VERSION: &str = "v1";

/// Go `defaultSessionTicketTTL`: how long a ticket is accepted. A ticket is a
/// handle, not a grant, so its lifetime is independent of the session's: an
/// expired ticket costs the client one more request, never paid-for access.
pub const DEFAULT_TICKET_TTL_SECS: u64 = 12 * 60 * 60;

/// Go `maxSessionAttachments`: the cap on the in-memory store. Expired
/// attachments are swept first and the oldest is evicted if the store is
/// still over the cap, so a busy router cannot grow it without bound.
pub const MAX_ATTACHMENTS: usize = 4096;

/// What is wrong with a ticket, in Go's terms. The two other refusals of the
/// ticket routes are not faults of the ticket: "no session" belongs to the
/// session record, and "the previous attachment is still authenticated"
/// belongs to the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketError {
    /// Go `ErrTicketMalformed`: not a ticket at all (wrong version, wrong
    /// shape, or a payload that is not the signed JSON).
    Malformed,
    /// Go `ErrTicketSignature`: the signature does not verify under this
    /// process's key. After a restart every previously issued ticket lands
    /// here, which is the intended memory-only behaviour.
    Signature,
    /// Go `ErrTicketExpired`: past its own expiry.
    Expired,
    /// Go `ErrTicketUnknown`: correctly signed, but this process has no
    /// attachment for the handle.
    Unknown,
}

/// The signed payload of a ticket (Go `SessionTicket`): a handle and its
/// lifetime, in Go's field order, so that an envelope built here is built
/// exactly as Go builds one.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionTicket {
    pub handle: String,
    pub iat: u64,
    pub exp: u64,
}

/// The binding of one session handle to the MAC its access is delivered to
/// (Go `sessionAttachment`). `attached_at` moves on every rebind; the handle
/// does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub handle: String,
    pub mac: String,
    pub issued_at: u64,
    pub expires_at: u64,
    pub attached_at: u64,
}

/// What a verified ticket says (Go `VerifiedSessionTicket`): the handle it
/// carries, and the delivery address that handle currently names. It grants
/// nothing by itself; what may be done with the answer is the caller's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedTicket {
    pub handle: String,
    pub issued_at: u64,
    pub expires_at: u64,
    pub mac: String,
}

/// This process's ticket key. Never persisted and never logged: it is the
/// only thing standing between a ticket and a payload anybody can write.
struct TicketSigner {
    key: [u8; 32],
}

impl TicketSigner {
    /// Authenticates the envelope body, version and payload exactly as they
    /// travel, so a re-encoding cannot change what was signed.
    fn sign(&self, body: &str) -> String {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC takes a key of any length");
        mac.update(body.as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    fn issue(&self, handle: &str, now: u64, ttl: u64) -> (String, SessionTicket) {
        let ticket = SessionTicket {
            handle: handle.to_string(),
            iat: now,
            exp: now + ttl,
        };
        let payload = serde_json::to_string(&ticket).expect("a ticket payload always serializes");
        let body = format!("{TICKET_VERSION}.{}", URL_SAFE_NO_PAD.encode(payload));
        let signature = self.sign(&body);
        (format!("{body}.{signature}"), ticket)
    }

    fn verify(&self, ticket: &str, now: u64) -> Result<SessionTicket, TicketError> {
        let mut parts = ticket.split('.');
        let (Some(version), Some(payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(TicketError::Malformed);
        };
        if version != TICKET_VERSION {
            return Err(TicketError::Malformed);
        }

        let body = format!("{version}.{payload}");
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| TicketError::Signature)?;
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC takes a key of any length");
        mac.update(body.as_bytes());
        // The comparison is constant-time in the signature's bytes.
        mac.verify_slice(&signature)
            .map_err(|_| TicketError::Signature)?;

        let raw = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| TicketError::Malformed)?;
        let ticket: SessionTicket =
            serde_json::from_slice(&raw).map_err(|_| TicketError::Malformed)?;
        if ticket.handle.is_empty() {
            return Err(TicketError::Malformed);
        }
        if now >= ticket.exp {
            return Err(TicketError::Expired);
        }
        Ok(ticket)
    }
}

/// The memory-only ticket state: the process key, the handle → attachment
/// store, and the clock and TTL a test can shrink.
pub struct TicketState {
    signer: TicketSigner,
    attachments: HashMap<String, Attachment>,
    ttl: u64,
    /// Unix seconds, replaceable so a test can move time (Go's `now func() time.Time`).
    now: fn() -> u64,
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// A fresh opaque handle (Go `newTicketHandle`): 16 random bytes, base64url.
/// Random rather than derived from the MAC or the session, so a handle tells
/// a reader nothing about the customer it names.
pub fn new_handle() -> String {
    let mut raw = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

impl TicketState {
    /// A state with a key drawn from the OS and Go's default TTL. Go builds
    /// its state lazily, on the first ticket; this one is built with the
    /// application state, so the key is drawn when the process starts.
    /// Nothing turns on the difference: the key is never written either way.
    pub fn new() -> Self {
        let mut key = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut key);
        Self::with_key(key, unix_secs, DEFAULT_TICKET_TTL_SECS)
    }

    /// A state under a known key, clock and TTL: for tests.
    pub fn with_key(key: [u8; 32], now: fn() -> u64, ttl: u64) -> Self {
        TicketState {
            signer: TicketSigner { key },
            attachments: HashMap::new(),
            ttl,
            now,
        }
    }

    /// The clock the state reads.
    pub fn now(&self) -> u64 {
        (self.now)()
    }

    /// Sign a ticket for `handle` and bind that handle to `mac` (Go
    /// `IssueSessionTicket`, the part after the session lookup). Returns the
    /// ticket and its expiry, Unix seconds.
    ///
    /// Issuing twice for one handle refreshes the binding's expiry; the
    /// handle, and so every earlier ticket for it, stays the same.
    pub fn issue(&mut self, handle: &str, mac: &str) -> (String, u64) {
        let now = (self.now)();
        let (ticket, payload) = self.signer.issue(handle, now, self.ttl);
        self.sweep(now);
        self.attachments.insert(
            handle.to_string(),
            Attachment {
                handle: handle.to_string(),
                mac: mac.to_string(),
                issued_at: payload.iat,
                expires_at: payload.exp,
                attached_at: now,
            },
        );
        (ticket, payload.exp)
    }

    /// Verify a ticket and report the handle it carries and the address that
    /// handle currently names (Go `VerifySessionTicket`).
    pub fn verify(&mut self, ticket: &str) -> Result<VerifiedTicket, TicketError> {
        let now = (self.now)();
        let payload = self.signer.verify(ticket, now)?;
        let attachment = self.attachment(&payload.handle, now)?;
        Ok(VerifiedTicket {
            handle: payload.handle,
            issued_at: payload.iat,
            expires_at: attachment.expires_at,
            mac: attachment.mac,
        })
    }

    /// The live binding for `handle`, refusing an expired one (Go
    /// `attachmentLocked`, which also drops it).
    fn attachment(&mut self, handle: &str, now: u64) -> Result<Attachment, TicketError> {
        match self.attachments.get(handle) {
            None => Err(TicketError::Unknown),
            Some(attachment) if now >= attachment.expires_at => {
                self.attachments.remove(handle);
                Err(TicketError::Expired)
            }
            Some(attachment) => Ok(attachment.clone()),
        }
    }

    /// Move the binding of `handle` to `mac`: the delivery address of the
    /// rebind. Returns the binding as it was, for an exact rollback when the
    /// new attachment cannot be authorized; `None` if the handle is not bound.
    pub fn move_attachment(&mut self, handle: &str, mac: &str) -> Option<Attachment> {
        let now = (self.now)();
        let attachment = self.attachments.get_mut(handle)?;
        let before = attachment.clone();
        attachment.mac = mac.to_string();
        attachment.attached_at = now;
        Some(before)
    }

    /// Put a binding back as `move_attachment` returned it.
    pub fn restore_attachment(&mut self, attachment: Attachment) {
        self.attachments
            .insert(attachment.handle.clone(), attachment);
    }

    /// Drop expired bindings, and then, if the store is still over its cap,
    /// the oldest ones (Go `sweepLocked`).
    fn sweep(&mut self, now: u64) {
        self.attachments
            .retain(|_, attachment| now < attachment.expires_at);
        while self.attachments.len() >= MAX_ATTACHMENTS {
            let oldest = self
                .attachments
                .values()
                .min_by_key(|attachment| attachment.attached_at)
                .map(|attachment| attachment.handle.clone());
            match oldest {
                Some(handle) => {
                    self.attachments.remove(&handle);
                }
                None => break,
            }
        }
    }
}

impl Default for TicketState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_700_000_000;

    fn fixed_key() -> [u8; 32] {
        let mut key = [0u8; 32];
        for (i, byte) in key.iter_mut().enumerate() {
            *byte = (i + 1) as u8;
        }
        key
    }

    thread_local! {
        // The clock the states under test read. Per thread, so tests that
        // move time run in parallel without seeing each other's instants.
        static CLOCK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    fn test_clock() -> u64 {
        CLOCK.with(|clock| clock.get())
    }

    /// Move the clock the states under test read.
    fn at(now: u64) {
        CLOCK.with(|clock| clock.set(now));
    }

    /// A state under the fixed key whose clock stands at `now`.
    fn new_state_at(now: u64, ttl: u64) -> TicketState {
        at(now);
        TicketState::with_key(fixed_key(), test_clock, ttl)
    }

    /// The envelope Go builds for this key, handle, clock and TTL, produced
    /// by running Go's own `ticketSigner.issue`.
    const GO_ENVELOPE: &str =
        "v1.eyJoYW5kbGUiOiJobmRsIiwiaWF0IjoxNzAwMDAwMDAwLCJleHAiOjE3MDAwNDMyMDB9\
                               .uhbJEONJ1t52zfnI2aRDLNWhw_7wSqSctnqquwHGb74";

    /// Go's for a full-length handle (16 random bytes, base64url) one second
    /// later with a one-second TTL.
    const GO_ENVELOPE_FULL_HANDLE: &str = "v1.eyJoYW5kbGUiOiJBQUVDQXdRRkJnY0lDUW9MREEwT0R4QVJFaE1VRlJZWEdCa2FHeHdkSGg4IiwiaWF0IjoxNzAwMDAwMDAxLCJleHAiOjE3MDAwMDAwMDJ9\
                                           .eHKp3QZDVjTo1cJ26tlao7sRWTQbfa7ZYmvUEKiw8Tk";

    fn payload_of(ticket: &str) -> serde_json::Value {
        let payload = ticket.split('.').nth(1).expect("a payload part");
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).expect("base64url payload"))
            .expect("a JSON payload")
    }

    #[test]
    fn the_envelope_is_built_exactly_as_go_builds_it() {
        let mut state = new_state_at(NOW, 12 * 60 * 60);
        let (ticket, expires_at) = state.issue("hndl", "02:11:22:33:44:55");
        assert_eq!(ticket, GO_ENVELOPE);
        assert_eq!(expires_at, NOW + 12 * 60 * 60);

        let mut state = new_state_at(NOW + 1, 1);
        let (ticket, _) = state.issue(
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
            "02:11:22:33:44:55",
        );
        assert_eq!(ticket, GO_ENVELOPE_FULL_HANDLE);
    }

    #[test]
    fn the_envelope_is_version_payload_signature_in_base64url_without_padding() {
        let (ticket, _) = new_state_at(NOW, 60).issue("hndl", "02:11:22:33:44:55");
        let parts: Vec<&str> = ticket.split('.').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], "v1");
        for part in &parts[1..] {
            assert!(
                !part.contains('=') && !part.contains('+') && !part.contains('/'),
                "{part} is raw base64url"
            );
        }
    }

    #[test]
    fn the_payload_is_a_handle_and_a_lifetime_and_nothing_else() {
        let (ticket, _) = new_state_at(NOW, 60).issue("hndl", "02:11:22:33:44:55");
        let payload = payload_of(&ticket);
        let object = payload.as_object().expect("an object");
        assert_eq!(
            object.len(),
            3,
            "no allotment, no metric, no MAC: {payload}"
        );
        assert_eq!(payload["handle"], "hndl");
        assert_eq!(payload["iat"], NOW);
        assert_eq!(payload["exp"], NOW + 60);
        // Go's own encoding of that payload, byte for byte.
        let raw = ticket.split('.').nth(1).expect("payload");
        assert_eq!(
            URL_SAFE_NO_PAD.decode(raw).expect("base64url"),
            br#"{"handle":"hndl","iat":1700000000,"exp":1700000060}"#
        );
    }

    #[test]
    fn an_issued_ticket_verifies_and_names_the_address_it_is_bound_to() {
        let mut state = new_state_at(NOW, 60);
        let (ticket, expires_at) = state.issue("hndl", "02:11:22:33:44:55");

        let verified = state
            .verify(&ticket)
            .expect("a ticket just issued verifies");
        assert_eq!(
            verified,
            VerifiedTicket {
                handle: "hndl".to_string(),
                issued_at: NOW,
                expires_at,
                mac: "02:11:22:33:44:55".to_string(),
            }
        );
    }

    #[test]
    fn issuing_again_keeps_the_handle_and_refreshes_the_binding() {
        let mut state = new_state_at(NOW, 60);
        let (first, first_expiry) = state.issue("hndl", "02:11:22:33:44:55");

        at(NOW + 30);
        let (second, second_expiry) = state.issue("hndl", "02:11:22:33:44:55");

        assert_ne!(first, second, "a new envelope each time");
        assert_eq!(second_expiry, first_expiry + 30);
        assert_eq!(
            state.verify(&first).expect("the first tab's ticket").handle,
            "hndl"
        );
        assert_eq!(
            state
                .verify(&second)
                .expect("the second tab's ticket")
                .handle,
            "hndl"
        );
        assert_eq!(state.attachments.len(), 1, "one binding for one session");
    }

    #[test]
    fn not_a_ticket_is_malformed() {
        let mut state = new_state_at(NOW, 60);
        for not_a_ticket in ["", "v1", "v1.only", "v1.a.b.c", "v2.a.b", "..", " v1.a.b"] {
            assert_eq!(
                state.verify(not_a_ticket),
                Err(TicketError::Malformed),
                "{not_a_ticket:?}"
            );
        }
    }

    #[test]
    fn a_payload_that_is_not_the_signed_json_is_malformed() {
        let mut state = new_state_at(NOW, 60);
        let key = fixed_key();
        let signer = TicketSigner { key };

        // Correctly signed, but the payload is not a ticket.
        for body in ["v1.bm90LWpzb24", "v1.W10", "v1.bnVsbA"] {
            let forged = format!("{body}.{}", signer.sign(body));
            assert_eq!(state.verify(&forged), Err(TicketError::Malformed), "{body}");
        }

        // Correctly signed JSON with no handle: nothing to name (Go's own
        // encoding of a handle-less payload).
        let body = format!(
            "v1.{}",
            URL_SAFE_NO_PAD.encode(br#"{"handle":"","iat":1,"exp":2}"#)
        );
        let forged = format!("{body}.{}", signer.sign(&body));
        assert_eq!(state.verify(&forged), Err(TicketError::Malformed));
    }

    #[test]
    fn a_changed_payload_or_signature_does_not_verify() {
        let mut state = new_state_at(NOW, 60);
        let (ticket, _) = state.issue("hndl", "02:11:22:33:44:55");

        let tampered_payload =
            ticket.replacen("eyJoYW5kbGUiOiJobmRsIiw", "eyJoYW5kbGUiOiJIV05IIiw", 1);
        assert_ne!(tampered_payload, ticket, "the replacement hit");
        assert_eq!(state.verify(&tampered_payload), Err(TicketError::Signature));

        let tampered_signature = format!("{}X", &ticket[..ticket.len() - 1]);
        assert_eq!(
            state.verify(&tampered_signature),
            Err(TicketError::Signature)
        );

        let not_base64 = format!("{}!!!!", &ticket[..ticket.rfind('.').expect("a dot") + 1]);
        assert_eq!(state.verify(&not_base64), Err(TicketError::Signature));
    }

    #[test]
    fn a_ticket_from_before_a_restart_does_not_verify() {
        // The key is drawn per process: a ticket signed under another key,
        // which is what every ticket looks like after a restart, is refused.
        let mut before = new_state_at(NOW, 60);
        let (ticket, _) = before.issue("hndl", "02:11:22:33:44:55");

        let mut other_key = fixed_key();
        other_key[31] ^= 0xff;
        let mut after_restart = TicketState::with_key(other_key, test_clock, 60);
        at(NOW + 1);

        assert_eq!(after_restart.verify(&ticket), Err(TicketError::Signature));
    }

    #[test]
    fn a_ticket_past_its_expiry_is_expired() {
        let mut state = new_state_at(NOW, 60);
        let (ticket, _) = state.issue("hndl", "02:11:22:33:44:55");

        at(NOW + 59);
        assert!(state.verify(&ticket).is_ok(), "still inside its lifetime");

        at(NOW + 60);
        assert_eq!(state.verify(&ticket), Err(TicketError::Expired));
    }

    #[test]
    fn a_correctly_signed_ticket_nobody_here_issued_a_binding_for_is_unknown() {
        let mut state = new_state_at(NOW, 60);
        let key = fixed_key();
        let signer = TicketSigner { key };

        let payload = br#"{"handle":"other","iat":1700000000,"exp":1700000060}"#;
        let body = format!("v1.{}", URL_SAFE_NO_PAD.encode(payload));
        let never_bound = format!("{body}.{}", signer.sign(&body));

        assert_eq!(state.verify(&never_bound), Err(TicketError::Unknown));
    }

    #[test]
    fn a_binding_older_than_its_ticket_is_dropped_and_refused_as_expired() {
        let mut state = new_state_at(NOW, 60);
        let (ticket, _) = state.issue("hndl", "02:11:22:33:44:55");
        // A binding that expired before the envelope did: the only way to
        // reach Go's `attachmentLocked` expiry branch.
        state.attachments.get_mut("hndl").expect("bound").expires_at = NOW + 10;

        at(NOW + 11);
        assert_eq!(state.verify(&ticket), Err(TicketError::Expired));
        assert!(state.attachments.is_empty(), "the dead binding is dropped");
        assert_eq!(state.verify(&ticket), Err(TicketError::Unknown));
    }

    #[test]
    fn moving_a_binding_keeps_its_handle_and_returns_what_it_was() {
        let mut state = new_state_at(NOW, 60);
        let (ticket, _) = state.issue("hndl", "02:11:22:33:44:55");

        at(NOW + 5);
        let before = state
            .move_attachment("hndl", "02:11:22:33:44:66")
            .expect("bound");
        assert_eq!(before.attached_at, NOW, "the binding as it was");

        let verified = state
            .verify(&ticket)
            .expect("the same ticket still verifies");
        assert_eq!(verified.handle, "hndl", "the handle does not move");
        assert_eq!(
            verified.mac, "02:11:22:33:44:66",
            "the delivery address does"
        );

        state.restore_attachment(before);
        assert_eq!(
            state.verify(&ticket).expect("still verifies").mac,
            "02:11:22:33:44:55",
            "an exact rollback"
        );
        assert_eq!(state.move_attachment("nobody", "02:11:22:33:44:66"), None);
    }

    #[test]
    fn expired_bindings_are_swept_and_the_store_stays_capped() {
        // Each binding gets its own instant: which one is oldest must not
        // depend on a tie (Go breaks a tie by map order, which is no rule).
        const TTL: u64 = 100_000;
        let mut state = new_state_at(NOW, TTL);
        for i in 0..MAX_ATTACHMENTS {
            at(NOW + i as u64);
            let _ = state.issue(&format!("h{i}"), "02:11:22:33:44:55");
        }
        // Go sweeps before it inserts: the store holds its full cap, and
        // the oldest binding makes room when the next ticket is issued.
        assert_eq!(state.attachments.len(), MAX_ATTACHMENTS);
        assert!(state.attachments.contains_key("h0"));

        let _ = state.issue("one-more", "02:11:22:33:44:55");
        assert_eq!(state.attachments.len(), MAX_ATTACHMENTS);
        assert!(
            !state.attachments.contains_key("h0"),
            "the oldest made room"
        );
        assert!(state.attachments.contains_key("h1"));

        let last_expiry = NOW + (MAX_ATTACHMENTS as u64 - 1) + TTL;
        at(last_expiry + 1);
        let (ticket, _) = state.issue("fresh", "02:11:22:33:44:55");
        assert_eq!(
            state.attachments.len(),
            1,
            "issuing sweeps every expired binding"
        );
        assert!(state.verify(&ticket).is_ok());
    }

    #[test]
    fn every_key_and_handle_is_drawn_fresh() {
        let a = TicketState::new();
        let b = TicketState::new();
        assert_ne!(a.signer.key, b.signer.key, "no two processes share a key");

        let handles: Vec<String> = (0..64).map(|_| new_handle()).collect();
        let distinct: std::collections::HashSet<&String> = handles.iter().collect();
        assert_eq!(distinct.len(), handles.len(), "handles do not repeat");
        for handle in &handles {
            assert_eq!(URL_SAFE_NO_PAD.decode(handle).expect("base64url").len(), 16);
            assert_eq!(handle.len(), 22);
        }
    }
}
