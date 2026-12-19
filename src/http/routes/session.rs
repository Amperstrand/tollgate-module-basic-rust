//! POST /session/ticket and POST /session/rebind — the session-ticket surface.
//!
//! Port of Go `src/main.go` at `0ebff6ff`: `HandleSessionTicket` (:1555) and
//! `HandleSessionRebind` (:1606), registered unconditionally by
//! `registerIdentityRoutes` (:2058, :2063).
//!
//! Both routes resolve the client from the socket — never from a `mac`
//! parameter or a body field — because a ticket can only ever name the
//! session of the device asking.
//!
//! What the port can answer today, over what it has:
//!
//! - `/session/ticket`: 404 `no-session` for a client with no live session;
//!   for a client WITH one, 500 `ticket-unavailable`. The port has no ticket
//!   signer or attachment store (Go `src/merchant/session_ticket.go`), so it
//!   cannot issue — Go's own answer when `IssueSessionTicket` fails for any
//!   reason other than "no session".
//! - `/session/rebind`: 400 `invalid-request` for a body without a ticket,
//!   then 403 `ticket-invalid` for every ticket, because this process has
//!   never issued one: no handle is known to it, exactly as after a module
//!   restart in Go. The success answer and 409 `attachment-active` need
//!   `RebindSession` and are unreachable here.

use crate::http::AppState;
use crate::session::SessionManager;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;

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
    let sessions = state.sessions.lock().await;
    ticket_answer(&sessions, mac.as_deref())
}

/// The ticket route's answer once the socket has been read: `mac` is the
/// resolved client, or `None` when it could not be identified.
fn ticket_answer(sessions: &SessionManager, mac: Option<&str>) -> Response {
    let Some(mac) = mac else {
        tracing::warn!("Session ticket refused: the client has no resolvable identity");
        return refuse(
            StatusCode::BAD_REQUEST,
            DEVICE_UNRESOLVED_CODE,
            DEVICE_UNRESOLVED_MESSAGE,
        );
    };
    if !sessions.is_active(mac) {
        // Nothing to name. /session-state already tells a portal whether this
        // is a first-time visitor or a spent session, so the honest answer is
        // a distinct code rather than an empty ticket.
        tracing::info!(
            mac,
            "Session ticket refused: the client has no session to bind a ticket to"
        );
        return refuse(
            StatusCode::NOT_FOUND,
            "no-session",
            "no session to issue a ticket for",
        );
    }
    tracing::error!(
        mac,
        "Could not issue a session ticket: this port has no ticket signer or attachment store"
    );
    refuse(
        StatusCode::INTERNAL_SERVER_ERROR,
        "ticket-unavailable",
        "could not issue a session ticket",
    )
}

pub async fn handle_session_rebind(
    headers: HeaderMap,
    ConnectInfo(remote_addr): ConnectInfo<SocketAddr>,
    body: axum::body::Bytes,
) -> Response {
    let mac = client_mac_from_socket(&headers, remote_addr);
    rebind_answer(mac.as_deref(), &body)
}

/// The rebind route's answer once the socket has been read.
fn rebind_answer(mac: Option<&str>, body: &[u8]) -> Response {
    let Some(mac) = mac else {
        tracing::warn!("Session rebind refused: the client has no resolvable identity");
        return refuse(
            StatusCode::BAD_REQUEST,
            DEVICE_UNRESOLVED_CODE,
            DEVICE_UNRESOLVED_MESSAGE,
        );
    };
    if !carries_ticket(body) {
        return refuse(
            StatusCode::BAD_REQUEST,
            "invalid-request",
            "a session ticket is required",
        );
    }
    // This process issues no tickets, so no handle is known to it. That is
    // Go's state right after a module restart (the memory-only key and
    // store): the ticket cannot be used, and the client must ask for another.
    tracing::warn!(mac, "Session rebind refused: the ticket is not usable");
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

/// Whether the body carries a non-blank `ticket`. Like Go's streaming
/// decoder, only the first JSON value of the first 8 KiB is read, and the
/// request only from an object (a bare `null` leaves it empty) — serde would
/// otherwise fill the struct from a sequence.
fn carries_ticket(body: &[u8]) -> bool {
    let limited = &body[..body.len().min(REBIND_BODY_LIMIT)];
    let opens_an_object = limited
        .iter()
        .copied()
        .find(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
        .is_some_and(|byte| byte == b'{');
    opens_an_object
        && serde_json::Deserializer::from_slice(limited)
            .into_iter::<RebindRequest>()
            .next()
            .and_then(|request| request.ok())
            .is_some_and(|request| !request.ticket.trim().is_empty())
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

/// Go `sessionTicketResponse` and `sessionRebindResponse` share one refusal
/// shape: `status` 0 with an `error` sentence and a machine-readable `code`.
fn refuse(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        [("content-type", "application/json")],
        serde_json::to_string(&Refusal {
            status: 0,
            error: message,
            code,
        })
        .unwrap_or_default(),
    )
        .into_response()
}

#[derive(serde::Serialize)]
struct Refusal<'a> {
    status: u8,
    error: &'a str,
    code: &'a str,
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT_MAC: &str = "02:11:22:33:44:55";
    const A_TICKET: &str = r#"{"ticket":"v1.cGF5bG9hZA.c2ln"}"#;

    fn live_sessions() -> SessionManager {
        let mut sessions = SessionManager::new();
        sessions.create_session(CLIENT_MAC, 100 * 1024 * 1024, "bytes", 3600);
        sessions
    }

    async fn body_of(response: Response, status: StatusCode) -> String {
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["content-type"], "application/json");
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn ticket_refuses_an_unidentifiable_client() {
        let response = ticket_answer(&SessionManager::new(), None);
        assert_eq!(
            body_of(response, StatusCode::BAD_REQUEST).await,
            r#"{"status":0,"error":"We could not identify your device on the network. Reconnect to the TollGate Wi-Fi and try again.","code":"device-unresolved"}"#
        );
    }

    #[tokio::test]
    async fn ticket_without_a_session_is_not_found() {
        let response = ticket_answer(&SessionManager::new(), Some(CLIENT_MAC));
        assert_eq!(
            body_of(response, StatusCode::NOT_FOUND).await,
            r#"{"status":0,"error":"no session to issue a ticket for","code":"no-session"}"#
        );
    }

    #[tokio::test]
    async fn ticket_for_a_spent_or_expired_session_is_not_found() {
        let mut spent = live_sessions();
        spent.update_usage(CLIENT_MAC, 100 * 1024 * 1024);
        let body = body_of(
            ticket_answer(&spent, Some(CLIENT_MAC)),
            StatusCode::NOT_FOUND,
        )
        .await;
        assert!(body.contains("\"no-session\""), "{body}");

        let mut expired = SessionManager::new();
        expired.create_session(CLIENT_MAC, 100 * 1024 * 1024, "bytes", 0);
        let body = body_of(
            ticket_answer(&expired, Some(CLIENT_MAC)),
            StatusCode::NOT_FOUND,
        )
        .await;
        assert!(body.contains("\"no-session\""), "{body}");
    }

    #[tokio::test]
    async fn ticket_for_a_live_session_cannot_be_issued() {
        let response = ticket_answer(&live_sessions(), Some(CLIENT_MAC));
        assert_eq!(
            body_of(response, StatusCode::INTERNAL_SERVER_ERROR).await,
            r#"{"status":0,"error":"could not issue a session ticket","code":"ticket-unavailable"}"#
        );
    }

    #[tokio::test]
    async fn ticket_is_answered_for_the_socket_client_only() {
        // Another device's live session gives the caller no ticket.
        let mut sessions = SessionManager::new();
        sessions.create_session("02:11:22:33:44:66", 100 * 1024 * 1024, "bytes", 3600);
        let body = body_of(
            ticket_answer(&sessions, Some(CLIENT_MAC)),
            StatusCode::NOT_FOUND,
        )
        .await;
        assert!(body.contains("\"no-session\""), "{body}");
    }

    #[tokio::test]
    async fn rebind_refuses_an_unidentifiable_client_before_reading_the_ticket() {
        let response = rebind_answer(None, A_TICKET.as_bytes());
        assert_eq!(
            body_of(response, StatusCode::BAD_REQUEST).await,
            r#"{"status":0,"error":"We could not identify your device on the network. Reconnect to the TollGate Wi-Fi and try again.","code":"device-unresolved"}"#
        );
    }

    #[tokio::test]
    async fn rebind_without_a_usable_ticket_is_an_invalid_request() {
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
            let response = rebind_answer(Some(CLIENT_MAC), body.as_bytes());
            assert_eq!(
                body_of(response, StatusCode::BAD_REQUEST).await,
                r#"{"status":0,"error":"a session ticket is required","code":"invalid-request"}"#,
                "body {body:?}"
            );
        }
    }

    #[tokio::test]
    async fn rebind_refuses_every_ticket_this_process_cannot_know() {
        for ticket in [
            "v1.cGF5bG9hZA.c2ln",
            "not-a-ticket",
            "v1..",
            "  v1.cGF5bG9hZA.c2ln  ",
        ] {
            let body = format!(r#"{{"ticket":"{ticket}"}}"#);
            let response = rebind_answer(Some(CLIENT_MAC), body.as_bytes());
            assert_eq!(
                body_of(response, StatusCode::FORBIDDEN).await,
                r#"{"status":0,"error":"this session ticket is not valid; request a new one","code":"ticket-invalid"}"#,
                "ticket {ticket:?}"
            );
        }

        // Leading whitespace does not hide the object.
        let response = rebind_answer(
            Some(CLIENT_MAC),
            b" \n\t{\"ticket\":\"v1.cGF5bG9hZA.c2ln\"}",
        );
        let answer = body_of(response, StatusCode::FORBIDDEN).await;
        assert!(answer.contains("\"ticket-invalid\""), "{answer}");
    }

    #[tokio::test]
    async fn rebind_reads_the_first_json_value_and_ignores_other_fields() {
        let request =
            r#"{"mac":"02:11:22:33:44:66","ticket":" v1.cGF5bG9hZA.c2ln "} and trailing text"#;
        let answer = body_of(
            rebind_answer(Some(CLIENT_MAC), request.as_bytes()),
            StatusCode::FORBIDDEN,
        )
        .await;
        assert!(answer.contains("\"ticket-invalid\""), "{answer}");
    }

    #[tokio::test]
    async fn rebind_reads_at_most_the_first_8_kib() {
        // The object closes inside the limit and a long tail follows it: only
        // the first value is read.
        let tailed = format!(
            r#"{{"ticket":"v1.cGF5bG9hZA.c2ln"}}{} trailing text"#,
            " ".repeat(9000)
        );
        let answer = body_of(
            rebind_answer(Some(CLIENT_MAC), tailed.as_bytes()),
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
            rebind_answer(Some(CLIENT_MAC), beyond.as_bytes()),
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
}
