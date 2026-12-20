//! POST /session/ticket and POST /session/rebind — the session-ticket surface.
//!
//! Port of Go `src/main.go` at `0ebff6ff`: `HandleSessionTicket` (:1555) and
//! `HandleSessionRebind` (:1606), registered unconditionally by
//! `registerIdentityRoutes` (:2058, :2063), over the port of Go
//! `src/merchant/session_ticket.go`: [`TicketState`] and
//! [`SessionManager::rebind_move`].
//!
//! Both routes resolve the client from the socket — never from a `mac`
//! parameter or a body field — because a ticket can only ever name the
//! session of the device asking, and the address a session moves to is never
//! a client's claim.
//!
//! A ticket is a signed, memory-only handle onto a session. `/session/ticket`
//! issues one for the asking device's session. `/session/rebind` presents it
//! from the device's new address and moves that session there: its meter, its
//! start time and its handle, nothing else. A restart invalidates every
//! ticket, so this surface can never carry access across one.

use crate::http::AppState;
use crate::monitor::close_vacated_gate;
use crate::portal::CaptivePortal;
use crate::session::ticket::{new_handle, Attachment, TicketState};
use crate::session::{
    CustomerSession, MovedSession, RebindDelivery, RebindMove, RebindRefusal, SessionManager,
};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;
use std::path::Path;
use tokio::sync::Mutex;

/// Go `errDeviceUnresolvedCode` (main.go:957).
const DEVICE_UNRESOLVED_CODE: &str = "device-unresolved";

/// Go `deviceUnresolvedMessage` (main.go:962): the one sentence a customer
/// who cannot be identified is told, actionable on the device they hold.
const DEVICE_UNRESOLVED_MESSAGE: &str =
    "We could not identify your device on the network. Reconnect to the TollGate Wi-Fi and try again.";

/// Go `sentinelMACAddress` (main.go:950): the all-zero address means "no
/// address at all" and is never an identity.
const ZERO_MAC: &str = "00:00:00:00:00:00";

/// Go reads at most 8 KiB of the rebind body (main.go:1624).
const REBIND_BODY_LIMIT: usize = 8 << 10;

pub async fn handle_session_ticket(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(remote_addr): ConnectInfo<SocketAddr>,
) -> Response {
    let mac = client_mac_from_socket(&headers, remote_addr);
    issue_ticket(&state.tickets, &state.sessions, mac.as_deref()).await
}

/// Go `IssueSessionTicket` under `HandleSessionTicket`. `mac` is the client
/// resolved from the socket, or `None` when it could not be identified.
async fn issue_ticket(
    tickets: &Mutex<TicketState>,
    sessions: &Mutex<SessionManager>,
    mac: Option<&str>,
) -> Response {
    let Some(mac) = mac else {
        tracing::warn!("Session ticket refused: the client has no resolvable identity");
        return refuse(
            StatusCode::BAD_REQUEST,
            DEVICE_UNRESOLVED_CODE,
            DEVICE_UNRESOLVED_MESSAGE,
        );
    };

    // Go's lock order: the ticket state, then the sessions. The rebind takes
    // them the same way round.
    let mut tickets = tickets.lock().await;
    let mut sessions = sessions.lock().await;

    let now = unix_secs();
    let Some(session) = sessions
        .sessions
        .get_mut(mac)
        .filter(|session| names_a_session(session, now))
    else {
        tracing::info!(
            mac,
            "Session ticket refused: the client has no session to bind a ticket to"
        );
        return refuse(
            StatusCode::NOT_FOUND,
            "no-session",
            "no session to issue a ticket for",
        );
    };

    // The handle lives on the session, so every ticket issued for it — one
    // per browser tab — names the same handle, and a later one never
    // invalidates an earlier one.
    let handle = session.ticket_handle.clone().unwrap_or_else(new_handle);
    let (ticket, expires_at) = tickets.issue(&handle, mac);
    session.ticket_handle = Some(handle);
    session.ticket_expires_at = expires_at;

    let body = serde_json::to_string(&TicketIssued {
        status: 1,
        ticket: &ticket,
        expires_at,
    })
    .unwrap_or_default();
    answer(StatusCode::OK, body)
}

/// Whether a record still names a session a ticket can be issued for (Go
/// `sessionHasExpired`, read the other way round). Only a TIME session ends
/// by being used up. A byte session that has just reached its cap still names
/// its session until the monitor retires the record: Go answers the same,
/// and the ticket then names nothing, since the handle lives on the record.
fn names_a_session(session: &CustomerSession, now: u64) -> bool {
    session.expiry > now && (!is_time_metric(&session.metric) || session.used < session.allotment)
}

fn is_time_metric(metric: &str) -> bool {
    metric == "milliseconds" || metric == "time"
}

pub async fn handle_session_rebind(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(remote_addr): ConnectInfo<SocketAddr>,
    body: axum::body::Bytes,
) -> Response {
    let mac = client_mac_from_socket(&headers, remote_addr);
    rebind_session(
        &state.tickets,
        &state.sessions,
        state.portal.as_ref(),
        mac.as_deref(),
        &body,
        &crate::config::config_dir(),
    )
    .await
}

/// Go `RebindSession` under `HandleSessionRebind`. `config_dir` is where the
/// session records live: the move is saved there before any gate is touched.
async fn rebind_session(
    tickets: &Mutex<TicketState>,
    sessions: &Mutex<SessionManager>,
    portal: &dyn CaptivePortal,
    mac: Option<&str>,
    body: &[u8],
    config_dir: &Path,
) -> Response {
    let Some(mac) = mac else {
        tracing::warn!("Session rebind refused: the client has no resolvable identity");
        return refuse(
            StatusCode::BAD_REQUEST,
            DEVICE_UNRESOLVED_CODE,
            DEVICE_UNRESOLVED_MESSAGE,
        );
    };
    let Some(ticket) = ticket_of(body) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "invalid-request",
            "a session ticket is required",
        );
    };

    // Held from verification until the move is finished, as Go holds its
    // own: two rebinds presenting one ticket cannot interleave. The monitor,
    // which finishes moves no process got to the end of, takes the same
    // lock. So a move that says it is unfinished is, under that lock, one no
    // rebind is making.
    let mut tickets = tickets.lock().await;

    let verified = match tickets.verify(&ticket) {
        Ok(verified) => verified,
        Err(error) => {
            tracing::warn!(
                mac,
                error = ?error,
                "Session rebind refused: the ticket is not usable"
            );
            return refuse(
                StatusCode::FORBIDDEN,
                "ticket-invalid",
                "this session ticket is not valid; request a new one",
            );
        }
    };
    let previous = verified.mac.as_str();

    if previous != mac {
        // A session may be delivered to exactly one live address at a time,
        // and that is asked before any state moves. The probe is read-only.
        // When the gate cannot answer at all the rebind proceeds: failing
        // closed would strand a legitimate rotation on a flaky daemon. That
        // gap is Go's, and is stated in its decision record rather than
        // hidden.
        match portal.client_state(previous).await {
            Ok(client) if client.authenticated => {
                tracing::info!(
                    mac,
                    previous,
                    "Session rebind refused: the previous attachment is still authenticated"
                );
                return refuse(
                    StatusCode::CONFLICT,
                    "attachment-active",
                    "this session is still in use at its previous address; reconnect and try again once that device has left the network",
                );
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(
                mac,
                previous,
                error = %error,
                "session rebind: could not confirm that the previous attachment is gone; proceeding on an unanswerable gate"
            ),
        }
    }

    // The highest reading seen for the attachment being left, when it still
    // gives one. Asked before the session lock: it is a gate command.
    let live_reading = if previous == mac {
        None
    } else {
        portal.poll_usage(previous).await.ok().map(|(used, _)| used)
    };

    // The move itself is the only thing under the session lock, so a slow
    // gate command never stalls purchases, renewals, expiry or a usage poll.
    let moved = {
        let mut sessions = sessions.lock().await;
        match sessions.rebind_move(previous, mac, &verified.handle, live_reading) {
            Ok(RebindMove::AlreadyHere(session)) => {
                let usage = format!("{}/{}", session.used, session.allotment);
                return answer(
                    StatusCode::OK,
                    serde_json::to_string(&Rebound {
                        status: 1,
                        mac,
                        usage,
                    })
                    .unwrap_or_default(),
                );
            }
            Ok(RebindMove::Moved(moved)) => {
                // The record's address is what a restart reads back, so the
                // move is durable before any gate is touched: a move that
                // cannot be saved is not made.
                if let Err(error) = sessions.save_now(config_dir) {
                    tracing::error!(
                        mac,
                        previous,
                        error = %error,
                        "Session rebind failed: the moved session could not be saved"
                    );
                    sessions.rebind_roll_back(moved);
                    return refuse(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "rebind-failed",
                        "could not rebind the session",
                    );
                }
                moved
            }
            Err(RebindRefusal::Unknown | RebindRefusal::Expired) => {
                tracing::warn!(
                    mac,
                    previous,
                    "Session rebind refused: the ticket names no session here that can still be delivered"
                );
                return refuse(
                    StatusCode::FORBIDDEN,
                    "ticket-invalid",
                    "this session ticket is not valid; request a new one",
                );
            }
            Err(RebindRefusal::TryLater) => {
                tracing::info!(
                    mac,
                    previous,
                    "Session rebind deferred: a move that is not finished, or a payment in flight, stands at one of the addresses"
                );
                return refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "rebind-pending",
                    "the session cannot be moved just now; ask again in a moment",
                );
            }
        }
    };

    let usage = format!("{}/{}", moved.moved.used, moved.moved.allotment);

    // The ticket now names the new address, like the record does.
    let attachment_before = tickets.move_attachment(&verified.handle, mac);

    // The new attachment is metered against its own baseline: what its
    // counters read before it was delivered is not the customer's. The
    // baseline is read and saved before anything is opened, with the move
    // still marked unfinished, so that a recovery never reads it again over
    // traffic the customer has since used. Until it is on disk nothing is
    // delivered: a move whose address cannot be metered is put back whole,
    // and the rebind can be retried.
    if moved.moved.metric == "bytes" {
        let reading = match portal.poll_usage(mac).await {
            Ok((reading, _)) => reading,
            Err(error) => {
                tracing::error!(
                    mac,
                    previous,
                    error = %error,
                    "Session rebind failed: could not read the new attachment's counters, so nothing delivered there could be metered"
                );
                return fail_move(sessions, &mut tickets, config_dir, moved, attachment_before)
                    .await;
            }
        };
        let established = {
            let mut sessions = sessions.lock().await;
            sessions.establish_attachment_baseline(mac, moved.moved.instance, reading, config_dir)
        };
        if let Err(error) = established {
            tracing::error!(
                mac,
                previous,
                error = %error,
                "Session rebind failed: the new attachment's metering baseline could not be saved"
            );
            return fail_move(sessions, &mut tickets, config_dir, moved, attachment_before).await;
        }
    }

    // The gate is opened with the session lock released, and nothing looks
    // at the session again until the monitor's next tick, which drops a
    // record that has run out without a gate to close. So the session is
    // looked at here, immediately before anything is opened for it.
    let deliverable = {
        let sessions = sessions.lock().await;
        sessions.rebind_deliverable(mac, &verified.handle)
    };
    match deliverable {
        RebindDelivery::Stands => {}
        RebindDelivery::Replaced => {
            // A purchase has taken the record's place at the new address
            // meanwhile. It opens its own gate; the session is put back
            // where it stood.
            tracing::info!(
                mac,
                previous,
                "Session rebind: a purchase took the new address meanwhile, and the session is put back"
            );
            return fail_move(sessions, &mut tickets, config_dir, moved, attachment_before).await;
        }
        RebindDelivery::Ended => {
            // The session ran out, or was revoked, since the move. The gate
            // at the address it came from is this session's, and is closed.
            tracing::info!(
                mac,
                previous,
                "Session rebind refused: the session has ended since the move"
            );
            let open_at = (previous != mac).then_some(previous);
            return refuse_ended(sessions, portal, mac, open_at).await;
        }
    }

    // A rebind that moved the record without opening the gate would hand the
    // customer a receipt, not the internet: they arrive as a fresh
    // preauthenticated client, and nothing else authorizes a rotated address.
    if let Err(error) = portal.grant_access(mac).await {
        // Rolled back rather than left half-delivered: the customer keeps the
        // access they already had, the ticket stays valid, and the rebind can
        // simply be retried.
        tracing::error!(
            mac,
            previous,
            error = %error,
            "Session rebind failed: could not authorize the new attachment"
        );
        return fail_move(sessions, &mut tickets, config_dir, moved, attachment_before).await;
    }
    // Make before break: only now is the previous attachment's gate torn
    // down. Left open, it would be an open, unmetered gate on an address the
    // session no longer tracks. A failed close is not a close, and is
    // reported as exactly that: the rebind succeeded, and the customer has
    // access at the new address. The address may have been bought again
    // while the new one was being opened: a session standing there owns its
    // gate now, and it is left alone.
    if previous != mac {
        close_vacated_gate(sessions, portal, previous, "session rebind").await;
    }

    // The session may have run out while its new address was being opened.
    // A gate opened for a session that is over is closed again here: nothing
    // else would close it.
    let ended = {
        let sessions = sessions.lock().await;
        sessions.rebind_deliverable(mac, &verified.handle) == RebindDelivery::Ended
    };
    if ended {
        tracing::info!(
            mac,
            previous,
            "Session rebind refused: the session ran out as its new address was being opened"
        );
        return refuse_ended(sessions, portal, mac, Some(mac)).await;
    }

    // The move is finished: its baseline stands, saved before anything was
    // opened, and its gate work has been attempted to its end, successes and
    // reported failures alike. The record stops saying otherwise, and the
    // monitor's next flush writes that. Until then a crash merely has the
    // monitor redo an open and a close that were already done, and keep the
    // baseline the record already has.
    {
        let mut sessions = sessions.lock().await;
        sessions.rebind_gates_attempted(mac);
        if let Err(error) = sessions.save_to_disk(config_dir) {
            tracing::warn!(mac, error = %error, "session rebind: could not mark the move as finished");
        }
    }

    tracing::info!(mac, previous, usage, "Session rebind completed");
    answer(
        StatusCode::OK,
        serde_json::to_string(&Rebound {
            status: 1,
            mac,
            usage,
        })
        .unwrap_or_default(),
    )
}

/// Put the rebind back whole after it moved the record and then could not go
/// on, and answer it as failed: the customer keeps the access they already
/// had, the ticket stays valid, and the rebind can simply be retried.
async fn fail_move(
    sessions: &Mutex<SessionManager>,
    tickets: &mut tokio::sync::MutexGuard<'_, TicketState>,
    config_dir: &Path,
    moved: Box<MovedSession>,
    attachment_before: Option<Attachment>,
) -> Response {
    {
        let mut sessions = sessions.lock().await;
        sessions.rebind_roll_back(moved);
        if let Err(error) = sessions.save_now(config_dir) {
            tracing::error!(
                error = %error,
                "session rebind: could not save the record after putting it back"
            );
        }
    }
    if let Some(attachment) = attachment_before {
        tickets.restore_attachment(attachment);
    }
    refuse(
        StatusCode::INTERNAL_SERVER_ERROR,
        "rebind-failed",
        "could not rebind the session",
    )
}

/// The answer to a rebind whose session ended while the rebind was being
/// made. Nothing is delivered for a session that is over: the gate it still
/// has, at `open_at`, is closed unless a session bought there since owns it,
/// and the ticket died with the session. The record is left as any session
/// that has run out is, for the monitor to drop.
async fn refuse_ended(
    sessions: &Mutex<SessionManager>,
    portal: &dyn CaptivePortal,
    mac: &str,
    open_at: Option<&str>,
) -> Response {
    if let Some(open_at) = open_at {
        close_vacated_gate(sessions, portal, open_at, "a rebind whose session ended").await;
    }
    sessions.lock().await.rebind_gates_attempted(mac);
    refuse(
        StatusCode::FORBIDDEN,
        "ticket-invalid",
        "this session ticket is not valid; request a new one",
    )
}

/// Go `sessionRebindRequest` (main.go:1528): the ticket is the only field on
/// purpose — the address a session moves to is never a client's claim.
#[derive(serde::Deserialize)]
struct RebindRequest {
    #[serde(default)]
    ticket: String,
}

/// The ticket a rebind body carries. Like Go's streaming decoder, only the
/// first JSON value of the first 8 KiB is read, and the request only from an
/// object (a bare `null` leaves it empty) — serde would otherwise fill the
/// struct from a sequence. The ticket is not trimmed: Go verifies it as it
/// was sent, and one wrapped in spaces does not verify.
fn ticket_of(body: &[u8]) -> Option<String> {
    let limited = &body[..body.len().min(REBIND_BODY_LIMIT)];
    let opens_an_object = limited
        .iter()
        .copied()
        .find(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
        .is_some_and(|byte| byte == b'{');
    let request = opens_an_object
        .then(|| {
            serde_json::Deserializer::from_slice(limited)
                .into_iter::<RebindRequest>()
                .next()
                .and_then(|request| request.ok())
        })
        .flatten()?;
    (!request.ticket.trim().is_empty()).then_some(request.ticket)
}

/// The requesting client's MAC, resolved from the socket (Go
/// `clientMACFromSocket`, main.go:995): the source IP through the lease file
/// and the ARP table. Every client-supplied value is ignored on purpose.
fn client_mac_from_socket(headers: &HeaderMap, remote_addr: SocketAddr) -> Option<String> {
    let ip = crate::mac_resolver::get_client_ip(headers, Some(remote_addr));
    usable_mac(crate::mac_resolver::get_mac_address(&ip))
}

/// Go `isUnknownMAC` (main.go:968): the empty string and the all-zero
/// sentinel carry no usable client identity.
fn usable_mac(mac: Option<String>) -> Option<String> {
    let mac = mac?.trim().to_string();
    (!mac.is_empty() && mac != ZERO_MAC).then_some(mac)
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn answer(status: StatusCode, body: String) -> Response {
    (status, [("content-type", "application/json")], body).into_response()
}

/// Go `sessionTicketResponse` and `sessionRebindResponse` share one refusal
/// shape: `status` 0 with an `error` sentence and a machine-readable `code`.
fn refuse(status: StatusCode, code: &str, message: &str) -> Response {
    let body = serde_json::to_string(&Refusal {
        status: 0,
        error: message,
        code,
    })
    .unwrap_or_default();
    answer(status, body)
}

#[derive(serde::Serialize)]
struct Refusal<'a> {
    status: u8,
    error: &'a str,
    code: &'a str,
}

/// Go `sessionTicketResponse` on success: the fields `omitempty` leaves out
/// are the refusal's.
#[derive(serde::Serialize)]
struct TicketIssued<'a> {
    status: u8,
    ticket: &'a str,
    expires_at: u64,
}

/// Go `sessionRebindResponse` on success.
#[derive(serde::Serialize)]
struct Rebound<'a> {
    status: u8,
    mac: &'a str,
    usage: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portal::ClientState;
    use async_trait::async_trait;
    use base64::Engine;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// Where the session was bought.
    const CLIENT_MAC: &str = "02:11:22:33:44:55";
    /// Where the same device asks from after rotating its address.
    const NEW_MAC: &str = "02:11:22:33:44:66";
    const A_TICKET: &str = r#"{"ticket":"v1.cGF5bG9hZA.c2ln"}"#;
    const ATTACHMENT_ACTIVE: &str = r#"{"status":0,"error":"this session is still in use at its previous address; reconnect and try again once that device has left the network","code":"attachment-active"}"#;
    const TICKET_INVALID: &str = r#"{"status":0,"error":"this session ticket is not valid; request a new one","code":"ticket-invalid"}"#;
    const REBIND_FAILED: &str =
        r#"{"status":0,"error":"could not rebind the session","code":"rebind-failed"}"#;

    /// A gate whose answers each test sets. An address that is not listed is
    /// not registered, and one that is listed is not authenticated unless the
    /// test says so.
    /// What a test wants to happen while the gate is inside one command.
    type Event = Box<dyn Fn() + Send + Sync>;

    struct FakePortal {
        authenticated: std::sync::Mutex<Vec<String>>,
        readings: std::sync::Mutex<Vec<(String, u64)>>,
        unanswerable: AtomicBool,
        grant_fails: AtomicBool,
        revoke_fails: AtomicBool,
        poll_fails: AtomicBool,
        calls: std::sync::Mutex<Vec<String>>,
        /// Set by a test that needs the gate to take its time.
        gates_park: AtomicBool,
        resumed: tokio::sync::Notify,
        /// What a test wants to happen while the gate is inside a command,
        /// each matched once against "<command> <address>".
        inside: std::sync::Mutex<Vec<(String, Event)>>,
    }

    impl FakePortal {
        fn new() -> Self {
            FakePortal {
                authenticated: std::sync::Mutex::new(Vec::new()),
                readings: std::sync::Mutex::new(Vec::new()),
                unanswerable: AtomicBool::new(false),
                grant_fails: AtomicBool::new(false),
                revoke_fails: AtomicBool::new(false),
                poll_fails: AtomicBool::new(false),
                calls: std::sync::Mutex::new(Vec::new()),
                gates_park: AtomicBool::new(false),
                resumed: tokio::sync::Notify::new(),
                inside: std::sync::Mutex::new(Vec::new()),
            }
        }

        /// Run `event` the next time the gate is inside `command`
        /// ("<command> <address>"), before it answers.
        fn while_inside(
            &self,
            command: impl Into<String>,
            event: impl Fn() + Send + Sync + 'static,
        ) {
            self.inside
                .lock()
                .unwrap()
                .push((command.into(), Box::new(event)));
        }

        fn note(&self, call: &str) {
            self.calls.lock().unwrap().push(call.to_string());
        }

        /// What the gate was asked, in order, without the notes that it stood
        /// still.
        fn calls(&self) -> Vec<String> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| *call != "parked")
                .cloned()
                .collect()
        }

        /// How many times the gate has stood still inside a command.
        fn times_parked(&self) -> usize {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| *call == "parked")
                .count()
        }

        fn refused(error: &str) -> crate::error::AppError {
            crate::error::AppError::Internal(error.to_string())
        }

        fn park_gates(&self) {
            self.gates_park.store(true, Ordering::SeqCst);
        }

        fn let_one_gate_command_go(&self) {
            self.resumed.notify_one();
        }

        /// Waits until the gate has stood still inside `count` commands.
        async fn wait_until_parked(&self, times: usize) {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while self.times_parked() < times {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the gate was never reached: {:?}",
                    self.calls()
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }

        /// Stands still inside a gate command until the test lets it go, and
        /// says so first.
        /// What a test asked to happen inside `command`, then the pause a
        /// test asked for.
        async fn between(&self, command: String) {
            self.event_inside(&command);
            self.wait_if_parked().await;
        }

        /// What a test asked to happen inside `command`. A reading is not a
        /// gate command, so it runs an event and never pauses.
        fn event_inside(&self, command: &str) {
            let event = {
                let mut inside = self.inside.lock().unwrap();
                let at = inside.iter().position(|(asked, _)| asked == command);
                at.map(|at| inside.remove(at).1)
            };
            if let Some(event) = event {
                event();
            }
        }

        async fn wait_if_parked(&self) {
            if self.gates_park.load(Ordering::SeqCst) {
                self.note("parked");
                self.resumed.notified().await;
            }
        }
    }

    #[async_trait]
    impl CaptivePortal for FakePortal {
        async fn grant_access(&self, mac: &str) -> Result<(), crate::error::AppError> {
            self.note(&format!("grant {mac}"));
            self.between(format!("grant {mac}")).await;
            if self.grant_fails.load(Ordering::SeqCst) {
                return Err(Self::refused("ndsctl auth failed"));
            }
            Ok(())
        }

        async fn revoke_access(&self, mac: &str) -> Result<(), crate::error::AppError> {
            self.note(&format!("revoke {mac}"));
            self.between(format!("revoke {mac}")).await;
            if self.revoke_fails.load(Ordering::SeqCst) {
                return Err(Self::refused("ndsctl deauth failed"));
            }
            Ok(())
        }

        async fn poll_usage(&self, mac: &str) -> Result<(u64, u64), crate::error::AppError> {
            self.note(&format!("poll {mac}"));
            if self.poll_fails.load(Ordering::SeqCst) {
                return Err(Self::refused("ndsctl state failed"));
            }
            self.event_inside(&format!("poll {mac}"));
            let used = self
                .readings
                .lock()
                .unwrap()
                .iter()
                .find(|(address, _)| address == mac)
                .map(|(_, used)| *used)
                .unwrap_or(0);
            Ok((used, 0))
        }

        async fn is_authenticated(&self, mac: &str) -> bool {
            self.authenticated.lock().unwrap().iter().any(|a| a == mac)
        }

        async fn client_state(&self, mac: &str) -> Result<ClientState, crate::error::AppError> {
            self.note(&format!("probe {mac}"));
            if self.unanswerable.load(Ordering::SeqCst) {
                return Err(Self::refused("ndsctl json failed"));
            }
            let authenticated = self.is_authenticated(mac).await;
            Ok(ClientState {
                registered: authenticated,
                authenticated,
            })
        }
    }

    struct Rig {
        tickets: Mutex<TicketState>,
        sessions: Arc<Mutex<SessionManager>>,
        portal: Arc<FakePortal>,
        /// This rig's own directory for session records, handed to the route
        /// directly: `TOLLGATE_TEST_CONFIG_DIR` is process-wide, and tests
        /// elsewhere set it without being serialized against these.
        dir: tempfile::TempDir,
    }

    impl Rig {
        fn new() -> Self {
            Rig {
                tickets: Mutex::new(TicketState::new()),
                sessions: Arc::new(Mutex::new(SessionManager::new())),
                portal: Arc::new(FakePortal::new()),
                dir: tempfile::tempdir().unwrap(),
            }
        }

        /// A bytes session of `allotment` at `CLIENT_MAC` with `used` of it
        /// consumed, both on the record and at the gate.
        async fn with_session(allotment: u64, used: u64) -> Self {
            let rig = Rig::new();
            {
                let mut sessions = rig.sessions.lock().await;
                sessions.create_session(CLIENT_MAC, allotment, "bytes", 3600);
                sessions.update_usage(CLIENT_MAC, used);
            }
            rig.portal
                .readings
                .lock()
                .unwrap()
                .push((CLIENT_MAC.to_string(), used));
            rig
        }

        /// What `/session/ticket` answers the device at `mac`.
        async fn issue(&self, mac: &str) -> Response {
            issue_ticket(&self.tickets, &self.sessions, Some(mac)).await
        }

        /// A ticket the route has just issued for the device at `mac`.
        async fn ticket_for(&self, mac: &str) -> String {
            let body = body_of(self.issue(mac).await, StatusCode::OK).await;
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["ticket"]
                .as_str()
                .unwrap()
                .to_string()
        }

        /// What `/session/rebind` answers the device at `mac` presenting
        /// `ticket`.
        async fn rebind(&self, mac: &str, ticket: &str) -> Response {
            self.rebind_dir(mac, ticket, self.dir.path()).await
        }

        /// The same, with the records in `dir`.
        async fn rebind_dir(&self, mac: &str, ticket: &str, dir: &Path) -> Response {
            let body = serde_json::to_string(&serde_json::json!({ "ticket": ticket })).unwrap();
            rebind_session(
                &self.tickets,
                &self.sessions,
                self.portal.as_ref(),
                Some(mac),
                body.as_bytes(),
                dir,
            )
            .await
        }

        /// What `/session/rebind` answers the device at `mac` for a body
        /// sent exactly as given.
        async fn rebind_raw(&self, mac: &str, body: &str) -> Response {
            rebind_session(
                &self.tickets,
                &self.sessions,
                self.portal.as_ref(),
                Some(mac),
                body.as_bytes(),
                self.dir.path(),
            )
            .await
        }

        async fn session_at(&self, mac: &str) -> Option<CustomerSession> {
            self.sessions.lock().await.get_session(mac).cloned()
        }

        /// The session at `mac` runs out: nothing renews it, and the monitor
        /// has not come round to drop it yet.
        async fn run_out(&self, mac: &str) {
            let mut sessions = self.sessions.lock().await;
            sessions.sessions.get_mut(mac).unwrap().expiry = 1;
        }

        /// What the gate was asked, in order.
        fn calls(&self) -> Vec<String> {
            self.portal.calls()
        }

        /// The gate's next reading for `mac`.
        fn reading_at(&self, mac: &str, used: u64) {
            let mut readings = self.portal.readings.lock().unwrap();
            readings.retain(|(address, _)| address != mac);
            readings.push((mac.to_string(), used));
        }
    }

    async fn body_of(response: Response, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["content-type"], "application/json");
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn payload_of(ticket: &str) -> serde_json::Value {
        let payload = ticket.split('.').nth(1).expect("a payload part");
        serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload)
                .expect("base64url payload"),
        )
        .expect("a JSON payload")
    }

    /// The signed payload of `ticket`.
    #[tokio::test]
    async fn a_ticket_carries_a_handle_and_a_lifetime_and_nothing_else() {
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;

        let payload = payload_of(&ticket);

        let mut keys: Vec<&str> = payload
            .as_object()
            .expect("a JSON object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["exp", "handle", "iat"],
            "a handle and a lifetime: {payload}"
        );
        assert!(
            !payload.to_string().contains(CLIENT_MAC),
            "a ticket names a session; it never contains one: {payload}"
        );
    }

    #[tokio::test]
    async fn ticket_refuses_an_unidentifiable_client() {
        let rig = Rig::new();
        let response = issue_ticket(&rig.tickets, &rig.sessions, None).await;
        assert_eq!(
            body_of(response, StatusCode::BAD_REQUEST).await,
            r#"{"status":0,"error":"We could not identify your device on the network. Reconnect to the TollGate Wi-Fi and try again.","code":"device-unresolved"}"#
        );
    }

    #[tokio::test]
    async fn ticket_without_a_session_is_not_found() {
        let rig = Rig::new();
        let response = rig.issue(CLIENT_MAC).await;
        assert_eq!(
            body_of(response, StatusCode::NOT_FOUND).await,
            r#"{"status":0,"error":"no session to issue a ticket for","code":"no-session"}"#
        );
    }

    #[tokio::test]
    async fn ticket_for_an_expired_or_used_up_time_session_is_not_found() {
        let rig = Rig::new();
        {
            let mut sessions = rig.sessions.lock().await;
            sessions.create_session(CLIENT_MAC, 1_000, "bytes", 0);
            sessions.create_session(NEW_MAC, 60_000, "milliseconds", 3600);
            sessions.update_usage(NEW_MAC, 60_000);
        }
        for mac in [CLIENT_MAC, NEW_MAC] {
            let body = body_of(rig.issue(mac).await, StatusCode::NOT_FOUND).await;
            assert!(body.contains("\"no-session\""), "{mac}: {body}");
        }
        assert!(rig.calls().is_empty(), "issuing asks the gate nothing");
    }

    #[tokio::test]
    async fn a_byte_session_that_has_just_reached_its_cap_still_names_a_session() {
        // Go's `sessionHasExpired` ends only a TIME session by usage. A byte
        // session names its session until the monitor retires the record.
        let rig = Rig::with_session(1_000, 1_000).await;

        let response = rig.issue(CLIENT_MAC).await;

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn ticket_for_a_live_session_is_issued_and_names_it() {
        let rig = Rig::with_session(1_000, 400).await;
        let before = unix_secs();

        let body = body_of(rig.issue(CLIENT_MAC).await, StatusCode::OK).await;
        let answer: serde_json::Value = serde_json::from_str(&body).unwrap();

        assert_eq!(answer["status"], 1, "{body}");
        let ticket = answer["ticket"].as_str().expect("a ticket");
        assert!(ticket.starts_with("v1."), "{body}");
        let expires_at = answer["expires_at"].as_u64().expect("an expiry");
        assert!(
            expires_at > before && expires_at <= unix_secs() + 12 * 60 * 60,
            "a ticket lives twelve hours: {body}"
        );
        assert!(
            body.starts_with(r#"{"status":1,"ticket":"v1."#),
            "status, ticket, then expiry, and no refusal fields: {body}"
        );
        let tail = body.rsplit(',').next().unwrap();
        let digits = tail
            .strip_prefix(r#""expires_at":"#)
            .and_then(|rest| rest.strip_suffix('}'))
            .unwrap_or_else(|| panic!("an expiry closes the body: {body}"));
        assert!(
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()),
            "{body}"
        );

        let verified = rig
            .tickets
            .lock()
            .await
            .verify(ticket)
            .expect("a ticket just issued verifies");
        assert_eq!(
            verified.mac, CLIENT_MAC,
            "it names the asking device's session"
        );
        assert_eq!(verified.expires_at, expires_at);

        let session = rig.session_at(CLIENT_MAC).await.unwrap();
        assert_eq!(
            session.ticket_handle.as_deref(),
            Some(verified.handle.as_str())
        );
        assert_eq!(session.ticket_expires_at, expires_at);
        assert!(
            !serde_json::to_string(&session).unwrap().contains("ticket"),
            "and nothing of it is written to the record's file"
        );
    }

    #[tokio::test]
    async fn every_ticket_for_a_session_names_the_same_session() {
        let rig = Rig::with_session(1_000, 400).await;

        let first = rig.ticket_for(CLIENT_MAC).await;
        let second = rig.ticket_for(CLIENT_MAC).await;

        // The envelope is a signature over a handle and two instants, not a
        // nonce: two issued in one second are the same bytes, as in Go.
        let mut tickets = rig.tickets.lock().await;
        let handles: Vec<String> = [&first, &second]
            .iter()
            .map(|ticket| tickets.verify(ticket).expect("verifies").handle)
            .collect();
        assert_eq!(handles[0], handles[1], "one handle for one session");
        assert_eq!(
            handles[0],
            rig.session_at(CLIENT_MAC)
                .await
                .unwrap()
                .ticket_handle
                .unwrap()
        );
    }

    #[tokio::test]
    async fn ticket_is_answered_for_the_socket_client_only() {
        // Another device's live session gives the caller no ticket.
        let rig = Rig::with_session(1_000, 400).await;
        let response = rig.issue(NEW_MAC).await;
        let body = body_of(response, StatusCode::NOT_FOUND).await;
        assert!(body.contains("\"no-session\""), "{body}");
    }

    #[tokio::test]
    async fn rebind_refuses_an_unidentifiable_client_before_reading_the_ticket() {
        let rig = Rig::new();
        let response = rebind_session(
            &rig.tickets,
            &rig.sessions,
            rig.portal.as_ref(),
            None,
            A_TICKET.as_bytes(),
            rig.dir.path(),
        )
        .await;
        assert_eq!(
            body_of(response, StatusCode::BAD_REQUEST).await,
            r#"{"status":0,"error":"We could not identify your device on the network. Reconnect to the TollGate Wi-Fi and try again.","code":"device-unresolved"}"#
        );
    }

    #[tokio::test]
    async fn rebind_without_a_usable_ticket_is_an_invalid_request() {
        let rig = Rig::new();
        for body in [
            "",
            "{}",
            "   ",
            "{",
            "not json",
            r#"{"ticket":"   "}"#,
            r#"{"ticket":""}"#,
            r#"{"ticket":123}"#,
            r#"{"ticket":null}"#,
            "null",
            r#"["v1.cGF5bG9hZA.c2ln"]"#,
            r#""v1.cGF5bG9hZA.c2ln""#,
        ] {
            let response = rebind_session(
                &rig.tickets,
                &rig.sessions,
                rig.portal.as_ref(),
                Some(NEW_MAC),
                body.as_bytes(),
                rig.dir.path(),
            )
            .await;
            assert_eq!(
                body_of(response, StatusCode::BAD_REQUEST).await,
                r#"{"status":0,"error":"a session ticket is required","code":"invalid-request"}"#,
                "body {body:?}"
            );
        }
    }

    #[tokio::test]
    async fn rebind_refuses_every_ticket_this_process_cannot_know() {
        let rig = Rig::with_session(1_000, 400).await;
        for ticket in [
            "v1.cGF5bG9hZA.c2ln",
            "not-a-ticket",
            "v1..",
            "  v1.cGF5bG9hZA.c2ln  ",
        ] {
            let response = rig.rebind(NEW_MAC, ticket).await;
            assert_eq!(
                body_of(response, StatusCode::FORBIDDEN).await,
                TICKET_INVALID,
                "ticket {ticket:?}"
            );
        }
        assert!(
            rig.calls().is_empty(),
            "an unusable ticket is refused before the gate is asked anything"
        );

        // Leading whitespace does not hide the object.
        let response = rebind_session(
            &rig.tickets,
            &rig.sessions,
            rig.portal.as_ref(),
            Some(NEW_MAC),
            b" \n\t{\"ticket\":\"v1.cGF5bG9hZA.c2ln\"}",
            rig.dir.path(),
        )
        .await;
        let answer = body_of(response, StatusCode::FORBIDDEN).await;
        assert!(answer.contains("\"ticket-invalid\""), "{answer}");
    }

    #[tokio::test]
    async fn a_ticket_from_before_a_restart_moves_nothing() {
        let before = Rig::with_session(1_000, 400).await;
        let ticket = before.ticket_for(CLIENT_MAC).await;

        // The same session, read back after a restart: the key and the store
        // were memory-only, so the record no longer carries the handle.
        let after = Rig::new();
        {
            let mut sessions = after.sessions.lock().await;
            let mut restored = before.session_at(CLIENT_MAC).await.unwrap();
            restored.ticket_handle = None;
            restored.ticket_expires_at = 0;
            sessions.sessions.insert(CLIENT_MAC.to_string(), restored);
        }

        let response = after.rebind(NEW_MAC, &ticket).await;

        assert_eq!(
            body_of(response, StatusCode::FORBIDDEN).await,
            TICKET_INVALID
        );
        assert!(after.session_at(NEW_MAC).await.is_none());
        assert!(after.session_at(CLIENT_MAC).await.is_some());
        assert!(after.calls().is_empty());
    }

    #[tokio::test]
    async fn a_rebind_moves_the_session_to_the_asking_address() {
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;

        let response = rig.rebind(NEW_MAC, &ticket).await;

        assert_eq!(
            body_of(response, StatusCode::OK).await,
            format!(r#"{{"status":1,"mac":"{NEW_MAC}","usage":"400/1000"}}"#)
        );
        let moved = rig
            .session_at(NEW_MAC)
            .await
            .expect("delivered at the new address");
        assert_eq!(moved.used, 400, "the meter is carried");
        assert_eq!(moved.carried, 400);
        assert!(
            rig.session_at(CLIENT_MAC).await.is_none(),
            "and no longer at the old one"
        );
        assert_eq!(
            rig.calls(),
            [
                format!("probe {CLIENT_MAC}"),
                format!("poll {CLIENT_MAC}"),
                format!("poll {NEW_MAC}"),
                format!("grant {NEW_MAC}"),
                format!("revoke {CLIENT_MAC}"),
            ],
            "asked, measured, opened, and only then closed"
        );

        // The move's gate work is done, and the record no longer says
        // otherwise, in memory and in the file.
        assert_eq!(moved.rebind_from, None);
        {
            let sessions = rig.sessions.lock().await;
            sessions
                .flush_if_dirty(rig.dir.path())
                .expect("the route leaves the cleared note to this flush");
        }
        let on_disk = SessionManager::load_from_disk(rig.dir.path());
        assert!(on_disk.get_session(NEW_MAC).is_some());
        assert!(on_disk.get_session(CLIENT_MAC).is_none());
        assert_eq!(on_disk.get_session(NEW_MAC).unwrap().used, 400);
        assert_eq!(
            on_disk.get_session(NEW_MAC).unwrap().rebind_from,
            None,
            "so that a crash from here on does not have the monitor repeat the gate work"
        );
    }

    #[tokio::test]
    async fn the_same_ticket_presented_again_from_the_new_address_changes_nothing() {
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        rig.rebind(NEW_MAC, &ticket).await;
        rig.portal.calls.lock().unwrap().clear();

        let response = rig.rebind(NEW_MAC, &ticket).await;

        assert_eq!(
            body_of(response, StatusCode::OK).await,
            format!(r#"{{"status":1,"mac":"{NEW_MAC}","usage":"400/1000"}}"#)
        );
        assert!(
            rig.calls().is_empty(),
            "already delivered here: the gate is not asked, opened or closed"
        );
    }

    #[tokio::test]
    async fn a_rebind_to_the_address_the_session_is_already_at_changes_nothing() {
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;

        let response = rig.rebind(CLIENT_MAC, &ticket).await;

        assert_eq!(
            body_of(response, StatusCode::OK).await,
            format!(r#"{{"status":1,"mac":"{CLIENT_MAC}","usage":"400/1000"}}"#)
        );
        assert!(rig.calls().is_empty());
    }

    #[tokio::test]
    async fn a_rebind_is_refused_while_the_previous_attachment_is_still_authenticated() {
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        rig.portal
            .authenticated
            .lock()
            .unwrap()
            .push(CLIENT_MAC.to_string());

        let response = rig.rebind(NEW_MAC, &ticket).await;

        assert_eq!(
            body_of(response, StatusCode::CONFLICT).await,
            ATTACHMENT_ACTIVE
        );
        assert!(rig.session_at(CLIENT_MAC).await.is_some(), "nothing moved");
        assert!(rig.session_at(NEW_MAC).await.is_none());
        assert_eq!(
            rig.calls(),
            [format!("probe {CLIENT_MAC}")],
            "and nothing else was asked"
        );
    }

    #[tokio::test]
    async fn a_rebind_proceeds_when_the_gate_cannot_say_whether_the_old_attachment_is_gone() {
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        rig.portal.unanswerable.store(true, Ordering::SeqCst);

        let response = rig.rebind(NEW_MAC, &ticket).await;

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "failing closed would strand a legitimate rotation"
        );
        assert!(rig.session_at(NEW_MAC).await.is_some());
    }

    #[tokio::test]
    async fn a_ticket_whose_session_was_retired_moves_nothing() {
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        // Retired, and bought again under the same address: a different session.
        rig.sessions
            .lock()
            .await
            .create_session(CLIENT_MAC, 5_000, "bytes", 3600);

        let response = rig.rebind(NEW_MAC, &ticket).await;

        assert_eq!(
            body_of(response, StatusCode::FORBIDDEN).await,
            TICKET_INVALID
        );
        assert_eq!(
            rig.session_at(CLIENT_MAC).await.unwrap().allotment,
            5_000,
            "the new session is not the old ticket's to move"
        );
        assert!(rig.session_at(NEW_MAC).await.is_none());
        assert_eq!(
            rig.calls(),
            [format!("probe {CLIENT_MAC}"), format!("poll {CLIENT_MAC}")]
        );
    }

    #[tokio::test]
    async fn a_rebind_that_cannot_authorize_the_new_attachment_puts_everything_back() {
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        rig.portal.grant_fails.store(true, Ordering::SeqCst);

        let response = rig.rebind(NEW_MAC, &ticket).await;

        assert_eq!(
            body_of(response, StatusCode::INTERNAL_SERVER_ERROR).await,
            REBIND_FAILED
        );
        let back = rig.session_at(CLIENT_MAC).await.expect("back where it was");
        assert_eq!(back.used, 400);
        assert_eq!(
            back.rebind_from, None,
            "it is the record that stood, not a moved one"
        );
        assert!(rig.session_at(NEW_MAC).await.is_none());
        assert!(
            !rig.calls().iter().any(|call| call.starts_with("revoke")),
            "the access the customer had is untouched"
        );
        let on_disk = SessionManager::load_from_disk(rig.dir.path());
        assert!(on_disk.get_session(CLIENT_MAC).is_some());
        assert!(on_disk.get_session(NEW_MAC).is_none());

        // The ticket still names the session, so the rebind can be retried.
        rig.portal.grant_fails.store(false, Ordering::SeqCst);
        let response = rig.rebind(NEW_MAC, &ticket).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_move_that_cannot_be_saved_is_not_made() {
        // A file where the directory should be: nothing can be written there,
        // whoever runs the test.
        let not_a_dir = tempfile::NamedTempFile::new().unwrap();
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;

        let response = rig.rebind_dir(NEW_MAC, &ticket, not_a_dir.path()).await;

        assert_eq!(
            body_of(response, StatusCode::INTERNAL_SERVER_ERROR).await,
            REBIND_FAILED
        );
        assert!(
            rig.session_at(CLIENT_MAC).await.is_some(),
            "the record stays where it was saved"
        );
        assert!(rig.session_at(NEW_MAC).await.is_none());
        assert!(
            !rig.calls().iter().any(|call| call.starts_with("grant")),
            "no gate is touched for a move that is not made"
        );
    }

    #[tokio::test]
    async fn a_close_of_the_old_gate_that_cannot_be_confirmed_does_not_fail_the_rebind() {
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        rig.portal.revoke_fails.store(true, Ordering::SeqCst);

        let response = rig.rebind(NEW_MAC, &ticket).await;

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the customer has access at the new address"
        );
        assert!(rig.session_at(NEW_MAC).await.is_some());
        assert!(
            rig.calls().contains(&format!("revoke {CLIENT_MAC}")),
            "the close was attempted, and its failure reported"
        );
    }

    #[tokio::test]
    async fn the_new_attachment_is_metered_from_where_its_counters_stand() {
        let rig = Rig::with_session(1_000, 400).await;
        // The new address has already moved 150 bytes before it was authorized.
        rig.reading_at(NEW_MAC, 150);
        let ticket = rig.ticket_for(CLIENT_MAC).await;

        rig.rebind(NEW_MAC, &ticket).await;

        let moved = rig.session_at(NEW_MAC).await.unwrap();
        assert_eq!(moved.attachment_baseline, Some(150));
        assert_eq!(moved.used, 400, "the carried total, no more");
    }

    #[tokio::test]
    async fn a_higher_live_reading_of_the_old_attachment_is_what_is_carried() {
        let rig = Rig::with_session(1_000, 400).await;
        // The monitor's last reading is 400; the gate has since counted 600.
        rig.reading_at(CLIENT_MAC, 600);
        let ticket = rig.ticket_for(CLIENT_MAC).await;

        let body = body_of(rig.rebind(NEW_MAC, &ticket).await, StatusCode::OK).await;

        assert!(body.contains(r#""usage":"600/1000""#), "{body}");
        assert_eq!(rig.session_at(NEW_MAC).await.unwrap().carried, 600);
    }

    #[tokio::test]
    async fn rebind_reads_the_first_json_value_and_ignores_other_fields() {
        let rig = Rig::new();
        // Go verifies the ticket as it was sent: one wrapped in spaces does not verify.
        let request =
            r#"{"mac":"02:11:22:33:44:66","ticket":" v1.cGF5bG9hZA.c2ln "} and trailing text"#;
        let answer = body_of(
            rig.rebind_raw(NEW_MAC, request).await,
            StatusCode::FORBIDDEN,
        )
        .await;
        assert!(answer.contains("\"ticket-invalid\""), "{answer}");
    }

    #[tokio::test]
    async fn rebind_reads_at_most_the_first_8_kib() {
        let rig = Rig::new();
        // The object closes inside the limit and a long tail follows it: only
        // the first value is read.
        let tailed = format!(
            r#"{{"ticket":"v1.cGF5bG9hZA.c2ln"}}{} trailing text"#,
            " ".repeat(9000)
        );
        let answer = body_of(
            rig.rebind_raw(NEW_MAC, &tailed).await,
            StatusCode::FORBIDDEN,
        )
        .await;
        assert!(answer.contains("\"ticket-invalid\""), "{answer}");

        // The ticket lies beyond the limit, so the cut leaves an unreadable body.
        let beyond = format!(
            r#"{{"pad":"{}","ticket":"v1.cGF5bG9hZA.c2ln"}}"#,
            "x".repeat(9000)
        );
        let answer = body_of(
            rig.rebind_raw(NEW_MAC, &beyond).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert!(answer.contains("\"invalid-request\""), "{answer}");
    }

    #[test]
    fn zero_and_empty_addresses_are_no_identity() {
        assert_eq!(usable_mac(None), None);
        assert_eq!(usable_mac(Some(String::new())), None);
        assert_eq!(usable_mac(Some("  ".to_string())), None);
        assert_eq!(usable_mac(Some(ZERO_MAC.to_string())), None);
        assert_eq!(usable_mac(Some(" 00:00:00:00:00:00 ".to_string())), None);
        assert_eq!(
            usable_mac(Some(" 02:11:22:33:44:55 ".to_string())),
            Some(CLIENT_MAC.to_string())
        );
    }
    /// The monitor finishes moves under the ticket lock, on the strength that
    /// a move saying it is unfinished is not one a rebind is making. That
    /// holds only if a rebind keeps the lock for as long as it works on the
    /// gates: through the close of the old address too, not only the open of
    /// the new one.
    #[tokio::test]
    async fn a_rebind_holds_the_ticket_lock_for_as_long_as_it_works_on_the_gates() {
        let rig = Arc::new(Rig::with_session(1_000, 400).await);
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        rig.portal.park_gates();

        let rebind = {
            let rig = rig.clone();
            tokio::spawn(async move { rig.rebind(NEW_MAC, &ticket).await })
        };
        rig.portal.wait_until_parked(1).await;
        assert!(
            rig.tickets.try_lock().is_err(),
            "held while the new address is being opened: {:?}",
            rig.portal.calls()
        );
        rig.portal.let_one_gate_command_go();

        rig.portal.wait_until_parked(2).await;
        assert!(
            rig.tickets.try_lock().is_err(),
            "and while the old address is being closed: {:?}",
            rig.portal.calls()
        );
        rig.portal.let_one_gate_command_go();

        assert_eq!(rebind.await.unwrap().status(), StatusCode::OK);
        assert!(
            rig.tickets.try_lock().is_ok(),
            "released once the move is done"
        );
    }

    /// The baseline is what keeps traffic that is not the customer's off the
    /// moved session, and nothing is delivered until it is on disk. When the
    /// gate cannot report the new address's counters, nothing is opened
    /// there: a later reading would count the customer's own traffic as if
    /// it came before the attachment, and until then the address would be
    /// unmetered. The move is put back whole, and the same ticket moves the
    /// session once the gate can report.
    #[tokio::test]
    async fn a_rebind_whose_new_counters_cannot_be_read_puts_the_session_back() {
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        rig.portal.poll_fails.store(true, Ordering::SeqCst);

        let response = rig.rebind(NEW_MAC, &ticket).await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body_of(response, StatusCode::INTERNAL_SERVER_ERROR).await,
            REBIND_FAILED
        );
        assert!(
            !rig.calls().iter().any(|call| call.starts_with("grant")),
            "nothing is opened for an address whose counters cannot be read: {:?}",
            rig.calls()
        );
        let back = rig
            .session_at(CLIENT_MAC)
            .await
            .expect("back where it stood");
        assert_eq!((back.allotment, back.used), (1_000, 400));
        assert_eq!(back.attachment_baseline, None);
        assert_eq!(
            back.rebind_from, None,
            "and it carries no note of a move to finish"
        );
        assert!(rig.session_at(NEW_MAC).await.is_none());

        rig.portal.poll_fails.store(false, Ordering::SeqCst);
        let response = rig.rebind(NEW_MAC, &ticket).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the ticket still names the session, so the rebind can be retried"
        );
    }

    /// A ticket says its session was live when the ticket was issued, and
    /// nothing about the moment it is used. A session that has run out since
    /// has nothing left to deliver, and a gate opened for it would be open
    /// with no session behind it: the monitor drops the record without a gate
    /// to close.
    #[tokio::test]
    async fn a_ticket_for_a_session_that_has_run_out_moves_nothing() {
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        rig.run_out(CLIENT_MAC).await;

        let response = rig.rebind(NEW_MAC, &ticket).await;

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            body_of(response, StatusCode::FORBIDDEN).await,
            TICKET_INVALID
        );
        assert!(
            !rig.calls().iter().any(|call| call.starts_with("grant")),
            "nothing is opened: {:?}",
            rig.calls()
        );
        assert!(rig.session_at(NEW_MAC).await.is_none(), "and nothing moved");
        assert!(rig.session_at(CLIENT_MAC).await.is_some());
    }

    /// The gate is opened with the session lock released, so the session can
    /// run out, or be replaced, between the move and the open. Nothing is
    /// opened for a session that is over, and the gate at the address it came
    /// from is closed.
    #[tokio::test]
    async fn a_session_that_runs_out_before_its_new_address_is_opened_gets_nothing_opened() {
        let rig = Arc::new(Rig::with_session(1_000, 400).await);
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        {
            let sessions = rig.sessions.clone();
            rig.portal.while_inside(format!("poll {NEW_MAC}"), move || {
                sessions
                    .try_lock()
                    .unwrap()
                    .sessions
                    .get_mut(NEW_MAC)
                    .unwrap()
                    .expiry = 1;
            });
        }

        let response = rig.rebind(NEW_MAC, &ticket).await;

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            body_of(response, StatusCode::FORBIDDEN).await,
            TICKET_INVALID
        );
        assert_eq!(
            rig.calls(),
            [
                format!("probe {CLIENT_MAC}"),
                format!("poll {CLIENT_MAC}"),
                format!("poll {NEW_MAC}"),
                format!("revoke {CLIENT_MAC}"),
            ],
            "nothing is opened, and the old address is closed"
        );
        let moved = rig.session_at(NEW_MAC).await.unwrap();
        assert_eq!(
            moved.rebind_from, None,
            "the record is left as any session that has run out is, for the monitor to drop"
        );
    }

    /// A purchase that takes the record's place at the new address is left
    /// alone. The session is put back where it stood, with its ticket. The
    /// purchase takes over the note of the unfinished move until recovery
    /// finishes it, and a rebind into the address waits for that.
    #[tokio::test]
    async fn a_purchase_at_the_new_address_puts_the_moved_session_back() {
        let rig = Arc::new(Rig::with_session(1_000, 400).await);
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        {
            let sessions = rig.sessions.clone();
            rig.portal.while_inside(format!("poll {NEW_MAC}"), move || {
                sessions
                    .try_lock()
                    .unwrap()
                    .create_session(NEW_MAC, 7_000, "bytes", 3600);
            });
        }

        let response = rig.rebind(NEW_MAC, &ticket).await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body_of(response, StatusCode::INTERNAL_SERVER_ERROR).await,
            REBIND_FAILED
        );
        assert!(
            !rig.calls().iter().any(|call| call.starts_with("grant")),
            "the rebind opens nothing: {:?}",
            rig.calls()
        );
        let back = rig
            .session_at(CLIENT_MAC)
            .await
            .expect("back where it stood");
        assert_eq!((back.allotment, back.used), (1_000, 400));
        assert_eq!(back.rebind_from, None);
        assert_eq!(
            rig.session_at(NEW_MAC).await.unwrap().allotment,
            7_000,
            "and the purchase is neither removed nor overwritten"
        );

        assert_eq!(
            rig.session_at(NEW_MAC)
                .await
                .unwrap()
                .rebind_from
                .as_deref(),
            Some(CLIENT_MAC),
            "the purchase took over the note of the move it replaced"
        );
        let response = rig.rebind(NEW_MAC, &ticket).await;
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "so a rebind into the address waits until recovery has finished it"
        );

        // Recovery finishes the move of the purchase's record.
        rig.sessions
            .lock()
            .await
            .sessions
            .get_mut(NEW_MAC)
            .unwrap()
            .rebind_from = None;

        let response = rig.rebind(NEW_MAC, &ticket).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the ticket still names the session, so the rebind can be retried"
        );
    }

    /// The session can run out while its new address is being opened. A gate
    /// opened for a session that is over is closed again: nothing else would
    /// close it.
    #[tokio::test]
    async fn a_session_that_runs_out_while_its_new_address_is_being_opened_gets_it_closed_again() {
        let rig = Arc::new(Rig::with_session(1_000, 400).await);
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        rig.portal.park_gates();

        let rebind = {
            let rig = rig.clone();
            tokio::spawn(async move { rig.rebind(NEW_MAC, &ticket).await })
        };
        rig.portal.wait_until_parked(1).await;
        assert!(
            rig.calls().iter().any(|call| call.starts_with("grant")),
            "the gate is inside the open: {:?}",
            rig.calls()
        );
        rig.run_out(NEW_MAC).await;
        // Then the close of the old address, and the close of the new one.
        rig.portal.let_one_gate_command_go();
        rig.portal.wait_until_parked(2).await;
        rig.portal.let_one_gate_command_go();
        rig.portal.wait_until_parked(3).await;
        rig.portal.let_one_gate_command_go();

        let response = rebind.await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            body_of(response, StatusCode::FORBIDDEN).await,
            TICKET_INVALID
        );
        assert_eq!(
            rig.calls(),
            [
                format!("probe {CLIENT_MAC}"),
                format!("poll {CLIENT_MAC}"),
                format!("poll {NEW_MAC}"),
                format!("grant {NEW_MAC}"),
                format!("revoke {CLIENT_MAC}"),
                format!("revoke {NEW_MAC}"),
            ],
            "the address that was just opened is closed again"
        );
    }

    /// The baseline is what keeps traffic that is not the customer's off the
    /// moved session. It is saved before anything is opened, with the move
    /// still marked unfinished, so that a recovery can tell it from one it
    /// has yet to read, and never reads again over traffic the customer has
    /// used since.
    #[tokio::test]
    async fn the_metering_baseline_is_on_disk_before_the_new_address_is_opened() {
        let rig = Arc::new(Rig::with_session(1_000, 400).await);
        rig.reading_at(NEW_MAC, 150);
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        rig.portal.park_gates();

        let rebind = {
            let rig = rig.clone();
            tokio::spawn(async move { rig.rebind(NEW_MAC, &ticket).await })
        };
        rig.portal.wait_until_parked(1).await;

        let on_disk = SessionManager::load_from_disk(rig.dir.path());
        let saved = on_disk.get_session(NEW_MAC).expect("the move is on disk");
        assert_eq!(
            saved.attachment_baseline,
            Some(150),
            "the baseline is on disk while the gate is still inside the open"
        );
        assert_eq!(
            saved.rebind_from.as_deref(),
            Some(CLIENT_MAC),
            "and the move still says it is unfinished"
        );

        rig.portal.let_one_gate_command_go();
        rig.portal.wait_until_parked(2).await;
        rig.portal.let_one_gate_command_go();
        assert_eq!(rebind.await.unwrap().status(), StatusCode::OK);
    }

    /// Purchases take no ticket lock: a session can be bought at the address
    /// a rebind moves a session away from while the new address is being
    /// opened. Its gate is its own, and the rebind does not close it.
    #[tokio::test]
    async fn a_session_bought_at_the_old_address_meanwhile_keeps_its_gate() {
        let rig = Arc::new(Rig::with_session(1_000, 400).await);
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        rig.portal.park_gates();

        let rebind = {
            let rig = rig.clone();
            tokio::spawn(async move { rig.rebind(NEW_MAC, &ticket).await })
        };
        rig.portal.wait_until_parked(1).await;
        rig.sessions
            .try_lock()
            .unwrap()
            .create_session(CLIENT_MAC, 7_000, "bytes", 3600);
        rig.portal.let_one_gate_command_go();

        // Nothing more is asked of the gate. Were the old address asked
        // about, the rebind would stand paused at it.
        let response = tokio::time::timeout(std::time::Duration::from_secs(2), rebind)
            .await
            .expect("the rebind never answered: it went on to the gate about the old address")
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            rig.calls(),
            [
                format!("probe {CLIENT_MAC}"),
                format!("poll {CLIENT_MAC}"),
                format!("poll {NEW_MAC}"),
                format!("grant {NEW_MAC}"),
            ],
            "the old address is not closed: a session stands there"
        );
        assert_eq!(rig.session_at(CLIENT_MAC).await.unwrap().allotment, 7_000);
    }

    /// The same purchase, landing while the old address's gate is being
    /// closed. The close took a gate that had just been given, so it is
    /// opened again.
    #[tokio::test]
    async fn a_session_bought_at_the_old_address_as_its_gate_was_being_closed_has_it_opened_again()
    {
        let rig = Rig::with_session(1_000, 400).await;
        let ticket = rig.ticket_for(CLIENT_MAC).await;
        {
            let sessions = rig.sessions.clone();
            rig.portal
                .while_inside(format!("revoke {CLIENT_MAC}"), move || {
                    sessions
                        .try_lock()
                        .unwrap()
                        .create_session(CLIENT_MAC, 7_000, "bytes", 3600);
                });
        }

        let response = rig.rebind(NEW_MAC, &ticket).await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            rig.calls(),
            [
                format!("probe {CLIENT_MAC}"),
                format!("poll {CLIENT_MAC}"),
                format!("poll {NEW_MAC}"),
                format!("grant {NEW_MAC}"),
                format!("revoke {CLIENT_MAC}"),
                format!("grant {CLIENT_MAC}"),
            ],
            "the close took the gate the purchase had just been given, so it is opened again"
        );
        assert_eq!(rig.session_at(CLIENT_MAC).await.unwrap().allotment, 7_000);
        assert_eq!(
            rig.session_at(NEW_MAC).await.unwrap().allotment,
            1_000,
            "and the rebind's session stands where it was moved to"
        );
    }
}
