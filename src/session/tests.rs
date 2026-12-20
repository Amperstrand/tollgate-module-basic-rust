//! Tests for CustomerSession and SessionManager.

use super::*;

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[test]
fn create_session_stores_and_returns_clone() {
    let mut mgr = SessionManager::new();
    let s = mgr.create_session("aa:bb:cc:dd:ee:ff", 1_000_000, "bytes", 3600);
    assert_eq!(s.mac, "aa:bb:cc:dd:ee:ff");
    assert_eq!(s.allotment, 1_000_000);
    assert_eq!(s.used, 0);
    assert_eq!(s.metric, "bytes");
    assert_eq!(s.expiry, s.granted_at + 3600);
    // Stored in map
    let got = mgr
        .get_session("aa:bb:cc:dd:ee:ff")
        .expect("session exists");
    assert_eq!(got.allotment, 1_000_000);
}

#[test]
fn get_session_returns_none_for_unknown_mac() {
    let mgr = SessionManager::new();
    assert!(mgr.get_session("00:00:00:00:00:00").is_none());
}

#[test]
fn is_active_true_for_fresh_session() {
    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:dd:ee:ff", 1_000_000, "bytes", 3600);
    assert!(mgr.is_active("aa:bb:cc:dd:ee:ff"));
}

#[test]
fn is_active_false_when_expired() {
    let mut mgr = SessionManager::new();
    // Duration of 0 means it expires immediately
    let s = mgr.create_session("aa:bb:cc:dd:ee:ff", 1_000_000, "bytes", 0);
    // Force expiry into the past
    {
        let stored = mgr.sessions.get_mut("aa:bb:cc:dd:ee:ff").unwrap();
        stored.expiry = now() - 1;
    }
    let _ = s;
    assert!(!mgr.is_active("aa:bb:cc:dd:ee:ff"));
}

#[test]
fn is_active_false_when_usage_exceeds_allotment() {
    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:dd:ee:ff", 1000, "bytes", 3600);
    {
        let stored = mgr.sessions.get_mut("aa:bb:cc:dd:ee:ff").unwrap();
        stored.used = 1001;
    }
    assert!(!mgr.is_active("aa:bb:cc:dd:ee:ff"));
}

#[test]
fn revoke_session_removes_from_map() {
    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:dd:ee:ff", 1000, "bytes", 3600);
    assert!(mgr.get_session("aa:bb:cc:dd:ee:ff").is_some());
    mgr.revoke_session("aa:bb:cc:dd:ee:ff");
    assert!(mgr.get_session("aa:bb:cc:dd:ee:ff").is_none());
}

#[test]
fn revoke_unknown_mac_is_noop() {
    let mut mgr = SessionManager::new();
    mgr.revoke_session("00:00:00:00:00:00"); // should not panic
}

#[test]
fn cleanup_expired_removes_only_expired() {
    let mut mgr = SessionManager::new();
    // Session 1: expires now (duration 0)
    mgr.create_session("aa:bb:cc:dd:ee:f0", 1000, "bytes", 0);
    // Force expiry to past
    {
        let s = mgr.sessions.get_mut("aa:bb:cc:dd:ee:f0").unwrap();
        s.expiry = now() - 10;
    }
    // Session 2: valid for 1 hour
    mgr.create_session("aa:bb:cc:dd:ee:f1", 1000, "bytes", 3600);

    let removed = mgr.cleanup_expired();
    assert_eq!(removed, 1);
    assert!(mgr.get_session("aa:bb:cc:dd:ee:f0").is_none());
    assert!(mgr.get_session("aa:bb:cc:dd:ee:f1").is_some());
}

#[test]
fn create_session_overwrites_existing() {
    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:dd:ee:ff", 1000, "bytes", 3600);
    mgr.create_session("aa:bb:cc:dd:ee:ff", 5000, "time", 7200);
    let s = mgr.get_session("aa:bb:cc:dd:ee:ff").unwrap();
    assert_eq!(s.allotment, 5000);
    assert_eq!(s.metric, "time");
}

#[test]
fn test_add_allotment_creates_new_session() {
    let mut mgr = SessionManager::new();
    let extended = mgr.add_allotment("aa:bb:cc:dd:ee:ff", "bytes", 1000, 3600, None);
    assert!(!extended, "should return false for newly created session");
    let s = mgr
        .get_session("aa:bb:cc:dd:ee:ff")
        .expect("session exists");
    assert_eq!(s.allotment, 1000);
    assert_eq!(s.metric, "bytes");
    assert_eq!(s.used, 0);
}

#[test]
fn test_add_allotment_extends_existing_session() {
    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:dd:ee:ff", 1000, "bytes", 3600);
    let extended = mgr.add_allotment("aa:bb:cc:dd:ee:ff", "bytes", 500, 3600, None);
    assert!(extended, "should return true for extended session");
    let s = mgr.get_session("aa:bb:cc:dd:ee:ff").unwrap();
    assert_eq!(s.allotment, 1500, "allotment should be 1000 + 500");
}

#[test]
fn test_add_allotment_preserves_used() {
    // Go AddAllotment parity: the consumed counter is NOT reset on
    // extension — resetting it would refund already-consumed bytes for
    // free on the bytes metric.
    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:dd:ee:ff", 1000, "bytes", 3600);
    mgr.update_usage("aa:bb:cc:dd:ee:ff", 500);
    let extended = mgr.add_allotment("aa:bb:cc:dd:ee:ff", "bytes", 500, 3600, None);
    assert!(extended);
    let s = mgr.get_session("aa:bb:cc:dd:ee:ff").unwrap();
    assert_eq!(
        s.used, 500,
        "used must be preserved on extension (Go parity)"
    );
    assert_eq!(s.allotment, 1500);
}

#[test]
fn test_rollback_session_restores_snapshot() {
    let mut mgr = SessionManager::new();
    let original = mgr.create_session("aa:bb:cc:dd:ee:ff", 1000, "bytes", 3600);
    let snapshot = mgr.snapshot_session("aa:bb:cc:dd:ee:ff");
    mgr.add_allotment("aa:bb:cc:dd:ee:ff", "bytes", 500, 3600, None);
    let changed = mgr.instance_of("aa:bb:cc:dd:ee:ff");
    mgr.rollback_session("aa:bb:cc:dd:ee:ff", changed, snapshot);
    let s = mgr.get_session("aa:bb:cc:dd:ee:ff").unwrap();
    assert_eq!(
        s.allotment, original.allotment,
        "rollback restores allotment"
    );

    let snapshot2 = mgr.snapshot_session("aa:bb:cc:dd:ee:ff");
    let changed = mgr.instance_of("aa:bb:cc:dd:ee:ff");
    mgr.rollback_session("aa:bb:cc:dd:ee:ff", changed, None);
    assert!(mgr.get_session("aa:bb:cc:dd:ee:ff").is_none());
    let _ = snapshot2;
}

#[test]
fn test_save_and_load_roundtrip() {
    let tmp = tempfile::tempdir().expect("failed to create temp dir");

    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:dd:ee:01", 1_000_000, "bytes", 3600);
    mgr.create_session("aa:bb:cc:dd:ee:02", 2_000_000, "time", 7200);
    mgr.create_session("aa:bb:cc:dd:ee:03", 3_000_000, "bytes", 1800);
    mgr.update_usage("aa:bb:cc:dd:ee:01", 500_000);

    mgr.save_to_disk(tmp.path()).expect("save should succeed");

    let loaded = SessionManager::load_from_disk(tmp.path());

    assert_eq!(loaded.sessions.len(), 3);
    let s1 = loaded.get_session("aa:bb:cc:dd:ee:01").unwrap();
    assert_eq!(s1.allotment, 1_000_000);
    assert_eq!(s1.used, 500_000);
    assert_eq!(s1.metric, "bytes");
    let s2 = loaded.get_session("aa:bb:cc:dd:ee:02").unwrap();
    assert_eq!(s2.allotment, 2_000_000);
    assert_eq!(s2.metric, "time");
    let s3 = loaded.get_session("aa:bb:cc:dd:ee:03").unwrap();
    assert_eq!(s3.allotment, 3_000_000);
}

#[test]
fn test_load_missing_file_returns_empty() {
    let tmp = tempfile::tempdir().expect("failed to create temp dir");
    let loaded = SessionManager::load_from_disk(tmp.path());
    assert_eq!(loaded.sessions.len(), 0);
}

#[test]
fn test_load_corrupt_json_returns_empty() {
    let tmp = tempfile::tempdir().expect("failed to create temp dir");
    let path = tmp.path().join("sessions.json");
    std::fs::write(&path, "this is not valid json {{{{").expect("write failed");

    let loaded = SessionManager::load_from_disk(tmp.path());
    assert_eq!(loaded.sessions.len(), 0);
}

#[test]
fn test_save_filters_expired_sessions() {
    let tmp = tempfile::tempdir().expect("failed to create temp dir");

    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:dd:ee:01", 1_000_000, "bytes", 3600);
    mgr.create_session("aa:bb:cc:dd:ee:02", 2_000_000, "bytes", 3600);
    {
        let s = mgr.sessions.get_mut("aa:bb:cc:dd:ee:02").unwrap();
        s.expiry = now() - 10;
    }

    mgr.save_to_disk(tmp.path()).expect("save should succeed");

    let loaded = SessionManager::load_from_disk(tmp.path());
    assert_eq!(loaded.sessions.len(), 1);
    assert!(loaded.get_session("aa:bb:cc:dd:ee:01").is_some());
    assert!(loaded.get_session("aa:bb:cc:dd:ee:02").is_none());
}

#[test]
fn is_active_false_when_used_equals_allotment() {
    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:dd:ee:ff", 1000, "bytes", 3600);
    mgr.update_usage("aa:bb:cc:dd:ee:ff", 1000);
    assert!(
        !mgr.is_active("aa:bb:cc:dd:ee:ff"),
        "used == allotment should be inactive"
    );
}

#[test]
fn create_session_with_zero_allotment() {
    let mut mgr = SessionManager::new();
    let s = mgr.create_session("aa:bb:cc:dd:ee:ff", 0, "bytes", 3600);
    assert_eq!(s.allotment, 0);
    assert!(
        !mgr.is_active("aa:bb:cc:dd:ee:ff"),
        "zero-allotment session should be inactive"
    );
}

#[tokio::test]
async fn concurrent_create_session_same_mac_no_panic() {
    use std::sync::Arc;
    let mgr = Arc::new(tokio::sync::Mutex::new(SessionManager::new()));
    let mac = "aa:bb:cc:dd:ee:ff";

    let h1 = tokio::spawn({
        let mgr = mgr.clone();
        let mac = mac.to_string();
        async move { mgr.lock().await.create_session(&mac, 1000, "bytes", 3600) }
    });
    let h2 = tokio::spawn({
        let mgr = mgr.clone();
        let mac = mac.to_string();
        async move { mgr.lock().await.create_session(&mac, 2000, "bytes", 3600) }
    });

    let (r1, r2) = (h1.await.unwrap(), h2.await.unwrap());
    assert!(r1.allotment == 1000 || r1.allotment == 2000);
    assert!(r2.allotment == 1000 || r2.allotment == 2000);
    let guard = mgr.lock().await;
    assert_eq!(guard.sessions.len(), 1, "same MAC should not duplicate");
    let final_allotment = guard.get_session(mac).unwrap().allotment;
    assert!(
        final_allotment == 1000 || final_allotment == 2000,
        "last writer wins: {final_allotment}"
    );
}

#[test]
fn re_payment_overwrites_existing_session() {
    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:dd:ee:ff", 1000, "bytes", 3600);
    mgr.update_usage("aa:bb:cc:dd:ee:ff", 800);
    mgr.create_session("aa:bb:cc:dd:ee:ff", 5000, "bytes", 3600);
    let s = mgr.get_session("aa:bb:cc:dd:ee:ff").unwrap();
    assert_eq!(s.allotment, 5000);
    assert_eq!(s.used, 0, "used should be reset on overwrite");
}

#[test]
fn cleanup_expired_preserves_active_sessions() {
    let mut mgr = SessionManager::new();
    for i in 0..10 {
        mgr.create_session(&format!("aa:bb:cc:dd:ee:{i:02x}"), 1000, "bytes", 3600);
    }
    {
        let s = mgr.sessions.get_mut("aa:bb:cc:dd:ee:05").unwrap();
        s.expiry = now() - 1;
    }
    let removed = mgr.cleanup_expired();
    assert_eq!(removed, 1);
    assert_eq!(mgr.sessions.len(), 9);
    assert!(mgr.get_session("aa:bb:cc:dd:ee:05").is_none());
    assert!(mgr.get_session("aa:bb:cc:dd:ee:00").is_some());
}

#[test]
fn session_state_tri_state_lifecycle() {
    let mut mgr = SessionManager::new();
    assert_eq!(mgr.session_state("aa:bb:cc:00:00:01"), SessionState::None);

    mgr.create_session("aa:bb:cc:00:00:01", 1000, "milliseconds", 3600);
    assert_eq!(mgr.session_state("aa:bb:cc:00:00:01"), SessionState::Active);

    // Revoke (the monitor's expiry path): record gone, history answers expired.
    mgr.revoke_session("aa:bb:cc:00:00:01");
    assert_eq!(
        mgr.session_state("aa:bb:cc:00:00:01"),
        SessionState::Expired
    );

    // Re-payment returns to active.
    mgr.create_session("aa:bb:cc:00:00:01", 500, "milliseconds", 3600);
    assert_eq!(mgr.session_state("aa:bb:cc:00:00:01"), SessionState::Active);
}

#[test]
fn cleanup_expired_records_history_for_session_state() {
    let mut mgr = SessionManager::new();
    let past = now() - 10;
    mgr.sessions.insert(
        "aa:bb:cc:00:00:02".into(),
        CustomerSession {
            mac: "aa:bb:cc:00:00:02".into(),
            allotment: 100,
            used: 0,
            metric: "milliseconds".into(),
            expiry: past,
            granted_at: past - 60,
            applied_grants: std::collections::HashSet::new(),
            last_grant_id: None,
            carried: 0,
            attachment_baseline: None,
            ticket_handle: None,
            ticket_expires_at: 0,
            rebind_from: None,
            instance: next_instance(),
            provisional: false,
        },
    );
    assert_eq!(mgr.cleanup_expired(), 1);
    assert!(!mgr.sessions.contains_key("aa:bb:cc:00:00:02"));
    assert_eq!(
        mgr.session_state("aa:bb:cc:00:00:02"),
        SessionState::Expired
    );
}

/// Codex P2 on #54: the 24h expired-history TTL must hold even when no
/// later expiry re-runs the sweep — a stale `expired` answer is wrong
/// days after the fact. The manager takes no clock, so the entry's
/// timestamp is backdated directly.
#[test]
fn session_state_respects_history_ttl_without_later_expiry() {
    let mgr = SessionManager::new();
    let stale = now() - EXPIRED_HISTORY_TTL_SECS - 1;
    let fresh = now() - 60;
    *mgr.expired_history
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = [
        ("aa:bb:cc:00:00:aa".into(), stale),
        ("aa:bb:cc:00:00:bb".into(), fresh),
    ]
    .into_iter()
    .collect();

    assert_eq!(
        mgr.session_state("aa:bb:cc:00:00:aa"),
        SessionState::None,
        "entry older than the 24h TTL must not answer expired"
    );
    assert_eq!(
        mgr.session_state("aa:bb:cc:00:00:bb"),
        SessionState::Expired,
        "entry inside the TTL still answers expired"
    );
}

/// Codex P1 on #68 (r8): the monitor's usage-revocation path must retire
/// grant ids like expiry cleanup does — the payment may still be
/// undecided and its id must outlive the revoked session.
#[test]
fn revoke_session_retires_grant_ids() {
    let mut mgr = SessionManager::new();
    mgr.apply_grant_once("aa:bb:cc:00:00:99", 100, "bytes", 3600, "rev-1");
    mgr.revoke_session("aa:bb:cc:00:00:99");
    assert!(
        mgr.has_grant("aa:bb:cc:00:00:99", "rev-1"),
        "the grant id survives usage revocation"
    );
    assert!(mgr.get_session("aa:bb:cc:00:00:99").is_none());
}

/// Codex P2 on #68 (round 9): a FAILED durable write must leave the
/// manager dirty so the monitor's flush_if_dirty retries it — a cleanup
/// save failing after an earlier success used to stay clean, and a
/// restart reloaded the stale file (grant ids resurrecting).
#[test]
fn failed_save_marks_dirty_for_retry() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:00:00:77", 10, "bytes", 3600);
    mgr.save_now(dir.path()).unwrap(); // baseline success clears dirty

    mgr.apply_grant_once("aa:bb:cc:00:00:78", 10, "bytes", 3600, "retry-1");
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let failed = mgr.save_now(dir.path());
    assert!(
        failed.is_err(),
        "the save must fail against a read-only dir"
    );

    // Heal: the retry MUST fire (previously dirty stayed clear and
    // flush_if_dirty no-oped — the grant never reached disk).
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    mgr.flush_if_dirty(dir.path()).unwrap();
    let reloaded = SessionManager::load_from_disk(dir.path());
    assert!(
        reloaded.get_session("aa:bb:cc:00:00:78").is_some(),
        "the dirty-retry must persist the failed save"
    );
}

/// Codex P2 on #68 (round 11): a direct create_session overwrite must
/// preserve the prior session's outstanding grant ids — the replay
/// path's overwrite cannot discard an undecided payment's idempotency
/// key.
#[test]
fn create_session_preserves_outstanding_grant_ids() {
    let mut mgr = SessionManager::new();
    mgr.apply_grant_once("aa:bb:cc:00:00:66", 100, "bytes", 3600, "keep-me");
    // A direct overwrite (the replay-path shape): fresh session, but the
    // outstanding id must survive.
    mgr.create_session("aa:bb:cc:00:00:66", 50, "bytes", 60);
    assert!(
        mgr.has_grant("aa:bb:cc:00:00:66", "keep-me"),
        "an outstanding grant id survives a session overwrite"
    );
}

/// Codex P2 on #68 (round 11): while a tombstone is pending, unchanged
/// saves must not rewrite the tombstone file (the monitor's debounced
/// usage saves run every few seconds — one pending tombstone must not
/// become a flash rewrite per tick).
#[test]
fn unchanged_tombstone_saves_skip_the_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let mut mgr = SessionManager::new();
    mgr.apply_grant_once("aa:bb:cc:00:00:55", 100, "bytes", 3600, "pending-1");
    mgr.revoke_session("aa:bb:cc:00:00:55"); // retire -> tombstone pending
    mgr.save_now(dir.path()).unwrap();

    let path = dir.path().join("grant-tombstones.json");
    let mtime = |p: &std::path::Path| {
        std::fs::metadata(p)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    };
    let first = mtime(&path);
    std::thread::sleep(std::time::Duration::from_millis(5));
    mgr.save_now(dir.path()).unwrap(); // usage-save shape: nothing changed
    assert_eq!(
        mtime(&path),
        first,
        "an unchanged tombstone set must not be rewritten"
    );
}

/// Codex P1 on #68, round 17: the tombstone must SURVIVE a failed
/// (rolled-back) recreation. The pre-fix flow forgot the id upfront, so a
/// save failure + rollback made the retry treat the payment as NEW and
/// REPLACE the live sibling's session (losing its paid allotment). With
/// the tombstone retained, the retry still sees has_grant => true and
/// takes the additive recreation path.
#[test]
fn tombstone_survives_a_rolled_back_recreation() {
    let mut mgr = crate::session::SessionManager::new();
    // A live sibling session paid by another grant.
    mgr.create_session("aa:bb:cc:dd:ee:10", 1000, "bytes", 3600);
    // The undecided payment's id sits in the tombstone set (its session
    // expired earlier; the reconciler is recreating it).
    mgr.retire_grants_for_test("aa:bb:cc:dd:ee:10", &["pay-undelivered"]);
    assert!(mgr.has_grant("aa:bb:cc:dd:ee:10", "pay-undelivered"));

    // The recreation attempt: additive grant, then a failed save, then
    // rollback (exactly the main.rs recreation path's failure arm).
    let snapshot = mgr.snapshot_session("aa:bb:cc:dd:ee:10");
    mgr.add_allotment(
        "aa:bb:cc:dd:ee:10",
        "bytes",
        500,
        3600,
        Some("pay-undelivered"),
    );
    let changed = mgr.instance_of("aa:bb:cc:dd:ee:10");
    mgr.rollback_session("aa:bb:cc:dd:ee:10", changed, snapshot);

    // The contract: the id is still recognized as applied — the retry
    // takes the tombstone (additive) path, never the new-payment path.
    assert!(
        mgr.has_grant("aa:bb:cc:dd:ee:10", "pay-undelivered"),
        "the tombstone must survive the rollback so the retry stays on the additive path"
    );
}

/// Codex P2 on #68, round 17 (fsync propagation): a failure to fsync the
/// tombstone-file deletion must surface — silently accepting it would let
/// power loss resurrect the deleted file while the cache says empty.
#[test]
fn tombstone_deletion_fsync_failure_propagates() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mut mgr = crate::session::SessionManager::new();
    // One tombstone + the persisted marker at non-empty so the removal path runs.
    mgr.retire_grants_for_test("aa:bb:cc:dd:ee:20", &["ln:q1"]);
    mgr.save_tombstones(dir.path()).unwrap(); // file exists now
    mgr.forget_grants(["ln:q1"]); // set now empty; cache invalidated

    // Break the parent directory so File::open(parent) fails.
    let mut perms = std::fs::metadata(dir.path()).unwrap().permissions();
    perms.set_mode(0o600); // owner loses +x => cannot open entries inside
    std::fs::set_permissions(dir.path(), perms).unwrap();
    let result = mgr.save_tombstones(dir.path());
    // Restore first so tempdir cleanup works even on assertion failure.
    let mut perms = std::fs::metadata(dir.path()).unwrap().permissions();
    perms.set_mode(0o700);
    std::fs::set_permissions(dir.path(), perms).unwrap();

    assert!(
        result.is_err(),
        "the dir-fsync failure must propagate, not be swallowed: got {result:?}"
    );
}

#[test]
fn a_record_that_never_moved_serializes_exactly_as_before() {
    let mut mgr = SessionManager::new();
    let session = mgr.create_session("aa:bb:cc:00:00:10", 100, "bytes", 3600);

    let json = serde_json::to_string(&session).unwrap();
    let written_before = format!(
        r#"{{"mac":"aa:bb:cc:00:00:10","allotment":100,"used":0,"metric":"bytes","expiry":{},"granted_at":{}}}"#,
        session.expiry, session.granted_at
    );
    assert_eq!(
        json, written_before,
        "a record that never moved is written exactly as a binary that predates the fields writes it"
    );
}

#[test]
fn an_old_file_without_the_new_fields_loads_unchanged() {
    let json = r#"{"mac":"aa:bb:cc:00:00:11","allotment":100,"used":40,"metric":"bytes","expiry":9999999999,"granted_at":1}"#;
    let session: CustomerSession = serde_json::from_str(json).unwrap();
    assert_eq!(session.used, 40);
    assert_eq!(
        (
            session.carried,
            session.attachment_baseline,
            session.ticket_handle.clone(),
            session.ticket_expires_at
        ),
        (0, None, None, 0)
    );

    let mut mgr = SessionManager::new();
    mgr.sessions.insert("aa:bb:cc:00:00:11".into(), session);
    mgr.update_usage("aa:bb:cc:00:00:11", 70);
    assert_eq!(
        mgr.get_session("aa:bb:cc:00:00:11").unwrap().used,
        70,
        "an unmoved record still reads its own counter, as it always did"
    );
}

#[test]
fn the_ticket_binding_is_memory_only() {
    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:00:00:12", 100, "bytes", 3600);
    {
        let session = mgr.sessions.get_mut("aa:bb:cc:00:00:12").unwrap();
        session.ticket_handle = Some("hndl".to_string());
        session.ticket_expires_at = 1_700_000_000;
    }

    let json = serde_json::to_string(mgr.get_session("aa:bb:cc:00:00:12").unwrap()).unwrap();
    assert!(
        !json.contains("ticket"),
        "a restart invalidates tickets: {json}"
    );

    let back: CustomerSession = serde_json::from_str(&json).unwrap();
    assert_eq!(back.ticket_handle, None);
    assert_eq!(back.ticket_expires_at, 0);
}

#[test]
fn update_usage_adds_what_was_carried_and_subtracts_the_baseline() {
    let mut mgr = SessionManager::new();
    mgr.create_session("aa:bb:cc:00:00:13", 1_000, "bytes", 3600);
    {
        let session = mgr.sessions.get_mut("aa:bb:cc:00:00:13").unwrap();
        session.carried = 500;
        session.attachment_baseline = Some(100);
    }

    mgr.update_usage("aa:bb:cc:00:00:13", 100);
    assert_eq!(mgr.get_session("aa:bb:cc:00:00:13").unwrap().used, 500);
    mgr.update_usage("aa:bb:cc:00:00:13", 150);
    assert_eq!(mgr.get_session("aa:bb:cc:00:00:13").unwrap().used, 550);
    mgr.update_usage("aa:bb:cc:00:00:13", 90);
    assert_eq!(
        mgr.get_session("aa:bb:cc:00:00:13").unwrap().used,
        500,
        "a reading under the baseline is no usage of this attachment"
    );

    mgr.update_usage("aa:bb:cc:00:00:ff", 10);
    assert!(mgr.get_session("aa:bb:cc:00:00:ff").is_none());
}

const OLD: &str = "aa:bb:cc:00:00:21";
const NEW: &str = "aa:bb:cc:00:00:22";

/// A session with a live ticket, as the ticket route leaves it.
fn ticketed(mgr: &mut SessionManager, mac: &str, allotment: u64, metric: &str) {
    mgr.create_session(mac, allotment, metric, 3600);
    let session = mgr.sessions.get_mut(mac).unwrap();
    session.ticket_handle = Some("hndl".to_string());
    session.ticket_expires_at = now() + 3600;
}

fn moved_of(outcome: RebindMove) -> CustomerSession {
    match outcome {
        RebindMove::Moved(moved) => moved.moved,
        RebindMove::AlreadyHere(_) => panic!("the record was expected to move"),
    }
}

/// The record as it is written to disk (the ticket binding excepted: it is
/// memory-only and compared on its own).
fn persisted(session: &CustomerSession) -> String {
    serde_json::to_string(session).unwrap()
}

#[test]
fn a_rebind_carries_the_meter_and_keeps_the_start_time_and_the_handle() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    mgr.update_usage(OLD, 400);
    let before = mgr.get_session(OLD).unwrap().clone();

    let moved = moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );

    assert_eq!(moved.mac, NEW);
    assert_eq!(moved.used, 400, "the meter is carried");
    assert_eq!(moved.carried, 400);
    assert_eq!(
        moved.attachment_baseline, None,
        "the new attachment starts from its own baseline"
    );
    assert_eq!(moved.allotment, before.allotment);
    assert_eq!(
        moved.granted_at, before.granted_at,
        "the start time is copied"
    );
    assert_eq!(moved.expiry, before.expiry);
    assert_eq!(
        moved.ticket_handle, before.ticket_handle,
        "the handle stays with the record"
    );
    assert_eq!(moved.ticket_expires_at, before.ticket_expires_at);
    assert!(
        mgr.get_session(OLD).is_none(),
        "it no longer stands at the old address"
    );
    assert_eq!(persisted(mgr.get_session(NEW).unwrap()), persisted(&moved));
}

#[test]
fn the_meter_carried_is_the_higher_of_the_record_and_the_live_reading() {
    fn carried_after(recorded: u64, carried: u64, baseline: u64, live: Option<u64>) -> u64 {
        let mut mgr = SessionManager::new();
        ticketed(&mut mgr, OLD, 10_000, "bytes");
        {
            let session = mgr.sessions.get_mut(OLD).unwrap();
            session.carried = carried;
            session.attachment_baseline = Some(baseline);
        }
        mgr.update_usage(OLD, recorded);
        moved_of(
            mgr.rebind_move(OLD, NEW, "hndl", live)
                .expect("the record moves"),
        )
        .carried
    }

    assert_eq!(
        carried_after(400, 0, 0, Some(600)),
        600,
        "a higher live reading is what the customer had used"
    );
    assert_eq!(
        carried_after(400, 0, 0, Some(200)),
        400,
        "a rotation never walks the meter backwards"
    );
    assert_eq!(
        carried_after(400, 0, 0, None),
        400,
        "an attachment that cannot be read leaves the record's own reading"
    );
    assert_eq!(
        carried_after(200, 100, 50, Some(260)),
        310,
        "a live reading counts from the attachment's baseline"
    );
    assert_eq!(carried_after(200, 100, 50, Some(60)), 250);
}

#[test]
fn a_rebind_to_the_address_the_session_is_already_at_changes_nothing() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    mgr.update_usage(OLD, 400);
    let before = mgr.get_session(OLD).unwrap().clone();

    let outcome = mgr
        .rebind_move(OLD, OLD, "hndl", Some(900))
        .expect("nothing to refuse");

    assert!(matches!(&outcome, RebindMove::AlreadyHere(s) if persisted(s) == persisted(&before)));
    assert_eq!(persisted(mgr.get_session(OLD).unwrap()), persisted(&before));
    assert_eq!(mgr.sessions.len(), 1);
}

#[test]
fn a_ticket_moves_only_the_session_it_was_issued_for() {
    let mut mgr = SessionManager::new();
    assert!(
        matches!(
            mgr.rebind_move(OLD, NEW, "hndl", None),
            Err(RebindRefusal::Unknown)
        ),
        "no session stands at the address the ticket names"
    );

    mgr.create_session(OLD, 1_000, "bytes", 3600);
    assert!(
        matches!(
            mgr.rebind_move(OLD, NEW, "hndl", None),
            Err(RebindRefusal::Unknown)
        ),
        "a session there has no ticket"
    );

    {
        let session = mgr.sessions.get_mut(OLD).unwrap();
        session.ticket_handle = Some("earlier".to_string());
    }
    assert!(
        matches!(
            mgr.rebind_move(OLD, NEW, "hndl", None),
            Err(RebindRefusal::Unknown)
        ),
        "a session there was bought again: an old ticket must not move it"
    );

    let standing = mgr.get_session(OLD).expect("untouched");
    assert_eq!(standing.ticket_handle.as_deref(), Some("earlier"));
    assert!(mgr.get_session(NEW).is_none());
    assert_eq!(mgr.sessions.len(), 1);
}

#[test]
fn a_time_session_moves_with_its_clock_and_nothing_carried() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 3_600_000, "milliseconds");
    mgr.update_usage(OLD, 120_000);
    let before = mgr.get_session(OLD).unwrap().clone();

    let moved = moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", Some(999_999))
            .expect("moves"),
    );

    assert_eq!(moved.metric, "milliseconds");
    assert_eq!(moved.used, 120_000, "the time already spent stands");
    assert_eq!(moved.carried, 0, "only a byte meter is carried");
    assert_eq!(
        moved.granted_at, before.granted_at,
        "the clock is not restarted"
    );
    assert_eq!(moved.expiry, before.expiry);
}

#[test]
fn the_new_attachment_is_metered_from_its_own_baseline() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    mgr.update_usage(OLD, 400);
    moved_of(mgr.rebind_move(OLD, NEW, "hndl", None).expect("moves"));

    mgr.set_attachment_baseline(NEW, 150);
    assert_eq!(
        mgr.get_session(NEW).unwrap().used,
        400,
        "the total stands at what was carried"
    );

    mgr.update_usage(NEW, 190);
    assert_eq!(mgr.get_session(NEW).unwrap().used, 440);
    mgr.update_usage(NEW, 140);
    assert_eq!(
        mgr.get_session(NEW).unwrap().used,
        400,
        "traffic before the baseline is not the customer's"
    );
}

#[test]
fn a_rollback_puts_the_records_back_exactly() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    mgr.update_usage(OLD, 400);
    mgr.create_session(NEW, 50, "bytes", 3600);
    let displaced_before = mgr.get_session(NEW).unwrap().clone();

    let moved = match mgr.rebind_move(OLD, NEW, "hndl", None).unwrap() {
        RebindMove::Moved(moved) => moved,
        RebindMove::AlreadyHere(_) => panic!("the record was expected to move"),
    };
    assert!(moved.displaced.is_some());
    assert!(mgr.get_session(OLD).is_none());
    let before = moved.before.clone();

    mgr.rebind_roll_back(moved);

    let restored = mgr.get_session(OLD).expect("back under its old address");
    assert_eq!(persisted(restored), persisted(&before));
    assert_eq!(restored.ticket_handle, before.ticket_handle);
    assert_eq!(
        persisted(mgr.get_session(NEW).unwrap()),
        persisted(&displaced_before),
        "the record that gave way is back too"
    );
    assert_eq!(mgr.sessions.len(), 2);
}

#[test]
fn a_rollback_leaves_a_session_bought_at_the_new_address_meanwhile() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    let moved = match mgr.rebind_move(OLD, NEW, "hndl", None).unwrap() {
        RebindMove::Moved(moved) => moved,
        RebindMove::AlreadyHere(_) => panic!("the record was expected to move"),
    };

    // The gate is being opened without the session lock held: a purchase can
    // land at the new address in the meantime.
    let purchase = mgr.create_session(NEW, 7_000, "bytes", 3600);

    let before = moved.before.clone();
    mgr.rebind_roll_back(moved);

    assert_eq!(persisted(mgr.get_session(OLD).unwrap()), persisted(&before));
    assert_eq!(
        persisted(mgr.get_session(NEW).unwrap()),
        persisted(&purchase),
        "a purchase is not the rebind's to undo"
    );
}

#[test]
fn a_record_at_the_new_address_gives_way_without_losing_its_grant_ids() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    mgr.create_session(NEW, 50, "bytes", 3600);
    {
        let session = mgr.sessions.get_mut(NEW).unwrap();
        session.applied_grants.insert("ln:live".to_string());
        session.last_grant_id = Some("ln:live".to_string());
    }

    let moved = moved_of(mgr.rebind_move(OLD, NEW, "hndl", None).expect("moves"));

    assert!(
        moved.applied_grants.contains("ln:live"),
        "a live record's ids keep the company of the value they paid for"
    );
    assert!(mgr.has_grant(NEW, "ln:live"));

    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    mgr.create_session(NEW, 50, "bytes", 3600);
    {
        let session = mgr.sessions.get_mut(NEW).unwrap();
        session.expiry = now() - 1;
        session.applied_grants.insert("ln:old".to_string());
    }

    let moved = moved_of(mgr.rebind_move(OLD, NEW, "hndl", None).expect("moves"));

    assert!(
        !moved.applied_grants.contains("ln:old"),
        "an expired record's ids do not hitchhike"
    );
    assert!(
        mgr.has_grant(NEW, "ln:old"),
        "they retire, so a late reconciliation cannot grant them again"
    );
}

#[test]
fn a_rollback_leaves_a_session_bought_over_the_moved_record_alone() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    mgr.create_session(NEW, 50, "bytes", 3600);
    let RebindMove::Moved(moved) = mgr
        .rebind_move(OLD, NEW, "hndl", None)
        .expect("the record moves")
    else {
        panic!("a record stood at the new address, so it moved")
    };
    assert!(
        moved.displaced.is_some(),
        "the case needs a record that gave way"
    );
    let before = moved.before.clone();

    // The gate is opened with the session lock released: a purchase lands
    // at the new address meanwhile, and replaces the moved record there.
    mgr.create_session(NEW, 7_000, "bytes", 3600);
    let purchase = mgr.get_session(NEW).unwrap().clone();
    assert_eq!(purchase.allotment, 7_000);

    mgr.rebind_roll_back(moved);

    assert_eq!(
        persisted(mgr.get_session(NEW).unwrap()),
        persisted(&purchase),
        "a purchase is neither removed nor overwritten by the record the move displaced"
    );
    let back = mgr
        .get_session(OLD)
        .expect("the session is back where it stood");
    assert_eq!(persisted(back), persisted(&before));
    assert_eq!(
        back.rebind_from, None,
        "and carries no note of a move to finish"
    );
    assert_eq!(mgr.sessions.len(), 2);
}

#[test]
fn a_rollback_carries_a_top_up_of_the_moved_record_back_with_the_session() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    mgr.update_usage(OLD, 400);
    let moved = match mgr.rebind_move(OLD, NEW, "hndl", None).unwrap() {
        RebindMove::Moved(moved) => moved,
        RebindMove::AlreadyHere(_) => panic!("the record was expected to move"),
    };

    // The gate is being opened with the session lock released: a payment
    // lands at the new address meanwhile. A top-up extends the record it
    // finds standing there, which is the moved one, and keeps its handle.
    mgr.add_allotment(NEW, "bytes", 5_000, 3600, Some("ln:top-up"));
    assert_eq!(mgr.get_session(NEW).unwrap().allotment, 6_000);

    mgr.rebind_roll_back(moved);

    let back = mgr
        .get_session(OLD)
        .expect("the session is back where it stood");
    assert_eq!(back.allotment, 6_000, "both payments are on it");
    assert_eq!(back.used, 400, "and its meter");
    assert!(
        back.applied_grants.contains("ln:top-up"),
        "under the id a retried settlement of that payment asks for"
    );
    assert!(mgr.has_grant(OLD, "ln:top-up"));
    assert_eq!(
        back.ticket_handle.as_deref(),
        Some("hndl"),
        "the ticket still names it"
    );
    assert_eq!(back.rebind_from, None);
    assert!(mgr.get_session(NEW).is_none());
}

#[test]
fn a_rollback_keeps_a_session_bought_at_the_old_address_meanwhile() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    mgr.update_usage(OLD, 400);
    let moved = match mgr.rebind_move(OLD, NEW, "hndl", None).unwrap() {
        RebindMove::Moved(moved) => moved,
        RebindMove::AlreadyHere(_) => panic!("the record was expected to move"),
    };

    // The gate is being opened with the session lock released: a payment
    // lands at the address the session has left meanwhile, as a quote paid
    // from there does when it settles late.
    mgr.add_allotment(OLD, "bytes", 2_000, 3600, Some("ln:late"));

    mgr.rebind_roll_back(moved);

    let at_old = mgr
        .get_session(OLD)
        .expect("a session stands at the old address");
    assert_eq!(
        at_old.allotment, 3_000,
        "both payments are on it: neither is undone"
    );
    assert_eq!(at_old.used, 400, "with the old session's meter carried");
    assert!(at_old.applied_grants.contains("ln:late"));
    assert!(mgr.has_grant(OLD, "ln:late"));
    assert_eq!(
        at_old.ticket_handle.as_deref(),
        Some("hndl"),
        "the ticket still names the session, so the rebind can be retried"
    );
    assert!(mgr.get_session(NEW).is_none());
}

#[test]
fn a_grant_is_found_where_its_session_is() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    let session = mgr.sessions.get_mut(OLD).unwrap();
    session.applied_grants.insert("ln:paid".to_string());
    session.last_grant_id = Some("ln:paid".to_string());
    let moved = moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );
    assert!(
        moved.applied_grants.contains("ln:paid"),
        "the payment's id travels with the record"
    );

    // The payment was made from OLD. Its session is at NEW now, and a
    // lookup from where the payment was made still finds the grant: a
    // settlement retried after the move does not deliver it a second time.
    assert!(mgr.has_grant(OLD, "ln:paid"));
    assert!(mgr.has_live_grant(OLD, "ln:paid"));
    assert_eq!(mgr.grant_address(OLD, "ln:paid").as_deref(), Some(NEW));

    // Matched exactly: another payment, delivered or not, is not this one.
    assert_eq!(mgr.grant_address(OLD, "ln:other"), None);
    assert!(!mgr.has_grant(OLD, "ln:other"));

    // A session someone buys at OLD in the meantime changes neither answer.
    mgr.create_session(OLD, 50, "bytes", 3600);
    assert_eq!(mgr.grant_address(OLD, "ln:paid").as_deref(), Some(NEW));
    assert!(!mgr.has_grant(OLD, "ln:other"));

    // Spent is no longer live, and is still delivered.
    mgr.update_usage(NEW, 1_000);
    assert!(!mgr.has_live_grant(OLD, "ln:paid"));
    assert!(mgr.has_grant(OLD, "ln:paid"));
}

#[test]
fn a_move_is_recorded_as_gate_work_not_yet_done() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    let moved = moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );

    assert_eq!(moved.rebind_from.as_deref(), Some(OLD));
    let on_disk = persisted(&moved);
    assert!(
        on_disk.contains("\"rebind_from\":"),
        "saved with the move, so a crash before the gate is opened leaves a record that says so: {on_disk}"
    );

    mgr.rebind_gates_attempted(NEW);
    let after = mgr.get_session(NEW).unwrap();
    assert_eq!(after.rebind_from, None);
    let on_disk = persisted(after);
    assert!(
        !on_disk.contains("rebind_from"),
        "and nothing of it stays in the file: {on_disk}"
    );

    mgr.create_session(OLD, 10, "bytes", 3600);
    let unmoved = persisted(mgr.get_session(OLD).unwrap());
    assert!(
        !unmoved.contains("rebind_from"),
        "a session that never moved says nothing of it: {unmoved}"
    );
}

#[test]
fn a_session_that_has_run_out_cannot_be_moved() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    mgr.sessions.get_mut(OLD).unwrap().expiry = now() - 1;

    // The ticket is good as ever: it was issued while the session was live.
    // The session is not, and a gate opened for it would be open with no
    // session behind it.
    assert_eq!(
        mgr.rebind_move(OLD, NEW, "hndl", None).unwrap_err(),
        RebindRefusal::Expired
    );
    assert_eq!(
        mgr.rebind_move(OLD, OLD, "hndl", None).unwrap_err(),
        RebindRefusal::Expired,
        "the address makes no difference"
    );
    assert!(mgr.get_session(NEW).is_none());
    assert!(mgr.get_session(OLD).is_some(), "and nothing was touched");
}

#[test]
fn an_unfinished_move_is_not_dropped_as_expired_ahead_of_its_gates() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );

    // Live, it is not retired whatever it is asked.
    mgr.retire_ended_move(NEW);
    assert!(mgr.get_session(NEW).is_some());

    mgr.sessions.get_mut(NEW).unwrap().expiry = now() - 1;
    assert_eq!(
        mgr.cleanup_expired(),
        0,
        "the record carries the address the move came from, and the monitor closes a gate at each end before it drops the record"
    );
    assert!(mgr.get_session(NEW).is_some());
    mgr.retire_ended_move(OLD);
    assert!(mgr.get_session(NEW).is_some(), "asked for another address");

    mgr.retire_ended_move(NEW);
    assert!(
        mgr.get_session(NEW).is_none(),
        "retired once its gates are seen to"
    );

    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );
    mgr.rebind_gates_attempted(NEW);
    mgr.sessions.get_mut(NEW).unwrap().expiry = now() - 1;
    assert_eq!(
        mgr.cleanup_expired(),
        1,
        "a finished move is dropped as any session that has run out is"
    );
}

#[test]
fn a_moved_session_is_asked_whether_it_can_still_be_delivered() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );
    assert_eq!(
        mgr.rebind_deliverable(NEW, "hndl"),
        RebindDelivery::Stands,
        "while it stands there under its ticket and has not run out"
    );
    assert_eq!(
        mgr.rebind_deliverable(NEW, "another-ticket"),
        RebindDelivery::Replaced,
        "asked with a ticket that is not the record's"
    );

    mgr.sessions.get_mut(NEW).unwrap().expiry = now() - 1;
    assert_eq!(
        mgr.rebind_deliverable(NEW, "hndl"),
        RebindDelivery::Ended,
        "it has run out"
    );

    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );
    mgr.create_session(NEW, 7_000, "bytes", 3600);
    assert_eq!(
        mgr.rebind_deliverable(NEW, "hndl"),
        RebindDelivery::Replaced,
        "a purchase of its own took the record's place"
    );

    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );
    // Nothing revokes a record under an unfinished move: it is the
    // monitor's to retire. Gone, as after that:
    mgr.sessions.remove(NEW);
    assert_eq!(
        mgr.rebind_deliverable(NEW, "hndl"),
        RebindDelivery::Ended,
        "nothing stands there"
    );
}

#[test]
fn an_ended_move_retires_its_grant_ids_as_any_other_removed_record_does() {
    fn moved_with_a_payment(retired_by: &str) -> SessionManager {
        let mut mgr = SessionManager::new();
        ticketed(&mut mgr, OLD, 1_000, "bytes");
        let session = mgr.sessions.get_mut(OLD).unwrap();
        session.applied_grants.insert("ln:paid".to_string());
        session.last_grant_id = Some("ln:paid".to_string());
        moved_of(
            mgr.rebind_move(OLD, NEW, "hndl", None)
                .expect("the record moves"),
        );
        mgr.sessions.get_mut(NEW).unwrap().expiry = now() - 1;
        match retired_by {
            "ended move" => mgr.retire_ended_move(NEW),
            "expired sweep" => {
                mgr.rebind_gates_attempted(NEW);
                mgr.cleanup_expired();
            }
            other => panic!("unknown path {other}"),
        }
        mgr
    }

    let retired = moved_with_a_payment("ended move");
    let swept = moved_with_a_payment("expired sweep");
    assert!(retired.get_session(NEW).is_none(), "the record goes");
    for address in [OLD, NEW] {
        assert_eq!(
            retired.has_grant(address, "ln:paid"),
            swept.has_grant(address, "ln:paid"),
            "at {address}"
        );
        assert!(
            retired.has_grant(address, "ln:paid"),
            "at {address}: a settlement retried now must not deliver the payment a second time"
        );
    }
}

#[test]
fn a_reading_or_a_removal_reaches_the_record_it_was_meant_for_and_no_other() {
    let mut mgr = SessionManager::new();
    mgr.create_session(OLD, 1_000, "bytes", 3600);
    let first = mgr.instance_of(OLD).expect("a record stands there");

    assert!(mgr.update_usage_if(OLD, first, 300));
    assert_eq!(mgr.get_session(OLD).unwrap().used, 300);

    // A purchase replaces the record. What was found out about the first is
    // not done to the second.
    mgr.create_session(OLD, 1_000, "bytes", 3600);
    let second = mgr.instance_of(OLD).unwrap();
    assert_ne!(first, second);
    assert!(
        !mgr.update_usage_if(OLD, first, 900),
        "a reading of the record that was replaced"
    );
    assert_eq!(
        mgr.get_session(OLD).unwrap().used,
        0,
        "is not written to the one that replaced it"
    );
    assert!(
        !mgr.revoke_session_if(OLD, first),
        "and the first running out does not revoke it"
    );
    assert!(mgr.get_session(OLD).is_some());

    assert!(mgr.update_usage_if(OLD, second, 700));
    assert_eq!(mgr.get_session(OLD).unwrap().used, 700);
    assert!(mgr.revoke_session_if(OLD, second));
    assert!(mgr.get_session(OLD).is_none());
    assert!(!mgr.revoke_session_if(OLD, second), "and nothing else");
}

#[test]
fn a_record_keeps_its_identity_through_a_move_and_an_address_gets_a_new_one() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    let before = mgr.instance_of(OLD).unwrap();
    moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );
    assert_eq!(
        mgr.instance_of(NEW),
        Some(before),
        "the same session elsewhere"
    );
    assert_eq!(mgr.instance_of(OLD), None);

    mgr.create_session(OLD, 1_000, "bytes", 3600);
    assert_ne!(
        mgr.instance_of(OLD),
        Some(before),
        "a session bought at the address it left is another session"
    );

    mgr.sessions.get_mut(NEW).unwrap().expiry = now() - 1;
    assert!(
        !mgr.occupied(NEW),
        "a session that has run out holds no address"
    );
    assert!(mgr.occupied(OLD));
    assert!(!mgr.occupied("aa:bb:cc:00:00:99"));
}

const ELSEWHERE: &str = "aa:bb:cc:00:00:23";
const YONDER: &str = "aa:bb:cc:00:00:24";

#[test]
fn an_unfinished_move_is_written_past_the_end_of_its_session_until_its_gates_are_retired() {
    let dir = tempfile::tempdir().unwrap();
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );
    mgr.sessions.get_mut(NEW).unwrap().expiry = now() - 1;

    // Any payment saves the file. The record must survive that.
    mgr.save_now(dir.path()).unwrap();
    let loaded = SessionManager::load_from_disk(dir.path());
    assert_eq!(
        loaded.get_session(NEW).unwrap().rebind_from.as_deref(),
        Some(OLD),
        "two addresses may still be open, and the record of that outlives the session"
    );

    mgr.retire_ended_move(NEW);
    mgr.save_now(dir.path()).unwrap();
    let loaded = SessionManager::load_from_disk(dir.path());
    assert!(
        loaded.get_session(NEW).is_none(),
        "and goes with the record once its gates are retired"
    );
}

#[test]
fn a_session_bought_where_a_move_is_unfinished_takes_over_its_note() {
    for made_by in [
        "a plain purchase",
        "a reconciled payment",
        "a settled quote",
    ] {
        let mut mgr = SessionManager::new();
        ticketed(&mut mgr, OLD, 1_000, "bytes");
        moved_of(
            mgr.rebind_move(OLD, NEW, "hndl", None)
                .expect("the record moves"),
        );
        assert!(mgr.gate_is_pending(NEW));
        match made_by {
            "a plain purchase" => {
                mgr.create_session(NEW, 7_000, "bytes", 3600);
            }
            "a reconciled payment" => {
                assert!(mgr.apply_grant_once(NEW, 7_000, "bytes", 3600, "ln:one"));
            }
            "a settled quote" => {
                mgr.add_allotment(NEW, "bytes", 7_000, 3600, Some("ln:one"));
            }
            _ => unreachable!(),
        }
        assert_eq!(
            mgr.get_session(NEW).unwrap().rebind_from.as_deref(),
            Some(OLD),
            "made by {made_by}: the gate at OLD is still to be closed, and the note of it stays with the address"
        );
        assert!(mgr.gate_is_pending(NEW), "made by {made_by}");
    }

    // An address where nothing is unfinished has no note to take over.
    let mut mgr = SessionManager::new();
    assert_eq!(
        mgr.create_session(ELSEWHERE, 1, "bytes", 3600).rebind_from,
        None
    );
    assert!(!mgr.gate_is_pending(ELSEWHERE));
}

#[test]
fn a_rebind_waits_while_a_move_is_unfinished_at_either_address() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );
    ticketed(&mut mgr, ELSEWHERE, 1_000, "bytes");

    // Carried on, the record would lose the one address it still has to
    // close.
    assert_eq!(
        mgr.rebind_move(NEW, YONDER, "hndl", None).unwrap_err(),
        RebindRefusal::TryLater
    );
    // Displaced, that address would go out of the file with it.
    assert_eq!(
        mgr.rebind_move(ELSEWHERE, NEW, "hndl", None).unwrap_err(),
        RebindRefusal::TryLater
    );
    // Asked about the address it is already at, the answer is the same.
    assert_eq!(
        mgr.rebind_move(NEW, NEW, "hndl", None).unwrap_err(),
        RebindRefusal::TryLater
    );
    assert_eq!(
        mgr.get_session(NEW).unwrap().rebind_from.as_deref(),
        Some(OLD)
    );
    assert!(mgr.get_session(YONDER).is_none());
    assert!(mgr.get_session(ELSEWHERE).is_some());

    // The ticket is as good once the move is finished.
    mgr.sessions.get_mut(NEW).unwrap().rebind_from = None;
    assert!(mgr.rebind_move(ELSEWHERE, NEW, "hndl", None).is_ok());
}

#[test]
fn a_rebind_waits_while_a_payment_is_in_flight_at_either_address() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");

    // A payment for the session the ticket names: it will put the record
    // back if its gate does not open, and must find it where it left it.
    let changed = mgr.mark_provisional(OLD).expect("a record stands there");
    assert_eq!(Some(changed), mgr.instance_of(OLD));
    assert_eq!(
        mgr.rebind_move(OLD, NEW, "hndl", None).unwrap_err(),
        RebindRefusal::TryLater
    );
    mgr.payment_settled(OLD);

    // A payment for the address the session would move to: its rollback
    // must not take the moved record with it.
    mgr.create_session(NEW, 7_000, "bytes", 3600);
    mgr.mark_provisional(NEW);
    assert_eq!(
        mgr.rebind_move(OLD, NEW, "hndl", None).unwrap_err(),
        RebindRefusal::TryLater
    );
    mgr.payment_settled(NEW);

    assert!(mgr.rebind_move(OLD, NEW, "hndl", None).is_ok());
}

#[test]
fn a_payment_in_flight_is_not_written_to_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut mgr = SessionManager::new();
    mgr.create_session(OLD, 1_000, "bytes", 3600);
    mgr.mark_provisional(OLD);
    assert!(!persisted(mgr.get_session(OLD).unwrap()).contains("provisional"));

    mgr.save_now(dir.path()).unwrap();
    let loaded = SessionManager::load_from_disk(dir.path());
    assert!(
        !loaded.get_session(OLD).unwrap().provisional,
        "a payment left undecided by a crash is the journal's to reconcile, and holds no address"
    );
}

#[test]
fn a_payment_rolls_back_only_the_record_it_changed() {
    let mut mgr = SessionManager::new();
    // Nothing stood there: that is the record "none".
    assert!(mgr.rollback_session(OLD, None, None));

    mgr.create_session(OLD, 1_000, "bytes", 3600);
    let changed = mgr.instance_of(OLD).unwrap();
    // Another session took the place meanwhile. Nothing of it is undone,
    // whether the payment had a record to put back or none.
    mgr.create_session(OLD, 7_000, "bytes", 3600);
    assert!(
        !mgr.rollback_session(OLD, Some(changed), None),
        "the record the payment changed no longer stands there"
    );
    let standing = mgr.get_session(OLD).unwrap().clone();
    assert!(!mgr.rollback_session(OLD, Some(changed), Some(standing.clone())));
    assert_eq!(mgr.get_session(OLD).unwrap().allotment, 7_000);

    // Its own record is put back as it was.
    let own = mgr.instance_of(OLD).unwrap();
    mgr.add_allotment(OLD, "bytes", 500, 3600, None);
    assert_eq!(mgr.get_session(OLD).unwrap().allotment, 7_500);
    assert!(mgr.rollback_session(OLD, Some(own), Some(standing)));
    assert_eq!(mgr.get_session(OLD).unwrap().allotment, 7_000);
    // And removed, when nothing stood before it.
    assert!(mgr.rollback_session(OLD, Some(own), None));
    assert!(mgr.get_session(OLD).is_none());
}

#[test]
fn a_record_that_carries_an_unfinished_move_is_not_revoked() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );
    mgr.create_session(ELSEWHERE, 1_000, "bytes", 3600);

    assert!(
        !mgr.revoke_session(NEW),
        "two addresses may still be open behind it"
    );
    assert_eq!(
        mgr.get_session(NEW).unwrap().rebind_from.as_deref(),
        Some(OLD),
        "and the monitor's is the only hand that retires it"
    );

    // A record that owes nothing is revoked as before.
    assert!(mgr.revoke_session(ELSEWHERE));
    assert!(mgr.get_session(ELSEWHERE).is_none());
    // And where nothing stands, nothing is.
    assert!(!mgr.revoke_session(YONDER));
}

#[test]
fn a_spent_record_is_replaced_by_a_fresh_one_that_takes_over_its_unfinished_move() {
    let mut mgr = SessionManager::new();
    ticketed(&mut mgr, OLD, 1_000, "bytes");
    moved_of(
        mgr.rebind_move(OLD, NEW, "hndl", None)
            .expect("the record moves"),
    );
    let leftover = mgr.sessions.get_mut(NEW).unwrap();
    leftover.expiry = now() - 1;
    leftover.used = 1_000;
    leftover.applied_grants.insert("ln:old".to_string());

    assert!(mgr.replace_spent(NEW, 7_000, "bytes", "ln:new"));

    let fresh = mgr.get_session(NEW).unwrap();
    assert_eq!(
        (fresh.allotment, fresh.used),
        (7_000, 0),
        "replaced, not extended"
    );
    assert_eq!(
        fresh.rebind_from.as_deref(),
        Some(OLD),
        "the address the move came from is still to be closed"
    );
    assert_eq!(
        fresh.applied_grants,
        std::collections::HashSet::from(["ln:new".to_string()]),
        "the leftover's grant id is retired, as a revocation retires it"
    );
    assert_eq!(fresh.last_grant_id.as_deref(), Some("ln:new"));
    assert!(mgr.is_active(NEW));
    assert!(
        mgr.has_grant(YONDER, "ln:old"),
        "the retired id is still recognized as applied"
    );

    // A live record is not replaced, and where none stands none is made.
    assert!(!mgr.replace_spent(NEW, 1, "bytes", "ln:again"));
    assert_eq!(mgr.get_session(NEW).unwrap().allotment, 7_000);
    assert!(!mgr.replace_spent(YONDER, 1, "bytes", "ln:none"));
    assert!(mgr.get_session(YONDER).is_none());
}
