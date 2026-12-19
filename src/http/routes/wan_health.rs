//! GET /wan-health — the upstream Wi-Fi health snapshot and the portal toast.
//!
//! Port of Go `src/wan_health_handler.go` at `0ebff6ff`: `handleWANHealth`
//! (:25), `writeWANHealthJSON` (:68) and `wanHealthPath` (:14). Deliberately
//! not gated on the wallet: the snapshot is useful while the mint is still
//! loading, and it carries no money or secret data.

use crate::wan_health::{self, WanHealthRedacted, WanHealthToast};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Go `defaultWANHealthPath`.
pub const DEFAULT_WAN_HEALTH_PATH: &str = "/etc/tollgate/wan-health.json";

/// Where the collector's snapshot is read from (Go `wanHealthPath`):
/// `TOLLGATE_WAN_HEALTH_PATH` when set and non-empty, else the default.
pub fn wan_health_path() -> PathBuf {
    std::env::var_os("TOLLGATE_WAN_HEALTH_PATH")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_WAN_HEALTH_PATH))
}

/// The healthy answers. Go writes a `map[string]any`, whose keys
/// `encoding/json` emits in sorted order; both bodies follow it.
#[derive(serde::Serialize)]
struct Health<'a> {
    data: Option<&'a WanHealthRedacted>,
    message: &'static str,
    success: bool,
    timestamp: String,
    toast: Option<&'a WanHealthToast>,
}

/// The refusals: no `data`, `message` or `toast` key at all.
#[derive(serde::Serialize)]
struct Failure<'a> {
    error: &'a str,
    success: bool,
    timestamp: String,
}

pub async fn handle_wan_health(method: Method) -> Response {
    if method != Method::GET {
        return write_json(
            StatusCode::METHOD_NOT_ALLOWED,
            &Failure {
                error: "method not allowed",
                success: false,
                timestamp: utc_timestamp(),
            },
        );
    }

    let path = wan_health_path();
    let status = match wan_health::load(&path) {
        Ok(status) => status,
        Err(err) if err.is_not_exist() => {
            return write_json(
                StatusCode::OK,
                &Health {
                    data: None,
                    message: "no wan-health data yet",
                    success: true,
                    timestamp: utc_timestamp(),
                    toast: None,
                },
            );
        }
        Err(err) => {
            return write_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &Failure {
                    error: &err.to_string(),
                    success: false,
                    timestamp: utc_timestamp(),
                },
            );
        }
    };

    let data = status.redacted();
    let hint = status.toast();
    write_json(
        StatusCode::OK,
        &Health {
            data: Some(&data),
            message: "wan health",
            success: true,
            timestamp: utc_timestamp(),
            toast: hint.active.then_some(&hint),
        },
    )
}

/// Go `writeWANHealthJSON`.
fn write_json(status: StatusCode, body: &impl serde::Serialize) -> Response {
    (
        status,
        [("content-type", "application/json")],
        serde_json::to_string(body).unwrap_or_default(),
    )
        .into_response()
}

/// `time.Now().UTC()` as Go's `encoding/json` writes it: RFC 3339 with
/// nanosecond precision, trailing zeros dropped.
fn utc_timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    rfc3339_utc(now.as_secs() as i64, now.subsec_nanos())
}

fn rfc3339_utc(unix_secs: i64, nanos: u32) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let mut stamp = format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        secs_of_day / 3600,
        secs_of_day % 3600 / 60,
        secs_of_day % 60,
    );
    if nanos != 0 {
        let nanos = format!("{nanos:09}");
        stamp.push('.');
        stamp.push_str(nanos.trim_end_matches('0'));
    }
    stamp.push('Z');
    stamp
}

/// Days since 1970-01-01 to a civil date (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + 400 * era;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { y + 1 } else { y }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// `TOLLGATE_WAN_HEALTH_PATH` is process-global: set it for one test and
    /// put back what was there.
    struct PathGuard(Option<std::ffi::OsString>);

    impl PathGuard {
        fn set(path: &Path) -> Self {
            let guard = PathGuard(std::env::var_os("TOLLGATE_WAN_HEALTH_PATH"));
            std::env::set_var("TOLLGATE_WAN_HEALTH_PATH", path);
            guard
        }
    }

    impl Drop for PathGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(previous) => std::env::set_var("TOLLGATE_WAN_HEALTH_PATH", previous),
                None => std::env::remove_var("TOLLGATE_WAN_HEALTH_PATH"),
            }
        }
    }

    fn fixture(body: &str) -> (tempfile::TempDir, PathGuard) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wan-health.json");
        std::fs::write(&path, body).unwrap();
        let guard = PathGuard::set(&path);
        (dir, guard)
    }

    async fn body_of(response: Response) -> serde_json::Value {
        assert_eq!(
            response.headers()["content-type"],
            "application/json",
            "every wan-health answer is JSON"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// The fixture of Go's `TestHandleWANHealthReturnsSnapshotAndToast`.
    const SNAPSHOT: &str = r#"{
        "ts": "2026-10-30T12:45:23Z",
        "ssid": "StarGate",
        "channel": 100,
        "dfs": true,
        "csa_count_1h": 2,
        "carrier_loss_1h": 2,
        "signal": -72,
        "tx_bitrate": 6,
        "recommend_ethernet": true
    }"#;

    #[tokio::test]
    #[serial_test::serial]
    async fn returns_snapshot_and_toast() {
        let (_dir, _guard) = fixture(SNAPSHOT);

        let response = handle_wan_health(Method::GET).await;

        assert_eq!(response.status(), StatusCode::OK);
        let body = body_of(response).await;
        assert_eq!(body["success"], true);
        assert_eq!(body["message"], "wan health");
        assert_eq!(
            body.as_object().map(|o| o.len()),
            Some(5),
            "data, message, success, timestamp and toast: {body}"
        );
        assert_eq!(body["data"]["channel"], 100);
        assert_eq!(body["data"]["recommend_ethernet"], true);
        assert!(
            body["data"].get("ssid").is_none(),
            "the upstream SSID stays out of the public response: {body}"
        );
        let toast = body["toast"]
            .as_object()
            .unwrap_or_else(|| panic!("toast missing: {body}"));
        let message = toast["message"].as_str().unwrap();
        assert!(
            message.contains("switched channels 2 time(s)"),
            "unexpected toast message: {message:?}"
        );
        assert!(message.to_lowercase().contains("ethernet"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn timestamp_is_utc_rfc3339() {
        let (_dir, _guard) = fixture(SNAPSHOT);

        let body = body_of(handle_wan_health(Method::GET).await).await;

        let timestamp = body["timestamp"].as_str().unwrap();
        let bytes = timestamp.as_bytes();
        assert_eq!(&bytes[4..5], b"-", "four-digit year: {timestamp}");
        assert_eq!(&bytes[10..11], b"T", "{timestamp}");
        assert!(
            matches!(bytes[19], b'Z' | b'.'),
            "seconds, then Z or a fraction: {timestamp}"
        );
        assert!(timestamp.ends_with('Z'), "{timestamp}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn missing_file_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = PathGuard::set(&dir.path().join("missing.json"));

        let response = handle_wan_health(Method::GET).await;

        assert_eq!(response.status(), StatusCode::OK);
        let body = body_of(response).await;
        assert_eq!(body["success"], true);
        assert_eq!(body["message"], "no wan-health data yet");
        assert!(body["data"].is_null(), "data = {}, want null", body["data"]);
        assert!(
            body["toast"].is_null(),
            "toast = {}, want null",
            body["toast"]
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn invalid_json_is_a_server_error() {
        let (_dir, _guard) = fixture("{");

        let response = handle_wan_health(Method::GET).await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = body_of(response).await;
        assert_eq!(body["success"], false);
        assert!(
            body["error"].as_str().unwrap().starts_with("parse "),
            "the parse error names the file: {body}"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn unreadable_file_is_a_server_error() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = PathGuard::set(dir.path());

        let response = handle_wan_health(Method::GET).await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = body_of(response).await;
        assert_eq!(body["success"], false);
        assert!(
            body["error"].as_str().unwrap().starts_with("open "),
            "a read error is not an absent snapshot: {body}"
        );
    }

    #[tokio::test]
    async fn rejects_post() {
        let response = handle_wan_health(Method::POST).await;

        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        let body = body_of(response).await;
        assert_eq!(body["success"], false);
        assert_eq!(body["error"], "method not allowed");
        assert_eq!(
            body.as_object().map(|o| o.len()),
            Some(3),
            "error, success and timestamp only: {body}"
        );
    }

    #[tokio::test]
    async fn rejects_every_method_but_get() {
        for method in ["PUT", "PATCH", "DELETE", "HEAD"] {
            let response = handle_wan_health(Method::from_bytes(method.as_bytes()).unwrap()).await;
            assert_eq!(
                response.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{method}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn path_prefers_the_environment_override() {
        let _guard = PathGuard::set(Path::new("/tmp/wan-health-fixture.json"));
        assert_eq!(
            wan_health_path(),
            PathBuf::from("/tmp/wan-health-fixture.json")
        );
    }

    #[test]
    #[serial_test::serial]
    fn empty_override_falls_back_to_the_default() {
        let _guard = PathGuard::set(Path::new(""));
        assert_eq!(wan_health_path(), PathBuf::from(DEFAULT_WAN_HEALTH_PATH));
    }

    #[test]
    fn rfc3339_matches_go_for_known_instants() {
        assert_eq!(rfc3339_utc(0, 0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(-1, 0), "1969-12-31T23:59:59Z");
        assert_eq!(rfc3339_utc(86400, 0), "1970-01-02T00:00:00Z");
        assert_eq!(rfc3339_utc(951_782_400, 0), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339_utc(1_709_164_800, 0), "2024-02-29T00:00:00Z");
        assert_eq!(rfc3339_utc(1_793_000_000, 0), "2026-10-26T07:33:20Z");
        assert_eq!(rfc3339_utc(0, 123_000_000), "1970-01-01T00:00:00.123Z");
        assert_eq!(rfc3339_utc(0, 100_000_000), "1970-01-01T00:00:00.1Z");
        assert_eq!(rfc3339_utc(0, 1), "1970-01-01T00:00:00.000000001Z");
        assert_eq!(
            rfc3339_utc(1_793_000_000, 999_999_999),
            "2026-10-26T07:33:20.999999999Z"
        );
    }
}
