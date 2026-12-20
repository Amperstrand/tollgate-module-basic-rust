//! CustomerSession and SessionManager — session tracking with disk persistence.
//!
//! Sessions are persisted to `sessions.json` in the config directory on every
//! mutation, matching tollgate-module-basic-go's behavior. On startup the
//! SessionManager loads existing sessions from disk so that sessions survive
//! process restarts.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

// Wired here in the S13 NEW-lane audit: the file existed since #54 but
// was never declared, so none of its tests compiled or ran.
#[cfg(test)]
mod tests;
pub mod ticket;

const SAVE_DEBOUNCE_MS: u64 = 5000;

static NEXT_INSTANCE: Mutex<u64> = Mutex::new(0);

fn next_instance() -> u64 {
    // Behind a lock rather than an atomic: a 64-bit atomic does not exist
    // on every target this builds for.
    let mut next = NEXT_INSTANCE.lock().unwrap_or_else(|p| p.into_inner());
    *next += 1;
    *next
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Now, in whole seconds: what a session's expiry is written in.
fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// A single customer session keyed by MAC address.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CustomerSession {
    /// Client MAC address — the primary key.
    pub mac: String,
    /// Total allotment in millisatoshis (time metric) or bytes (bytes metric).
    pub allotment: u64,
    /// How much has been consumed so far.
    pub used: u64,
    /// Metric type: "bytes" or "time".
    pub metric: String,
    /// Unix timestamp when the session expires.
    pub expiry: u64,
    /// Unix timestamp when the session was granted.
    pub granted_at: u64,
    /// Durable idempotency keys for every grant applied to this session
    /// (e.g. `ln:<quote-id>`): lets settlement/reconciliation prove an
    /// allotment already reached `sessions.json` after a crash between
    /// the session flush and the marker write — the two files cannot be
    /// written atomically together, so the keys live in the session
    /// record. (Codex P1 on #68, round 5: the previous single slot let a
    /// second payment's id erase the first, so a restart re-granted the
    /// first payment.) Older files without the set load empty and have
    /// their slot id seeded into it.
    #[serde(default, skip_serializing_if = "std::collections::HashSet::is_empty")]
    pub applied_grants: std::collections::HashSet<String>,
    /// The most recent grant id — a single-slot mirror of the set, kept
    /// serialized for binaries that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_grant_id: Option<String>,
    /// What the session had consumed before the attachment it is currently
    /// delivered to (Go `Consumed`): a session rebind sets it, and nothing
    /// else does. Zero for every session that never moved, which keeps
    /// `used` meaning exactly what it always meant for them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub carried: u64,
    /// The gate counter reading the current attachment started from (Go
    /// `SetDataBaseline`): the attachment's own usage is a later reading
    /// minus this. None until a reading established it, which only a rebind
    /// does: a session that never moved is metered from the counter itself.
    /// Saved before the new address's gate is opened, so that recovery can
    /// tell a baseline it established from one it has yet to read, and never
    /// reads again over traffic the customer has used since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_baseline: Option<u64>,
    /// The handle of the session ticket issued for this session, and the
    /// horizon of the latest one: what lets a retirement path tell a record
    /// a customer may still come back for. Memory-only like Go's unexported
    /// fields: a restart invalidates every ticket, so there is nothing to
    /// persist.
    #[serde(skip)]
    pub ticket_handle: Option<String>,
    #[serde(skip)]
    pub ticket_expires_at: u64,
    /// The address a rebind moved the session from, while the move is not
    /// finished: the new address's gate not known open, its metering
    /// baseline not established, the old address's gate not closed. Set by
    /// the move and saved with it, so a process that dies before the end
    /// leaves a record that says so, and the monitor finishes the work:
    /// baseline first, then the new address opened, then the old one closed.
    /// Without it, that crash left a paid session with no gate and nothing
    /// to repair it, since the payment had settled and no journal entry
    /// drove a recovery.
    ///
    /// While it is set the monitor neither meters nor revokes the session:
    /// its counters belong to an attachment that is not delivered yet. It is
    /// cleared only together with an established baseline, so the file never
    /// says "finished" about a move whose baseline was never read.
    ///
    /// What every other path owes a record that carries it: nothing drops it
    /// before the gates at both ends are closed, and the file keeps it past
    /// the end of its session until then; no payment opens the gate of its
    /// address, the move does that after the baseline is on disk; a session
    /// bought at the address takes the note over; and a rebind neither
    /// carries the record nor puts another in its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebind_from: Option<String>,
    /// Which record this is, for as long as the process runs. A reading is
    /// taken, or a gate asked, with the session lock released, and the
    /// result is applied to a record only while this still matches: a rebind
    /// or a purchase can put another session at the address meanwhile, and
    /// what was found out about the one that left must not be done to the
    /// one that came. Memory-only like a ticket handle: nothing that carries
    /// it outlives a restart.
    #[serde(skip, default = "next_instance")]
    pub instance: u64,
    /// A payment has added to this record and is about to ask for its gate,
    /// and will put the record back if it cannot open it. Until then a
    /// rebind moves neither this record nor anything into its address: the
    /// payment's rollback undoes exactly what the payment changed, and no
    /// move may stand in the middle of that. Memory-only: nothing carries it
    /// past a restart, and nothing needs to, since a payment left undecided
    /// is the journal's to reconcile.
    #[serde(skip)]
    pub provisional: bool,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Two sessions paid for at one address, kept as one: what a second payment
/// at an address with a live session does (`add_allotment`), applied to a
/// whole session instead of an amount. Nothing either paid for is dropped.
/// The record keeps the newer session's start, and takes the older's ticket
/// only if it has none: a ticket names one session, and a session carries
/// one handle.
fn topped_up(mut standing: CustomerSession, added: CustomerSession) -> CustomerSession {
    standing.allotment += added.allotment;
    if standing.metric == added.metric && added.metric == "bytes" {
        // A byte meter is what the session consumed before its attachment
        // plus what the attachment has used since its baseline. The other
        // session's consumption is carried.
        standing.carried += added.used;
        standing.used += added.used;
    }
    standing.applied_grants.extend(added.applied_grants);
    if standing.last_grant_id.is_none() {
        standing.last_grant_id = added.last_grant_id;
    }
    standing.expiry = standing.expiry.max(added.expiry);
    if standing.ticket_handle.is_none() {
        standing.ticket_handle = added.ticket_handle;
        standing.ticket_expires_at = added.ticket_expires_at;
    }
    standing
}

/// Session manager with disk persistence to `sessions.json`.
pub struct SessionManager {
    pub sessions: HashMap<String, CustomerSession>,
    /// Grant ids whose SESSION has expired or was removed while the
    /// payment's journal entry may still be undecided (Codex P1 on #68,
    /// round 6): the ids outlive their session so a late reconciliation
    /// pass cannot re-grant a spent token. Persisted in
    /// `grant-tombstones.json` (separate from sessions.json: old
    /// binaries keep loading sessions unchanged and simply ignore the
    /// tombstones). Cleared per-id once the journal terminalizes
    /// (`forget_grants`) — the set is bounded by in-flight failures.
    grant_tombstones: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Last tombstone JSON persisted ("" = file removed for an empty
    /// set, None = never persisted this process). Saves skip the
    /// create/write/fsync/rename cycle when nothing changed — the
    /// monitor's debounced usage saves must not turn one pending
    /// tombstone into a flash rewrite every few seconds (Codex P2 on
    /// #68, round 11).
    tombstones_persisted: std::sync::Mutex<Option<String>>,
    dirty: AtomicBool,
    /// `Mutex<u64>` rather than `AtomicU64`: mips32 has no native 64-bit
    /// atomics, and epoch-millis overflows 32-bit `AtomicUsize`.
    last_save_ms: Mutex<u64>,
    /// MACs whose session was observed to expire (Go #541 parity: the
    /// bounded history that lets `/session-state` keep answering `expired`
    /// after the record is gone). Process-memory like the sessions — a
    /// restart forgets it and answers `none`, same as the session itself.
    expired_history: std::sync::Mutex<HashMap<String, u64>>,
}

/// Go parity (merchant.go): 24h history TTL, 4096-entry cap.
const EXPIRED_HISTORY_TTL_SECS: u64 = 24 * 60 * 60;
const EXPIRED_HISTORY_MAX_ENTRIES: usize = 4096;

/// Machine-readable session tri-state (Go #541, /session-state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    None,
    Active,
    Expired,
}

impl SessionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionState::None => "none",
            SessionState::Active => "active",
            SessionState::Expired => "expired",
        }
    }
}

/// What a rebind did to the record (Go `RebindSession`, the part under the
/// session lock). The gate work around it is the caller's, which is why a
/// move carries what to put back if the new attachment cannot be authorized.
#[derive(Debug, Clone)]
pub enum RebindMove {
    /// The session is already delivered to the address asked for. Nothing
    /// changed.
    AlreadyHere(Box<CustomerSession>),
    /// The record moved to the new address.
    Moved(Box<MovedSession>),
}

/// A record that moved, with what it displaced.
#[derive(Debug, Clone)]
pub struct MovedSession {
    /// The record as it stood, to be put back under its old address.
    pub before: CustomerSession,
    /// The record that stood at the new address, if one did, to be put back
    /// with it.
    pub displaced: Option<CustomerSession>,
    /// The record as it now stands.
    pub moved: CustomerSession,
}

/// Why a rebind moved nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebindRefusal {
    /// Go `ErrTicketUnknown`: no session stands at the address the ticket
    /// names, or the one that does is not the session the ticket was issued
    /// for. A handle names one session: a session retired and bought again
    /// under the same MAC is a different session, and an old ticket must not
    /// move it.
    Unknown,
    /// The session the ticket names has run out since the ticket was
    /// issued. There is nothing left to deliver, and the ticket with it.
    Expired,
    /// Nothing is wrong with the ticket or the session, but the move cannot
    /// be made now: a move that is not finished, or a payment in flight,
    /// stands at one of the two addresses. The ticket stays valid, and the
    /// rebind is to be asked again shortly.
    TryLater,
}

/// Whether the session a rebind moved to an address may still be delivered
/// there. Asked once the move is made and immediately before the new
/// address's gate is opened, with the session lock released in between: a
/// gate opened for a session that has ended would be open with nothing to
/// close it.
#[derive(Debug, PartialEq, Eq)]
pub enum RebindDelivery {
    /// The record stands there under the rebind's ticket, and has not run
    /// out.
    Stands,
    /// Another session has taken the record's place there. It is a purchase
    /// of its own, and its own path opens its gate.
    Replaced,
    /// The session has ended: it ran out, or was revoked, since the move.
    Ended,
}

impl SessionManager {
    /// Create a new empty SessionManager.
    pub fn new() -> Self {
        SessionManager {
            sessions: HashMap::new(),
            dirty: AtomicBool::new(false),
            last_save_ms: Mutex::new(0),
            expired_history: std::sync::Mutex::new(HashMap::new()),
            grant_tombstones: std::sync::Mutex::new(std::collections::HashSet::new()),
            tombstones_persisted: std::sync::Mutex::new(None),
        }
    }

    /// Create and store a new session for the given MAC.
    /// Overwrites any existing session for the same MAC, PRESERVING the
    /// prior session's outstanding grant ids (Codex P2 on #68, round
    /// 11): a direct overwrite caller (e.g. the settled-token replay
    /// path) must not silently discard an undecided payment's durable
    /// idempotency key — without it, a restart re-grants the spent
    /// payment. Preserving is always safe: a preserved id either
    /// terminalizes (forgotten) or answers a pending reconciliation.
    pub fn create_session(
        &mut self,
        mac: &str,
        allotment: u64,
        metric: &str,
        duration_secs: u64,
    ) -> CustomerSession {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let prior_grants = self.grants_a_replacement_inherits(mac);
        // The address may have been left by a move that was not finished,
        // its old gate still open. A session bought here takes that over:
        // the note stays with the address, and the monitor closes the old
        // gate as it would have for the record that left.
        let unfinished_from = self
            .sessions
            .get(mac)
            .and_then(|prior| prior.rebind_from.clone());
        let session = CustomerSession {
            mac: mac.to_string(),
            allotment,
            used: 0,
            metric: metric.to_string(),
            expiry: now + duration_secs,
            granted_at: now,
            applied_grants: prior_grants,
            last_grant_id: None,
            carried: 0,
            attachment_baseline: None,
            ticket_handle: None,
            ticket_expires_at: 0,
            rebind_from: unfinished_from,
            instance: next_instance(),
            provisional: false,
        };
        self.sessions.insert(mac.to_string(), session.clone());
        session
    }

    /// The grant ids a record that replaces the one at `mac` must keep: a
    /// LIVE prior's ids (their value is carried by the live allotment), while
    /// an EXPIRED prior's ids are retired to tombstones instead — their value
    /// is NOT in the replacement, and a hitchhiking id would make a sibling
    /// grant look delivered (Codex P1 on #68, round 16).
    fn grants_a_replacement_inherits(&mut self, mac: &str) -> std::collections::HashSet<String> {
        if let Some(prior) = self.sessions.get(mac) {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            if prior.expiry <= now || prior.used >= prior.allotment {
                self.retire_grants(prior);
            }
        }
        self.sessions
            .get(mac)
            .filter(|s| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                s.expiry > now && s.used < s.allotment
            })
            .map(|s| s.applied_grants.clone())
            .unwrap_or_default()
    }

    /// Add allotment to an existing session, or create a new one if none
    /// exists. Returns `true` if an existing session was extended, `false`
    /// Add allotment to an existing session, or create a new one if none
    /// exists. Returns `true` if an existing session was extended, `false`
    /// if a new session was created. Go parity (`AddAllotment`): the
    /// existing `used` counter is preserved — only the allotment grows and
    /// `granted_at`/`expiry` refresh (the monitor re-syncs `used` from the
    /// gate's own counters). `grant_id`, when set, is the durable
    /// idempotency key checked by `has_grant`.
    pub fn add_allotment(
        &mut self,
        mac: &str,
        metric: &str,
        amount: u64,
        duration_secs: u64,
        grant_id: Option<&str>,
    ) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        match self.sessions.get_mut(mac) {
            Some(session) => {
                session.allotment += amount;
                session.granted_at = now;
                session.expiry = now + duration_secs;
                if let Some(id) = grant_id {
                    session.applied_grants.insert(id.to_string());
                    session.last_grant_id = Some(id.to_string());
                }
                true
            }
            None => {
                self.create_session(mac, amount, metric, duration_secs);
                if let Some(id) = grant_id {
                    if let Some(session) = self.sessions.get_mut(mac) {
                        session.applied_grants.insert(id.to_string());
                        session.last_grant_id = Some(id.to_string());
                    }
                }
                false
            }
        }
    }

    /// Whether the session for `mac` already carries this exact grant —
    /// i.e. the allotment is durable in `sessions.json` and must not be
    /// applied a second time.
    pub fn has_grant(&self, mac: &str, grant_id: &str) -> bool {
        if self
            .grant_tombstones
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(grant_id)
        {
            return true;
        }
        self.grant_address(mac, grant_id).is_some()
    }

    /// Where the access bought by `grant_id` is, if anywhere: the record at
    /// `mac` if it carries the id, otherwise the record a rebind carried it
    /// to. A payment remembers the address it was made from, and nothing
    /// rewrites that when the session moves, so a lookup by that address
    /// alone stops finding the grant the moment the session does move. A
    /// settlement retried after that then delivered the same payment a
    /// second time, at the old address.
    ///
    /// The id is matched exactly: an active session bought by ANOTHER
    /// payment, at this address or any other, does not make this one look
    /// delivered.
    pub fn grant_address(&self, mac: &str, grant_id: &str) -> Option<String> {
        let carries = |session: &CustomerSession| {
            session.applied_grants.contains(grant_id)
                || session.last_grant_id.as_deref() == Some(grant_id)
        };
        if self.sessions.get(mac).is_some_and(carries) {
            return Some(mac.to_string());
        }
        self.sessions
            .iter()
            .find(|(_, session)| carries(session))
            .map(|(address, _)| address.clone())
    }

    /// Whether a LIVE session carries this exact grant id: the one at `mac`,
    /// or the one a rebind carried it to. Grant-level, not MAC-level
    /// (Codex P1 on #68, round 14): an active session bought by ANOTHER
    /// payment must not make this grant look delivered — a recreated
    /// sibling made the MAC active and settlement terminalized the second
    /// undelivered quote without its allotment — and an EXPIRED record
    /// carrying the id is not a live grant either (round 13: it must be
    /// replaced, not trusted).
    pub fn has_live_grant(&self, mac: &str, grant_id: &str) -> bool {
        // The record `grant_address` found carries the id: that is how it
        // was found.
        self.grant_address(mac, grant_id)
            .and_then(|address| self.sessions.get(&address))
            .is_some_and(|session| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                session.expiry > now && session.used < session.allotment
            })
    }

    /// Retire a session's grant ids into the tombstone set — called when
    /// the session is removed or dropped by the save filter so the ids
    /// survive their session (see the field doc).
    fn retire_grants(&self, session: &CustomerSession) {
        let mut tombs = self
            .grant_tombstones
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // Invalidate the persisted cache only when the set actually
        // changed — no-op retirements (ids already tombstoned, or none
        // outstanding) must not trigger flash rewrites (Codex P2 on
        // #68, round 12).
        let mut changed = false;
        for id in &session.applied_grants {
            changed |= tombs.insert(id.clone());
        }
        if let Some(id) = &session.last_grant_id {
            changed |= tombs.insert(id.clone());
        }
        if changed {
            *self
                .tombstones_persisted
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
        }
    }

    /// Test seam for `retire_grants` (private because production callers
    /// only retire through removal paths).
    #[cfg(test)]
    pub fn retire_grants_for_test(&mut self, mac: &str, ids: &[&str]) {
        let session = CustomerSession {
            mac: mac.to_string(),
            allotment: 1,
            used: 0,
            metric: "bytes".to_string(),
            expiry: 1,
            granted_at: 1,
            applied_grants: ids.iter().map(|s| s.to_string()).collect(),
            last_grant_id: None,
            carried: 0,
            attachment_baseline: None,
            ticket_handle: None,
            ticket_expires_at: 0,
            rebind_from: None,
            instance: next_instance(),
            provisional: false,
        };
        self.retire_grants(&session);
    }

    /// Drop every trace of ids whose journal entries have terminalized —
    /// tombstones AND the live sessions' `applied_grants` (Codex P2 on
    /// #68, round 7: a lingering id would resurrect as a permanent
    /// tombstone when its session later expires, growing the rewritten
    /// file with payment history on flash-constrained routers).
    /// Returns whether ANY durable state changed (a tombstone or a live
    /// session's id set) — callers save only then, so a sweep over an
    /// already-clean journal must not rewrite sessions.json every pass
    /// (Codex P2 on #68, round 13).
    pub fn forget_grants(&mut self, ids: impl IntoIterator<Item = impl Into<String>>) -> bool {
        let mut tombs = self
            .grant_tombstones
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut changed = false;
        for id in ids {
            let id: String = id.into();
            changed |= tombs.remove(&id);
            for session in self.sessions.values_mut() {
                changed |= session.applied_grants.remove(&id);
                if session.last_grant_id.as_deref() == Some(id.as_str()) {
                    session.last_grant_id = None;
                    changed = true;
                }
            }
        }
        if changed {
            *self
                .tombstones_persisted
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
        }
        changed
    }

    /// Grant a session unless this exact grant id is already applied and
    /// durable — the single-slot form of grant idempotency (Codex P1 on
    /// #58, round 2): after a crash between the reconciled grant and its
    /// terminal journal append, a restart recognizes the applied grant
    /// from `sessions.json` instead of re-creating the session (which
    /// would reset `used` and replenish expiry for one token, once per
    /// restart). Sufficient for one undecided payment per MAC; the
    /// multi-payment durable grant ledger is #63.
    pub fn apply_grant_once(
        &mut self,
        mac: &str,
        allotment: u64,
        metric: &str,
        duration_secs: u64,
        grant_id: &str,
    ) -> bool {
        if self.has_grant(mac, grant_id) {
            return false;
        }
        // create_session preserves the prior session's outstanding ids
        // (round 11); this method only adds its own.
        self.create_session(mac, allotment, metric, duration_secs);
        if let Some(session) = self.sessions.get_mut(mac) {
            session.applied_grants.insert(grant_id.to_string());
            session.last_grant_id = Some(grant_id.to_string());
        }
        true
    }
    /// Put back what stood at `mac` before a payment changed the record
    /// there, for when the payment's gate could not be opened: `snapshot`
    /// as [`Self::snapshot_session`] took it. Done only while the record
    /// the payment changed, [`CustomerSession::instance`] `instance`, still
    /// stands at the address. Says whether anything was put back.
    ///
    /// The gate is asked with the session lock released, and meanwhile a
    /// rebind may have carried the record away, or put another session
    /// there in its place. Undoing by address alone then removed a record
    /// the payment had never touched, or put a copy of the moved one back
    /// where the customer no longer was.
    pub fn rollback_session(
        &mut self,
        mac: &str,
        instance: Option<u64>,
        snapshot: Option<CustomerSession>,
    ) -> bool {
        if self.instance_of(mac) != instance {
            return false;
        }
        match snapshot {
            Some(prev) => {
                self.sessions.insert(mac.to_string(), prev);
            }
            None => {
                self.sessions.remove(mac);
            }
        }
        true
    }

    /// A payment has changed the record at `mac`, saved it, and is about
    /// to ask for its gate: until [`Self::payment_settled`], a rebind moves
    /// neither that record nor anything into its address. Says which record
    /// it is, for [`Self::rollback_session`] should the gate not open.
    pub fn mark_provisional(&mut self, mac: &str) -> Option<u64> {
        let record = self.sessions.get_mut(mac)?;
        record.provisional = true;
        Some(record.instance)
    }

    /// The payment that asked for the record's gate has its answer, and a
    /// rebind may move to or from the address again.
    pub fn payment_settled(&mut self, mac: &str) {
        if let Some(record) = self.sessions.get_mut(mac) {
            record.provisional = false;
        }
    }

    /// Whether the session at `mac` is an attachment whose move is not
    /// finished. Its gate is the move's to open, once its metering baseline
    /// is on disk: a payment made for it adds its allotment and opens
    /// nothing. Opened here instead, the attachment would be delivered
    /// before its baseline was taken, and the traffic of that while would
    /// be nobody's.
    pub fn gate_is_pending(&self, mac: &str) -> bool {
        self.sessions
            .get(mac)
            .is_some_and(|session| session.rebind_from.is_some())
    }

    /// Snapshot a session for a later [`rollback_session`].
    pub fn snapshot_session(&self, mac: &str) -> Option<CustomerSession> {
        self.sessions.get(mac).cloned()
    }

    /// Look up a session by MAC address.
    pub fn get_session(&self, mac: &str) -> Option<&CustomerSession> {
        self.sessions.get(mac)
    }

    /// Check whether the session for `mac` is active (not expired, usage
    /// under allotment). Returns false if no session exists.
    pub fn is_active(&self, mac: &str) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        match self.sessions.get(mac) {
            Some(s) => s.expiry > now && s.used < s.allotment,
            None => false,
        }
    }

    /// Record an observed expiry (Go rememberExpiredSessionLocked parity):
    /// TTL-sweeps old entries, caps the map, then records `mac` at `now`.
    fn remember_expired(&self, mac: &str) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut hist = self
            .expired_history
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let cutoff = now.saturating_sub(EXPIRED_HISTORY_TTL_SECS);
        hist.retain(|_, when| *when >= cutoff);
        while hist.len() >= EXPIRED_HISTORY_MAX_ENTRIES {
            // Evict the oldest entry (bounded map, Go parity).
            if let Some(oldest) = hist
                .iter()
                .min_by_key(|(_, when)| **when)
                .map(|(k, _)| k.clone())
            {
                hist.remove(&oldest);
            } else {
                break;
            }
        }
        hist.insert(mac.to_string(), now);
    }

    /// The machine-readable tri-state (Go #541): `none` (never had a
    /// session), `active` (session with allotment left), `expired` (had a
    /// session that is used up — remembered past the record's removal).
    pub fn session_state(&self, mac: &str) -> SessionState {
        if self.is_active(mac) {
            return SessionState::Active;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let cutoff = now.saturating_sub(EXPIRED_HISTORY_TTL_SECS);
        let hist = self
            .expired_history
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // Codex P2 on #54: the TTL sweep in remember_expired only runs when
        // another session expires — check the stored timestamp here too, or
        // a quiet router answers `expired` for a MAC that expired days ago.
        match hist.get(mac) {
            Some(when) if *when >= cutoff => SessionState::Expired,
            _ => SessionState::None,
        }
    }

    /// Remove a session by MAC (usage exhaustion / operator removal).
    /// No-op if the MAC has no session, and for a record that carries the
    /// note of an unfinished move: two addresses may still be open behind
    /// it, and it is the monitor's to retire once it has closed them. A
    /// record that is over is replaced without losing the note by
    /// [`Self::replace_spent`]. Otherwise the session's grant ids are
    /// retired first — the payment may still be undecided and its id must
    /// outlive the session (same contract as expiry cleanup; Codex P1
    /// on #68, r8: the monitor's usage-revocation path bypassed it).
    /// Says whether there was a record to revoke.
    pub fn revoke_session(&mut self, mac: &str) -> bool {
        if self.gate_is_pending(mac) {
            return false;
        }
        match self.sessions.remove(mac) {
            Some(session) => {
                self.retire_grants(&session);
                self.remember_expired(mac);
                true
            }
            None => false,
        }
    }

    /// Replace the record at `mac` when it is over, expired or used up, by
    /// the one an undelivered payment makes again there: fresh, and carrying
    /// `grant_id`. What [`Self::revoke_session`] retires is retired here,
    /// and what must outlive the record does: the note of an unfinished move
    /// at the address passes to the record made in its place, so the address
    /// the move came from is still closed. Says whether there was a record
    /// to replace; without one nothing is made.
    pub fn replace_spent(
        &mut self,
        mac: &str,
        allotment: u64,
        metric: &str,
        grant_id: &str,
    ) -> bool {
        let over = self.sessions.get(mac).is_some_and(|session| {
            session.expiry <= now_secs() || session.used >= session.allotment
        });
        if !over {
            return false;
        }
        self.remember_expired(mac);
        self.create_session(mac, allotment, metric, 3600);
        let record = self
            .sessions
            .get_mut(mac)
            .expect("the record was just made");
        record.applied_grants.insert(grant_id.to_string());
        record.last_grant_id = Some(grant_id.to_string());
        true
    }

    /// [`Self::revoke_session`] for the record whose
    /// [`CustomerSession::instance`] is `instance`, and for no other. A
    /// reading that used up the allotment of a session a rebind has since
    /// moved away must not revoke the session moved there in its place.
    /// Says whether there was a record to revoke.
    pub fn revoke_session_if(&mut self, mac: &str, instance: u64) -> bool {
        if self.instance_of(mac) != Some(instance) {
            return false;
        }
        self.revoke_session(mac)
    }

    /// Remove all expired sessions. Returns the number removed.
    ///
    /// A session whose move is not finished is left: its record carries the
    /// address the move came from, and the monitor closes a gate at each end
    /// before it drops the record ([`Self::retire_ended_move`]).
    pub fn cleanup_expired(&mut self) -> usize {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let expired_macs: Vec<String> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.expiry <= now && s.rebind_from.is_none())
            .map(|(mac, _)| mac.clone())
            .collect();
        let count = expired_macs.len();
        for mac in &expired_macs {
            if let Some(session) = self.sessions.get(mac) {
                self.retire_grants(session);
            }
            self.remember_expired(mac);
            self.sessions.remove(mac);
        }
        count
    }

    /// Record the gate's latest reading for a session. `reading` is the
    /// current attachment's own counter (bytes) or the time since the
    /// session began (time); the session's `used` is what was carried into
    /// this attachment plus this attachment's usage since its baseline. No-op
    /// if the session doesn't exist.
    pub fn update_usage(&mut self, mac: &str, reading: u64) {
        if let Some(s) = self.sessions.get_mut(mac) {
            s.used = s.carried + reading.saturating_sub(s.attachment_baseline.unwrap_or(0));
        }
    }

    /// Which record stands at `mac`: [`CustomerSession::instance`], so that
    /// a reading or a removal is applied to that record and to no other.
    pub fn instance_of(&self, mac: &str) -> Option<u64> {
        self.sessions.get(mac).map(|session| session.instance)
    }

    /// Whether a session that has not run out stands at `mac`. The address
    /// is somebody's then, and its gate is that session's: a gate is not
    /// closed on an address that a purchase has taken.
    pub fn occupied(&self, mac: &str) -> bool {
        self.sessions
            .get(mac)
            .is_some_and(|session| session.expiry > now_secs())
    }

    /// [`Self::update_usage`] for the record whose
    /// [`CustomerSession::instance`] is `instance`, and for no other: the
    /// reading was taken while the lock was released, and another session
    /// may stand at `mac` by now. Says whether there was a record to update.
    pub fn update_usage_if(&mut self, mac: &str, instance: u64, reading: u64) -> bool {
        if self.instance_of(mac) != Some(instance) {
            return false;
        }
        self.update_usage(mac, reading);
        true
    }

    /// Move the session a ticket names to `new_mac` (Go `RebindSession`, the
    /// part under the session lock). `live_reading` is the gate's latest
    /// reading for the attachment being left, when it gave one.
    ///
    /// Three things hold, as in Go. The meter is carried: the new record
    /// starts from what the session had consumed, or from the live reading
    /// if that is higher, so a rotation can never walk the meter backwards.
    /// The start time and expiry are copied, never recomputed. And nothing
    /// moves unless the record at `previous` is the one the ticket was issued
    /// for.
    pub fn rebind_move(
        &mut self,
        previous: &str,
        new_mac: &str,
        handle: &str,
        live_reading: Option<u64>,
    ) -> Result<RebindMove, RebindRefusal> {
        let session = self
            .sessions
            .get(previous)
            .cloned()
            .ok_or(RebindRefusal::Unknown)?;
        if session.ticket_handle.as_deref() != Some(handle) {
            return Err(RebindRefusal::Unknown);
        }
        // A ticket is issued for a session that is live, and says nothing
        // about the moment it is used. A session that has run out since has
        // nothing left to deliver, and a gate opened for it would be open
        // with no session behind it: the monitor drops the record without a
        // gate to close.
        if session.expiry <= now_secs() {
            return Err(RebindRefusal::Expired);
        }
        // Nothing moves while a move that is not finished, or a payment in
        // flight, stands at either address. Both settle within a moment,
        // and the ticket is as good then. Carrying an unfinished move would
        // overwrite the one address its record still has to close; putting
        // another record in its place would drop that address from the
        // file; and a payment's rollback must find exactly the record the
        // payment changed.
        if session.rebind_from.is_some() || session.provisional {
            return Err(RebindRefusal::TryLater);
        }
        if previous == new_mac {
            return Ok(RebindMove::AlreadyHere(Box::new(session)));
        }
        if self
            .sessions
            .get(new_mac)
            .is_some_and(|there| there.rebind_from.is_some() || there.provisional)
        {
            return Err(RebindRefusal::TryLater);
        }

        let mut moved = session.clone();
        moved.mac = new_mac.to_string();
        moved.rebind_from = Some(previous.to_string());
        if moved.metric == "bytes" {
            let recorded = session.used.saturating_sub(session.carried);
            let live = live_reading
                .map(|reading| reading.saturating_sub(session.attachment_baseline.unwrap_or(0)))
                .unwrap_or(0);
            moved.carried = session.carried + recorded.max(live);
            moved.attachment_baseline = None;
            moved.used = moved.carried;
        }

        // A record standing at the new address gives way exactly as it would
        // to a purchase there: its outstanding grant ids are not discarded.
        let inherited = self.grants_a_replacement_inherits(new_mac);
        let displaced = self.sessions.insert(new_mac.to_string(), moved);
        self.sessions.remove(previous);
        let moved = self
            .sessions
            .get_mut(new_mac)
            .expect("the record was just inserted");
        moved.applied_grants.extend(inherited);
        Ok(RebindMove::Moved(Box::new(MovedSession {
            before: session,
            displaced,
            moved: moved.clone(),
        })))
    }

    /// Put the session back for when the new attachment could not be
    /// authorized. The customer keeps the access they already had, the
    /// ticket stays valid, and the rebind can simply be retried.
    ///
    /// The gate is opened with the session lock released, so payments can
    /// land while it is being opened, and none of them may be undone here:
    ///
    /// - A top-up at the new address extended the moved record: same record,
    ///   more allotment. What it added goes back with the session.
    /// - A session of its own replaced the moved record there. It is left
    ///   alone, and the record the move displaced is not put back over it.
    /// - A session was bought at the old address meanwhile. Both are paid
    ///   for, so the old one returns as a top-up of the new one, which is
    ///   what a second payment at an address with a live session does.
    pub fn rebind_roll_back(&mut self, moved: Box<MovedSession>) {
        let MovedSession {
            before,
            displaced,
            moved,
        } = *moved;
        let new_mac = moved.mac.clone();
        let mut back = before;

        if let Some(standing) = self.sessions.get(&new_mac) {
            if standing.instance == moved.instance {
                back.allotment += standing.allotment.saturating_sub(moved.allotment);
                for id in standing.applied_grants.difference(&moved.applied_grants) {
                    back.applied_grants.insert(id.clone());
                }
                if standing.last_grant_id != moved.last_grant_id {
                    back.last_grant_id = standing.last_grant_id.clone();
                }
                back.expiry = back.expiry.max(standing.expiry);
                self.sessions.remove(&new_mac);
                if let Some(displaced) = displaced {
                    self.sessions.insert(new_mac, displaced);
                }
            }
        }

        match self.sessions.remove(&back.mac) {
            None => {
                self.sessions.insert(back.mac.clone(), back);
            }
            Some(bought) => {
                let merged = topped_up(bought, back);
                self.sessions.insert(merged.mac.clone(), merged);
            }
        }
    }

    /// The move that brought the session to `mac` is finished: its baseline
    /// stands and its gate work has been attempted to the end. Until then
    /// the record says otherwise, and the monitor finishes the work.
    pub fn rebind_gates_attempted(&mut self, mac: &str) {
        if let Some(session) = self.sessions.get_mut(mac) {
            session.rebind_from = None;
        }
    }

    /// Start metering the attachment at `mac` from a gate reading (Go
    /// `SetDataBaseline`): its usage is a later reading minus this one, so the
    /// session's total stands at exactly what it carried. No-op if the session
    /// doesn't exist.
    pub fn set_attachment_baseline(&mut self, mac: &str, reading: u64) {
        if let Some(s) = self.sessions.get_mut(mac) {
            s.attachment_baseline = Some(reading);
            s.used = s.carried;
        }
    }

    /// Establish the baseline of the record whose [`CustomerSession::instance`]
    /// is `instance` and save it, before anything is opened for the
    /// attachment. Nothing is done, and nothing saved, if another record
    /// stands at `mac` by then: the gate was asked with the session lock
    /// released, and another session's metering is not touched. Nothing is
    /// opened until the baseline is on disk, so that a recovery can tell a
    /// baseline it established from one it has yet to read. When the record
    /// cannot be saved the baseline is
    /// not established: the record is left exactly as it was, so that the
    /// next attempt does not take a baseline in memory for one on disk.
    pub fn establish_attachment_baseline(
        &mut self,
        mac: &str,
        instance: u64,
        reading: u64,
        dir: &Path,
    ) -> io::Result<()> {
        if self.instance_of(mac) != Some(instance) {
            return Ok(());
        }
        let before = self
            .sessions
            .get(mac)
            .map(|session| (session.attachment_baseline, session.used));
        self.set_attachment_baseline(mac, reading);
        let saved = self.save_now(dir);
        if saved.is_err() {
            if let Some((baseline, used)) = before {
                if let Some(session) = self.sessions.get_mut(mac) {
                    session.attachment_baseline = baseline;
                    session.used = used;
                }
            }
        }
        saved
    }

    /// Whether the session a rebind moved to `mac` may still be delivered
    /// there under the ticket `handle` ([`RebindDelivery`]).
    pub fn rebind_deliverable(&self, mac: &str, handle: &str) -> RebindDelivery {
        match self.sessions.get(mac) {
            Some(session) if session.ticket_handle.as_deref() == Some(handle) => {
                if session.expiry > now_secs() {
                    RebindDelivery::Stands
                } else {
                    RebindDelivery::Ended
                }
            }
            Some(_) => RebindDelivery::Replaced,
            None => RebindDelivery::Ended,
        }
    }

    /// Drop the record of a move that ended before it was finished: its
    /// session ran out. The monitor does this, and only once it has closed
    /// the move's gates at both ends. An expired record whose move is
    /// unfinished is not dropped by [`Self::cleanup_expired`], so it is never
    /// dropped ahead of that.
    pub fn retire_ended_move(&mut self, mac: &str) {
        let ended = self
            .sessions
            .get(mac)
            .is_some_and(|s| s.rebind_from.is_some() && s.expiry <= now_secs());
        if ended {
            // Retired as any other removal retires it. An undecided payment's
            // grant id must outlive the record: dropped here, a retry of the
            // payment would find no trace of it and grant it a second time.
            if let Some(session) = self.sessions.remove(mac) {
                self.retire_grants(&session);
                self.remember_expired(mac);
            }
        }
    }

    /// Save all active sessions to disk as JSON (`sessions.json`).
    ///
    /// Debounced: if called again within `SAVE_DEBOUNCE_MS` of the last
    /// successful write, marks dirty and returns `Ok(())` without writing.
    /// The monitor's periodic `flush_if_dirty` call ensures the final state
    /// is eventually persisted. This reduces flash write amplification on
    /// OpenWrt routers.
    ///
    /// Expired sessions are filtered out before writing. The write is atomic:
    /// data goes to a `.tmp` file first, then is renamed into place.
    pub fn save_to_disk(&self, dir: &Path) -> io::Result<()> {
        self.dirty.store(true, Ordering::Release);
        let now = epoch_ms();
        let last = self.last_save_epoch_ms();
        if now.saturating_sub(last) < SAVE_DEBOUNCE_MS {
            return Ok(());
        }
        self.do_save(dir)
    }

    /// Force an immediate durable write, bypassing the debounce. Used by
    /// payment-grant paths where the caller must not advance any marker
    /// before the session is durably recoverable (a debounced
    /// `save_to_disk` returns `Ok(())` without writing).
    pub fn save_now(&self, dir: &Path) -> io::Result<()> {
        self.do_save(dir)
    }

    /// Force a disk write if there are unsaved changes. Called by the
    /// monitor on each tick to ensure throttled saves eventually persist.
    pub fn flush_if_dirty(&self, dir: &Path) -> io::Result<()> {
        if self.dirty.load(Ordering::Acquire) {
            self.do_save(dir)
        } else {
            Ok(())
        }
    }

    fn last_save_epoch_ms(&self) -> u64 {
        // Poison can only mean a panic mid-save; the stale value is still
        // safe for debouncing.
        *self
            .last_save_ms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A FAILED durable write must leave `dirty` set so the monitor's
    /// `flush_if_dirty` retries it (Codex P2 on #68, round 9: a cleanup
    /// save failing after a previous success left dirty clear — nothing
    /// retried, and a restart reloaded the stale file).
    fn do_save(&self, dir: &Path) -> io::Result<()> {
        match self.do_save_inner(dir) {
            Ok(()) => Ok(()),
            Err(e) => {
                self.dirty.store(true, Ordering::Release);
                Err(e)
            }
        }
    }

    fn do_save_inner(&self, dir: &Path) -> io::Result<()> {
        use std::io::Write;

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let path = dir.join("sessions.json");
        // Sessions dropped by the expiry filter must retire their grant
        // ids first — the save would otherwise silently discard them.
        for s in self.sessions.values().filter(|s| s.expiry <= now) {
            self.retire_grants(s);
        }
        // Tombstones durable BEFORE the sessions rename publishes the
        // removal (Codex P1 on #68, round 7): a power loss between the
        // two renames would otherwise leave the id in NEITHER file while
        // the journal still requests reconciliation — the spent token
        // would be re-granted. A tombstone without the removal is
        // harmless (the id IS applied); the reverse is fund loss.
        self.save_tombstones(dir)?;
        // An unfinished move is written past the end of its session, until
        // its gates are retired. It is the only record of two addresses
        // that may still be open, and a restart without it would leave them
        // so for good.
        let data: Vec<&CustomerSession> = self
            .sessions
            .values()
            .filter(|s| s.expiry > now || s.rebind_from.is_some())
            .collect();
        let json = serde_json::to_string_pretty(&data)?;
        let tmp = dir.join("sessions.json.tmp");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        if let Some(parent) = path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        *self.last_save_ms.lock().unwrap_or_else(|p| p.into_inner()) = epoch_ms();
        self.dirty.store(false, Ordering::Release);
        Ok(())
    }

    /// Load sessions from disk. Returns an empty manager if the file does not
    /// exist or cannot be parsed (a warning is logged in the latter case).
    fn save_tombstones(&self, dir: &Path) -> io::Result<()> {
        use std::io::Write;
        let tombs = self
            .grant_tombstones
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let path = dir.join("grant-tombstones.json");
        let mut persisted = self
            .tombstones_persisted
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if tombs.is_empty() {
            // An empty set needs no file; remove a stale one — ONCE and
            // durably (Codex P2 on #68, round 15): a failed unlink must
            // NOT mark the cache empty (this process would never retry,
            // and the stale file accumulates settled ids), and a
            // successful unlink must be dir-fsynced before the cache
            // updates so power loss cannot resurrect it.
            if persisted.as_deref() != Some("") {
                match std::fs::remove_file(&path) {
                    Ok(()) => {
                        if let Some(parent) = path.parent() {
                            std::fs::File::open(parent)?.sync_all()?;
                        }
                        *persisted = Some(String::new());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        *persisted = Some(String::new());
                    }
                    Err(e) => return Err(e),
                }
            }
            return Ok(());
        }
        let json = serde_json::to_string_pretty(&*tombs)?;
        if persisted.as_deref() == Some(json.as_str()) {
            return Ok(()); // unchanged — no flash rewrite
        }
        let tmp = dir.join("grant-tombstones.json.tmp");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        // The rename itself must be durable BEFORE the sessions rename
        // publishes the removal (Codex P1 on #68, round 10): a power
        // loss could otherwise recover the new sessions.json without
        // the tombstone's directory entry — the id in neither file.
        if let Some(parent) = path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        *persisted = Some(json);
        Ok(())
    }

    pub fn load_from_disk(dir: &Path) -> Self {
        let path = dir.join("sessions.json");
        match std::fs::read_to_string(&path) {
            Ok(json) => match serde_json::from_str::<Vec<CustomerSession>>(&json) {
                Ok(sessions) => {
                    let mut mgr = SessionManager::new();
                    for mut s in sessions {
                        // Legacy files (pre applied_grants) carry only the
                        // single slot: seed the set so the first load keeps
                        // the slot id recognizable as an applied grant.
                        if let Some(id) = s.last_grant_id.clone() {
                            s.applied_grants.insert(id);
                        }
                        mgr.sessions.insert(s.mac.clone(), s);
                    }
                    mgr
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to parse sessions.json, starting fresh");
                    SessionManager::new()
                }
            },
            Err(_) => SessionManager::new(),
        }
        .load_tombstones(dir)
    }

    fn load_tombstones(self, dir: &Path) -> Self {
        let path = dir.join("grant-tombstones.json");
        if let Ok(json) = std::fs::read_to_string(&path) {
            match serde_json::from_str::<std::collections::HashSet<String>>(&json) {
                Ok(set) => {
                    *self
                        .grant_tombstones
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = set;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to parse grant-tombstones.json — assuming empty (re-grants of terminalized-but-undecided payments become possible once)");
                }
            }
        }
        self
    }
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}
