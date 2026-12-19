//! Upstream Wi-Fi health snapshot — port of Go's `src/wan_health/wan_health.go`
//! at `0ebff6ff` (`Status`, `Redacted`, `Toast`, `IsDFSChannel`, `Load`).
//!
//! The snapshot (`/etc/tollgate/wan-health.json` by default) is produced by
//! an external collector; the module only reads it, normalises it and turns
//! it into a portal-facing status plus an optional toast. The public wire
//! shape never carries the upstream SSID.

use std::io;
use std::path::{Path, PathBuf};

/// On-disk contract (Go `wan_health.Status`).
///
/// A missing key and a JSON `null` both leave the zero value in place, as
/// Go's decoder does; any other type mismatch is a parse error.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
pub struct WanHealthStatus {
    #[serde(default, deserialize_with = "null_is_zero")]
    pub ts: String,
    /// Upstream network name: read so that a malformed value fails as it does
    /// in Go, and kept out of the public shape by [`WanHealthStatus::redacted`].
    #[serde(default, deserialize_with = "null_is_zero")]
    pub ssid: String,
    #[serde(default, deserialize_with = "null_is_zero")]
    pub channel: i64,
    #[serde(default, deserialize_with = "null_is_zero")]
    pub dfs: bool,
    #[serde(default, deserialize_with = "null_is_zero")]
    pub csa_count_1h: i64,
    #[serde(default, deserialize_with = "null_is_zero")]
    pub last_csa: String,
    #[serde(default, deserialize_with = "null_is_zero")]
    pub carrier_loss_1h: i64,
    #[serde(default, deserialize_with = "null_is_zero")]
    pub signal: i64,
    #[serde(default, deserialize_with = "null_is_zero")]
    pub tx_bitrate: f64,
    #[serde(default, deserialize_with = "null_is_zero")]
    pub recommend_ethernet: bool,
    #[serde(default, deserialize_with = "null_is_zero")]
    pub reason: String,
}

/// Public wire shape of the snapshot (Go `wan_health.Redacted`): everything
/// but the upstream SSID, which stays private to the router.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct WanHealthRedacted {
    pub ts: String,
    pub channel: i64,
    pub dfs: bool,
    pub csa_count_1h: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub last_csa: String,
    pub carrier_loss_1h: i64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub signal: i64,
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub tx_bitrate: f64,
    pub recommend_ethernet: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// The portal hint (Go `wan_health.Toast`). `active == false` means the portal
/// shows nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct WanHealthToast {
    pub active: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub level: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub snooze_seconds: i64,
}

fn null_is_zero<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de> + Default,
{
    Ok(<Option<T> as serde::Deserialize>::deserialize(deserializer)?.unwrap_or_default())
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

fn is_zero_f64(value: &f64) -> bool {
    *value == 0.0
}

/// Whether a 5 GHz channel requires DFS: the common ETSI/FCC bands 52-64 and
/// 100-144 (Go `IsDFSChannel`).
pub fn is_dfs_channel(channel: i64) -> bool {
    (52..=64).contains(&channel) || (100..=144).contains(&channel)
}

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error("open {0}: {1}")]
    Read(PathBuf, io::Error),
    #[error("parse {0}: {1}")]
    Parse(PathBuf, serde_json::Error),
}

impl LoadError {
    /// Go's `os.IsNotExist`: the collector has not written a snapshot yet,
    /// which the route reports as an empty status rather than an error. Go
    /// answers true for a missing file alone; a path under a file ("not a
    /// directory") is a read error there, and so it is here.
    pub fn is_not_exist(&self) -> bool {
        match self {
            LoadError::Read(_, e) => e.kind() == io::ErrorKind::NotFound,
            LoadError::Parse(_, _) => false,
        }
    }
}

/// Read and normalise a `wan-health.json` snapshot (Go `Load`).
///
/// File I/O is synchronous: the snapshot is a few hundred bytes and the read
/// is sub-millisecond, like the resolver's reads in `mac_resolver`.
pub fn load(path: &Path) -> Result<WanHealthStatus, LoadError> {
    let data = std::fs::read(path).map_err(|e| LoadError::Read(path.to_path_buf(), e))?;
    let mut status = match read_status(&data) {
        Ok(status) => status,
        Err(e) => return Err(LoadError::Parse(path.to_path_buf(), e)),
    };
    if !status.dfs && is_dfs_channel(status.channel) {
        status.dfs = true;
    }
    if status.dfs || status.csa_count_1h > 0 || status.carrier_loss_1h > 0 {
        status.recommend_ethernet = true;
    }
    Ok(status)
}

/// Go's `json.Unmarshal` into the `Status` struct: an object is decoded, a
/// document of just `null` leaves the zero value, and anything else is an
/// error — a sequence included, which serde would otherwise fill from.
fn read_status(data: &[u8]) -> Result<WanHealthStatus, serde_json::Error> {
    let trimmed: Vec<u8> = data
        .iter()
        .copied()
        .filter(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
        .collect();
    match trimmed.first() {
        Some(b'{') => serde_json::from_slice(data),
        Some(b'n') if trimmed == b"null" => Ok(WanHealthStatus::default()),
        _ => Err(<serde_json::Error as serde::de::Error>::custom(
            "not a wan-health object",
        )),
    }
}

impl WanHealthStatus {
    /// The public wire shape (no upstream SSID).
    pub fn redacted(&self) -> WanHealthRedacted {
        WanHealthRedacted {
            ts: self.ts.clone(),
            channel: self.channel,
            dfs: self.dfs,
            csa_count_1h: self.csa_count_1h,
            last_csa: self.last_csa.clone(),
            carrier_loss_1h: self.carrier_loss_1h,
            signal: self.signal,
            tx_bitrate: self.tx_bitrate,
            recommend_ethernet: self.recommend_ethernet,
            reason: self.reason.clone(),
        }
    }

    /// The portal hint for this snapshot (Go `Status.Toast`).
    pub fn toast(&self) -> WanHealthToast {
        if !self.dfs && self.csa_count_1h == 0 && self.carrier_loss_1h == 0 {
            return WanHealthToast::default();
        }
        let mut message = if self.dfs {
            format!(
                "Upstream Wi-Fi is on a DFS channel and switched channels {} time(s) in the last hour. Ethernet would be more reliable.",
                self.csa_count_1h
            )
        } else if self.csa_count_1h > 0 {
            format!(
                "Upstream Wi-Fi switched channels {} time(s) in the last hour. Ethernet would be more reliable.",
                self.csa_count_1h
            )
        } else if self.carrier_loss_1h > 0 {
            format!(
                "Upstream Wi-Fi dropped {} time(s) in the last hour. Ethernet would be more reliable.",
                self.carrier_loss_1h
            )
        } else {
            String::new()
        };
        if !self.reason.is_empty() {
            message.push_str(" (");
            message.push_str(&self.reason);
            message.push(')');
        }
        WanHealthToast {
            active: true,
            level: "warning".to_string(),
            title: "Upstream Wi-Fi instability".to_string(),
            message,
            snooze_seconds: 3600,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_fixture(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("wan-health.json");
        std::fs::write(&path, body).unwrap();
        path
    }

    /// The fixture of Go's `TestLoadNormalisesDFSAndRecommendation` and
    /// `TestHandleWANHealthReturnsSnapshotAndToast`.
    fn snapshot() -> &'static str {
        r#"{
            "ts": "2026-10-30T12:45:23Z",
            "ssid": "StarGate",
            "channel": 100,
            "dfs": false,
            "csa_count_1h": 2,
            "carrier_loss_1h": 2,
            "signal": -72,
            "tx_bitrate": 6
        }"#
    }

    #[test]
    fn is_dfs_channel_covers_the_etsi_fcc_bands() {
        let cases = [
            (1, false),
            (6, false),
            (11, false),
            (36, false),
            (48, false),
            (149, false),
            (165, false),
            (52, true),
            (64, true),
            (100, true),
            (144, true),
        ];
        for (channel, want) in cases {
            assert_eq!(is_dfs_channel(channel), want, "channel {channel}");
        }
    }

    #[test]
    fn load_normalises_dfs_and_recommendation() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_fixture(dir.path(), snapshot());

        let status = load(&path).unwrap();

        assert!(status.dfs, "channel 100 must be normalised to DFS=true");
        assert!(status.recommend_ethernet, "DFS/CSA must recommend Ethernet");
        assert_eq!(status.ssid, "StarGate");
        let toast = status.toast();
        assert!(toast.active);
        assert_eq!(toast.level, "warning");
        assert_eq!(toast.snooze_seconds, 3600);
        assert!(
            toast.message.contains("switched channels 2 time(s)"),
            "unexpected message: {:?}",
            toast.message
        );
        assert!(toast.message.to_lowercase().contains("ethernet"));
    }

    #[test]
    fn load_keeps_the_collector_flags_when_nothing_normalises() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_fixture(
            dir.path(),
            r#"{"ts":"t","ssid":"s","channel":36,"dfs":false,"recommend_ethernet":false,"tx_bitrate":6.5,"last_csa":"x"}"#,
        );

        let status = load(&path).unwrap();

        assert_eq!(
            status,
            WanHealthStatus {
                ts: "t".to_string(),
                ssid: "s".to_string(),
                channel: 36,
                tx_bitrate: 6.5,
                last_csa: "x".to_string(),
                ..Default::default()
            }
        );
        assert!(!status.toast().active);
    }

    #[test]
    fn healthy_link_has_no_toast() {
        let status = WanHealthStatus {
            channel: 36,
            ..Default::default()
        };
        assert!(!status.toast().active, "healthy link must not toast");
        assert_eq!(status.toast(), WanHealthToast::default());
    }

    #[test]
    fn toast_names_the_first_matching_cause() {
        let cases = [
            (
                WanHealthStatus {
                    dfs: true,
                    csa_count_1h: 2,
                    carrier_loss_1h: 9,
                    ..Default::default()
                },
                "Upstream Wi-Fi is on a DFS channel and switched channels 2 time(s) in the last hour. Ethernet would be more reliable.",
            ),
            (
                WanHealthStatus {
                    csa_count_1h: 3,
                    carrier_loss_1h: 9,
                    ..Default::default()
                },
                "Upstream Wi-Fi switched channels 3 time(s) in the last hour. Ethernet would be more reliable.",
            ),
            (
                WanHealthStatus {
                    carrier_loss_1h: 3,
                    ..Default::default()
                },
                "Upstream Wi-Fi dropped 3 time(s) in the last hour. Ethernet would be more reliable.",
            ),
        ];
        for (status, want) in cases {
            let toast = status.toast();
            assert!(toast.active);
            assert_eq!(toast.message, want);
        }
    }

    #[test]
    fn toast_appends_the_collector_reason() {
        let status = WanHealthStatus {
            carrier_loss_1h: 3,
            reason: "router rebooted".to_string(),
            ..Default::default()
        };
        assert_eq!(
            status.toast().message,
            "Upstream Wi-Fi dropped 3 time(s) in the last hour. Ethernet would be more reliable. (router rebooted)"
        );
    }

    #[test]
    fn load_missing_file_is_not_exist() {
        let dir = tempfile::tempdir().unwrap();
        let err = load(&dir.path().join("missing.json")).unwrap_err();
        assert!(err.is_not_exist(), "expected IsNotExist, got {err}");
    }

    #[test]
    fn load_a_path_under_a_file_is_a_read_error_as_in_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_fixture(dir.path(), "{}");
        // ENOTDIR. Go's os.IsNotExist is false for it (checked with Go 1.22:
        // "not a directory"), so an unplaceable path is a read error, and
        // the route answers 500, not "no data yet".
        let err = load(&path.join("child.json")).unwrap_err();
        assert!(!err.is_not_exist(), "expected a read error, got {err}");
        assert!(
            err.to_string().starts_with("open "),
            "read errors name the open, got {err}"
        );
    }

    #[test]
    fn load_unreadable_path_is_an_error_not_an_absent_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let err = load(dir.path()).unwrap_err();
        assert!(!err.is_not_exist(), "a directory is a read error");
        assert!(
            err.to_string().starts_with("open "),
            "read errors name the open, got {err}"
        );
    }

    #[test]
    fn load_invalid_json_is_a_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_fixture(dir.path(), "{");
        let err = load(&path).unwrap_err();
        assert!(!err.is_not_exist());
        assert!(
            err.to_string()
                .starts_with(&format!("parse {}:", path.display())),
            "got {err}"
        );
    }

    #[test]
    fn missing_and_null_fields_read_as_zero() {
        for body in ["{}", "null", r#"{"channel":null,"dfs":null,"ssid":null}"#] {
            let dir = tempfile::tempdir().unwrap();
            let path = write_fixture(dir.path(), body);
            let status = load(&path).unwrap();
            assert_eq!(status, WanHealthStatus::default(), "body {body:?}");
        }
    }

    #[test]
    fn wrong_field_type_is_a_parse_error() {
        for body in [
            r#"{"channel":"36"}"#,
            r#"{"channel":36.5}"#,
            r#"{"dfs":"true"}"#,
            r#"{"ssid":7}"#,
            "[]",
            "true",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = write_fixture(dir.path(), body);
            let err = load(&path).unwrap_err();
            assert!(matches!(err, LoadError::Parse(_, _)), "body {body:?}");
        }
    }

    #[test]
    fn redacted_wire_shape_drops_the_ssid_and_empty_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_fixture(dir.path(), snapshot());
        let status = load(&path).unwrap();

        assert_eq!(
            serde_json::to_string(&status.redacted()).unwrap(),
            r#"{"ts":"2026-10-30T12:45:23Z","channel":100,"dfs":true,"csa_count_1h":2,"carrier_loss_1h":2,"signal":-72,"tx_bitrate":6.0,"recommend_ethernet":true}"#
        );
        assert_eq!(
            serde_json::to_string(&status.toast()).unwrap(),
            r#"{"active":true,"level":"warning","title":"Upstream Wi-Fi instability","message":"Upstream Wi-Fi is on a DFS channel and switched channels 2 time(s) in the last hour. Ethernet would be more reliable.","snooze_seconds":3600}"#
        );
    }

    #[test]
    fn zero_signal_bitrate_and_empty_strings_are_omitted() {
        let status = WanHealthStatus {
            ts: "t".to_string(),
            channel: 6,
            tx_bitrate: 12.5,
            last_csa: "00:01".to_string(),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&status.redacted()).unwrap(),
            r#"{"ts":"t","channel":6,"dfs":false,"csa_count_1h":0,"last_csa":"00:01","carrier_loss_1h":0,"tx_bitrate":12.5,"recommend_ethernet":false}"#
        );
        assert_eq!(
            serde_json::to_string(&status.toast()).unwrap(),
            r#"{"active":false}"#
        );
    }
}
