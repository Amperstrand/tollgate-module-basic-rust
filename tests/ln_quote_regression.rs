//! Regression tests pinning the Codex review findings from PRs #22/#23
//! (merged 5df33eb / 6c68e21). Each test names the failure mode it guards.

use tollgate_module_basic_rust::lightning_quotes::{
    now_secs, LightningQuoteRecord, QuoteStore, QUOTES_FILE,
};
fn quote_record(quote: &str) -> LightningQuoteRecord {
    LightningQuoteRecord {
        quote: quote.to_string(),
        mint_url: "https://mint.example".to_string(),
        mac: "aa:bb:cc:dd:ee:ff".to_string(),
        amount_sat: 10,
        created_at: now_secs(),
        expiry: now_secs() + 3600,
        minted: false,
        allotment: 0,
        metric: String::new(),
        allotment_added: false,
        session_granted: false,
    }
}

/// PR #22 r4070018380 / PR #23 r4070120762 (P1): a full or read-only
/// filesystem must surface an error from `upsert` — the pre-fix code
/// logged and reported success, exposing invoices whose only record was
/// in memory.
///
/// The tmp path is made a directory so `fs::write` fails with `EISDIR`
/// regardless of the uid the suite runs under (chmod is not root-proof).
#[tokio::test]
async fn upsert_reports_persist_failure_and_keeps_memory_truth() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(format!("{QUOTES_FILE}.tmp"))).unwrap();

    let store = QuoteStore::load(dir.path());
    let outcome = store.upsert(quote_record("q1")).await;
    assert!(
        outcome.is_err(),
        "persist failure must propagate, not be swallowed"
    );
    // The in-memory transition is kept: the record's state is true even
    // though the disk snapshot is not.
    assert!(store.get("q1").await.is_some());

    // Once the obstruction is gone, a later transition persists fine.
    std::fs::remove_dir(dir.path().join(format!("{QUOTES_FILE}.tmp"))).unwrap();
    store.upsert(quote_record("q1")).await.unwrap();
    let reloaded = QuoteStore::load(dir.path());
    assert_eq!(reloaded.get("q1").await.unwrap().quote, "q1");
}

/// PR #23 r4070120800 companion: sessions and the quote marker live in two
/// files; the store must expose removal so terminal records do not linger
/// (and so a withheld create can roll back).
#[tokio::test]
async fn remove_persists_and_is_noop_for_absent_records() {
    let dir = tempfile::tempdir().unwrap();
    let store = QuoteStore::load(dir.path());
    store.upsert(quote_record("q1")).await.unwrap();

    store.remove("q1").await.unwrap();
    assert!(store.get("q1").await.is_none());
    assert!(QuoteStore::load(dir.path()).get("q1").await.is_none());

    // Absent record: no error, no file churn.
    store.remove("nope").await.unwrap();
}

/// PR #22 r4070018382 / PR #23 r4070120792 (P1): sub-minimum amounts must
/// be rejected BEFORE a payable invoice is created — otherwise settlement
/// mints the paid value and grants a zero-step (unusable) session.
#[tokio::test]
async fn sub_minimum_amount_rejected_before_invoice_creation() {
    let cfg_dir = tempfile::tempdir().unwrap();

    let config = tollgate_module_basic_rust::config::Config {
        accepted_mints: vec![tollgate_module_basic_rust::config::MintConfig {
            url: "https://mint.example".to_string(),
            price_per_step: 2,
            min_purchase_steps: 1,
            ..tollgate_module_basic_rust::config::MintConfig::default_production(
                "https://mint.example",
            )
        }],
        ..tollgate_module_basic_rust::config::Config::default()
    };

    let identity = std::sync::Arc::new({
        let secp = secp256k1::Secp256k1::new();
        let (secret_key, _) = secp.generate_keypair(&mut rand::thread_rng());
        tollgate_module_basic_rust::identity::MerchantIdentity {
            name: "merchant".to_string(),
            secret_key,
        }
    });
    let state = tollgate_module_basic_rust::http::AppState {
        config: std::sync::Arc::new(config),
        identity,
        wallet: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
        sessions: std::sync::Arc::new(tokio::sync::Mutex::new(
            tollgate_module_basic_rust::session::SessionManager::new(),
        )),
        portal: std::sync::Arc::new(tollgate_module_basic_rust::portal::NdsPortal::new()),
        verifier: std::sync::Arc::new(
            tollgate_module_basic_rust::wallet::verify::TokenVerifier::new(vec![]),
        ),
        rate_limiter: std::sync::Arc::new(
            tollgate_module_basic_rust::rate_limiter::RateLimiter::new(1000),
        ),
        ln_quotes: std::sync::Arc::new(QuoteStore::load(cfg_dir.path())),
        tickets: std::sync::Arc::new(tokio::sync::Mutex::new(
            tollgate_module_basic_rust::session::ticket::TicketState::new(),
        )),
    };

    let addr: std::net::SocketAddr = "127.0.0.1:59999".parse().unwrap();
    let response = tollgate_module_basic_rust::http::routes::ln_invoice::handle_create_ln_invoice(
        axum::extract::State(state),
        axum::http::HeaderMap::new(),
        axum::extract::ConnectInfo(addr),
        axum::Json(
            tollgate_module_basic_rust::http::routes::ln_invoice::CreateInvoiceRequest {
                amount: 1,
                unit: None,
                mint_url: Some("https://mint.example".to_string()),
            },
        ),
    )
    .await;

    assert_eq!(
        response.status(),
        axum::http::StatusCode::BAD_REQUEST,
        "1 sat against a 2 sat/step mint must be rejected"
    );
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("below minimum purchase"),
        "rejection must name the minimum-purchase reason, got: {body}"
    );
}

/// PR #22 r4070018389 / PR #23 r4070120810 (P1): alias-spelled mint URLs
/// must resolve to the registered wallet (one canonical identity), or a
/// quote surviving a restart with a re-spelled config is permanently
/// WalletNotFound and a paid invoice never grants.
#[tokio::test]
async fn alias_spelled_mint_resolves_to_single_registered_wallet() {
    let dir = tempfile::tempdir().unwrap();
    let mut wallet = tollgate_module_basic_rust::wallet::TollWallet::new(
        [0u8; 64],
        vec![],
        dir.path().to_path_buf(),
    );

    wallet.ensure_mint("https://mint.example").await.unwrap();
    wallet
        .ensure_mint("HTTPS://Mint.Example/")
        .await
        .expect("alias spelling must resolve to the registered wallet");
    assert_eq!(
        wallet.get_balance_by_mint().await.unwrap().len(),
        1,
        "alias spelling must not fork the wallet map"
    );

    let err = wallet
        .check_mint_quote_state("HTTPS://Mint.Example/", "nonexistent")
        .await
        .expect_err("unknown quote must error");
    assert!(
        !matches!(
            err,
            tollgate_module_basic_rust::error::WalletError::WalletNotFound(_)
        ),
        "alias spelling resolved past the wallet map, got {err:?}"
    );
}

/// PR #22 r4070018376 (P1): an invoice paid just before expiry — polled
/// after it — must remain settleable. The pre-fix `ungranted()` filter
/// excluded expired records forever, so the customer paid and never got
/// a session.
#[tokio::test]
async fn expired_ungranted_quotes_stay_visible_to_settlement() {
    let dir = tempfile::tempdir().unwrap();
    let store = QuoteStore::load(dir.path());

    let mut expired = quote_record("paid-late");
    expired.expiry = now_secs() - 1;
    store.upsert(expired).await.unwrap();

    let pending = store.ungranted().await;
    assert!(
        pending.iter().any(|q| q.quote == "paid-late"),
        "expired-but-ungranted records must reach settlement"
    );
}

struct FakePortal {
    granted: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl tollgate_module_basic_rust::portal::CaptivePortal for FakePortal {
    async fn grant_access(
        &self,
        mac: &str,
    ) -> Result<(), tollgate_module_basic_rust::error::AppError> {
        self.granted.lock().unwrap().push(mac.to_string());
        Ok(())
    }
    async fn revoke_access(
        &self,
        _mac: &str,
    ) -> Result<(), tollgate_module_basic_rust::error::AppError> {
        Ok(())
    }
    async fn poll_usage(
        &self,
        _mac: &str,
    ) -> Result<(u64, u64), tollgate_module_basic_rust::error::AppError> {
        Ok((0, 0))
    }
    async fn is_authenticated(&self, _mac: &str) -> bool {
        false
    }
}

/// PR #22 r4070018414 (P2): settlement must use the pricing terms frozen
/// into the quote at creation, not a re-derivation from the (possibly
/// changed) config — a config change + restart while a quote is payable
/// used to grant a different product than the portal displayed.
#[tokio::test]
async fn settlement_uses_pricing_terms_frozen_at_creation() {
    use tollgate_module_basic_rust::lightning_quotes::{settle_quote, SettleOutcome};

    let cfg_dir = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(QuoteStore::load(dir.path()));

    // Quote created under: metric "bytes", allotment 999. Config NOW says
    // metric "time", price 1 sat/step, step_size 100 → re-derivation
    // would grant 1000 "time" units instead of the paid 999 "bytes".
    let mut rec = quote_record("priced-then");
    rec.minted = true;
    rec.allotment = 999;
    rec.metric = "bytes".to_string();
    store.upsert(rec).await.unwrap();

    let config = tollgate_module_basic_rust::config::Config {
        metric: "time".to_string(),
        step_size: 100,
        ..tollgate_module_basic_rust::config::Config::default()
    };

    let wallet = tollgate_module_basic_rust::wallet::TollWallet::new(
        [0u8; 64],
        vec![],
        dir.path().to_path_buf(),
    );
    let sessions =
        tokio::sync::Mutex::new(tollgate_module_basic_rust::session::SessionManager::new());
    let portal = FakePortal {
        granted: std::sync::Mutex::new(vec![]),
    };

    let outcome = settle_quote(
        store.clone(),
        &wallet,
        &sessions,
        &portal,
        &config,
        cfg_dir.path(),
        store.get("priced-then").await.unwrap(),
    )
    .await;

    assert_eq!(outcome, SettleOutcome::Granted { allotment: 999 });
    let guard = sessions.lock().await;
    let session = guard.get_session("aa:bb:cc:dd:ee:ff").unwrap();
    assert_eq!(session.allotment, 999, "stored allotment must win");
    assert_eq!(session.metric, "bytes", "stored metric must win");
    // Codex P2 on #68 (r8): the settled grant id is forgotten on the spot
    // (memory AND disk) so it cannot resurrect as a permanent tombstone.
    assert!(
        !guard.has_grant("aa:bb:cc:dd:ee:ff", "ln:priced-then"),
        "settled ln grant id must be forgotten after the settle marker"
    );
    let reloaded =
        tollgate_module_basic_rust::session::SessionManager::load_from_disk(cfg_dir.path());
    assert!(
        !reloaded.has_grant("aa:bb:cc:dd:ee:ff", "ln:priced-then"),
        "the forget must be durable, not just in-memory"
    );
}

/// PR #22 r4070018400 / PR #23 r4070120831: the monitor sweeps every 5s;
/// a rewrite on every tick is ~17k flash writes/day on OpenWrt while
/// idle. A sweep that removes nothing must not touch the file.
#[tokio::test]
async fn sweep_touches_nothing_when_no_record_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let store = QuoteStore::load(dir.path());
    store.upsert(quote_record("live")).await.unwrap();

    let path = dir.path().join(QUOTES_FILE);
    let before = std::fs::metadata(&path).unwrap();
    let content_before = std::fs::read(&path).unwrap();

    // Exceed the kernel's coarse timestamp granularity so a rewrite
    // would be observable in mtime.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    for _ in 0..3 {
        store.sweep().await;
    }

    let after = std::fs::metadata(&path).unwrap();
    assert_eq!(
        before.modified().unwrap(),
        after.modified().unwrap(),
        "no-op sweep must not rewrite the quote file"
    );
    assert_eq!(content_before, std::fs::read(&path).unwrap());

    // A sweep that DOES remove a terminal record still persists.
    let mut expired_granted = quote_record("done");
    expired_granted.expiry = now_secs() - 1;
    expired_granted.session_granted = true;
    store.upsert(expired_granted).await.unwrap();
    store.sweep().await;
    assert!(store.get("done").await.is_none());
}

/// PR #22 r4070018369 (P1): the quote marker must not advance until the
/// session grant is durably recoverable. Pre-fix, a session save within
/// the previous 5s made the debounced `save_to_disk` return Ok without
/// writing — settle persisted `allotment_added = true` and a "power
/// loss" lost the paid session while recovery skipped re-adding it.
#[tokio::test]
async fn session_grant_survives_power_loss_despite_open_debounce_window() {
    use tollgate_module_basic_rust::lightning_quotes::{settle_quote, SettleOutcome};

    let cfg_dir = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(QuoteStore::load(dir.path()));

    // Open the debounce window: a session write happened <5s ago, so a
    // debounced save is a no-op.
    let sessions =
        tokio::sync::Mutex::new(tollgate_module_basic_rust::session::SessionManager::new());
    sessions.lock().await.save_to_disk(cfg_dir.path()).unwrap();

    let mut rec = quote_record("durable-grant");
    rec.minted = true;
    store.upsert(rec).await.unwrap();

    let config = tollgate_module_basic_rust::config::Config::default();
    let wallet = tollgate_module_basic_rust::wallet::TollWallet::new(
        [0u8; 64],
        vec![],
        dir.path().to_path_buf(),
    );
    let portal = FakePortal {
        granted: std::sync::Mutex::new(vec![]),
    };

    let outcome = settle_quote(
        store.clone(),
        &wallet,
        &sessions,
        &portal,
        &config,
        cfg_dir.path(),
        store.get("durable-grant").await.unwrap(),
    )
    .await;
    assert_eq!(
        outcome,
        SettleOutcome::Granted {
            allotment: 10 * config.step_size
        }
    );

    // "Power loss": nothing survives but the files on disk.
    drop(sessions);
    drop(store);
    let reloaded =
        tollgate_module_basic_rust::session::SessionManager::load_from_disk(cfg_dir.path());
    let session = reloaded
        .get_session("aa:bb:cc:dd:ee:ff")
        .expect("paid session must be durable before the quote marker advances");
    assert_eq!(session.allotment, 10 * config.step_size);
}

/// PR #23 r4070120800 (P1): a crash after sessions.json is written but
/// before the quote-marker upsert must not double-apply the allotment on
/// recovery. The `ln:<quote>` grant key inside the session record is the
/// durable idempotency witness.
#[tokio::test]
async fn crash_between_session_flush_and_quote_marker_does_not_double_grant() {
    use tollgate_module_basic_rust::lightning_quotes::{settle_quote, SettleOutcome};

    let cfg_dir = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(QuoteStore::load(dir.path()));

    // Quote still says allotment_added=false (the marker upsert "crashed").
    let mut rec = quote_record("dq");
    rec.minted = true;
    rec.allotment = 999;
    rec.metric = "bytes".to_string();
    store.upsert(rec).await.unwrap();

    // ...but the session flush landed, carrying the grant key. Seeded as
    // raw JSON so the pre-fix loader (which drops the unknown field)
    // exercises the same scenario.
    let now = now_secs();
    let seeded = serde_json::json!([{
        "mac": "aa:bb:cc:dd:ee:ff",
        "allotment": 999,
        "used": 0,
        "metric": "bytes",
        "expiry": now + 3600,
        "granted_at": now,
        "last_grant_id": "ln:dq",
    }]);
    std::fs::write(
        cfg_dir.path().join("sessions.json"),
        serde_json::to_string_pretty(&seeded).unwrap(),
    )
    .unwrap();

    let recovered = tokio::sync::Mutex::new(
        tollgate_module_basic_rust::session::SessionManager::load_from_disk(cfg_dir.path()),
    );
    let config = tollgate_module_basic_rust::config::Config::default();
    let wallet = tollgate_module_basic_rust::wallet::TollWallet::new(
        [0u8; 64],
        vec![],
        dir.path().to_path_buf(),
    );
    let portal = FakePortal {
        granted: std::sync::Mutex::new(vec![]),
    };

    let outcome = settle_quote(
        store.clone(),
        &wallet,
        &recovered,
        &portal,
        &config,
        cfg_dir.path(),
        store.get("dq").await.unwrap(),
    )
    .await;
    assert_eq!(outcome, SettleOutcome::Granted { allotment: 999 });

    let guard = recovered.lock().await;
    let session = guard.get_session("aa:bb:cc:dd:ee:ff").unwrap();
    assert_eq!(
        session.allotment, 999,
        "recovery must not re-apply an allotment that already reached sessions.json"
    );
}

/// Codex P1 on #68 (round 10): a tombstoned ln grant id with NO live
/// session (the allotment was applied, the session then expired) must
/// settle WITHOUT reopening the gate — an open gate with no session is
/// indefinite free access.
#[tokio::test]
async fn tombstoned_quote_settles_without_reopening_the_gate() {
    use tollgate_module_basic_rust::lightning_quotes::{settle_quote, SettleOutcome};
    use tollgate_module_basic_rust::session::SessionManager;

    let cfg_dir = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(QuoteStore::load(dir.path()));

    let mut rec = quote_record("tomb-ln");
    rec.minted = true;
    rec.allotment = 500;
    rec.metric = "bytes".to_string();
    // DELIVERED shape: the gate opened once (session_granted was already
    // true when the settle retried after the session expired).
    rec.session_granted = true;
    store.upsert(rec).await.unwrap();

    // The quote's grant was once applied; the session then EXPIRED and
    // was saved away — only a tombstone carries the id now.
    {
        let mut sm = SessionManager::new();
        sm.apply_grant_once("aa:bb:cc:dd:ee:ff", 500, "bytes", 3600, "ln:tomb-ln");
        if let Some(s) = sm.sessions.get_mut("aa:bb:cc:dd:ee:ff") {
            s.expiry = 1;
        }
        sm.save_now(cfg_dir.path()).unwrap();
    }
    let sessions = tokio::sync::Mutex::new(SessionManager::load_from_disk(cfg_dir.path()));
    let portal = FakePortal {
        granted: std::sync::Mutex::new(vec![]),
    };

    let config = tollgate_module_basic_rust::config::Config::default();
    let wallet = tollgate_module_basic_rust::wallet::TollWallet::new(
        [0u8; 64],
        vec![],
        dir.path().to_path_buf(),
    );
    let outcome = settle_quote(
        store.clone(),
        &wallet,
        &sessions,
        &portal,
        &config,
        cfg_dir.path(),
        store.get("tomb-ln").await.unwrap(),
    )
    .await;

    assert_eq!(outcome, SettleOutcome::Granted { allotment: 500 });
    assert!(
        portal.granted.lock().unwrap().is_empty(),
        "no gate may open for a quote with no live session"
    );
    let settled = store.get("tomb-ln").await.unwrap();
    assert!(settled.session_granted, "the quote still terminalizes");
}

/// Codex P1 on #68 (round 12): UNDELIVERED credit — the allotment was
/// applied but the gate never opened (grant_access failures outlived
/// the session). Terminalizing would eat the paid credit: the grant
/// must be RECREATED (fresh session) and the gate opened for it.
#[tokio::test]
async fn undelivered_tombstoned_quote_recreates_the_grant() {
    use tollgate_module_basic_rust::lightning_quotes::{settle_quote, SettleOutcome};
    use tollgate_module_basic_rust::session::SessionManager;

    let cfg_dir = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(QuoteStore::load(dir.path()));

    let mut rec = quote_record("undelivered-ln");
    rec.minted = true;
    rec.allotment = 500;
    rec.metric = "bytes".to_string();
    // session_granted stays FALSE — the gate never opened.
    store.upsert(rec).await.unwrap();

    {
        let mut sm = SessionManager::new();
        sm.apply_grant_once("aa:bb:cc:dd:ee:ff", 500, "bytes", 3600, "ln:undelivered-ln");
        if let Some(s) = sm.sessions.get_mut("aa:bb:cc:dd:ee:ff") {
            s.expiry = 1;
        }
        sm.save_now(cfg_dir.path()).unwrap();
    }
    let sessions = tokio::sync::Mutex::new(SessionManager::load_from_disk(cfg_dir.path()));
    let portal = FakePortal {
        granted: std::sync::Mutex::new(vec![]),
    };

    let config = tollgate_module_basic_rust::config::Config::default();
    let wallet = tollgate_module_basic_rust::wallet::TollWallet::new(
        [0u8; 64],
        vec![],
        dir.path().to_path_buf(),
    );
    let outcome = settle_quote(
        store.clone(),
        &wallet,
        &sessions,
        &portal,
        &config,
        cfg_dir.path(),
        store.get("undelivered-ln").await.unwrap(),
    )
    .await;

    assert_eq!(outcome, SettleOutcome::Granted { allotment: 500 });
    assert_eq!(
        portal.granted.lock().unwrap().as_slice(),
        ["aa:bb:cc:dd:ee:ff"],
        "the recreated grant opens the gate"
    );
    {
        let sm = sessions.lock().await;
        assert!(
            sm.is_active("aa:bb:cc:dd:ee:ff"),
            "the paid credit is a live session again"
        );
    }
}

/// Codex P1 on #68 (round 13): the undelivered-grant recreation must
/// REPLACE an expired-but-still-in-memory session, not extend it —
/// add_allotment on the dead record doubled the purchased credit.
#[tokio::test]
async fn undelivered_recreation_replaces_the_expired_record() {
    use tollgate_module_basic_rust::lightning_quotes::{settle_quote, SettleOutcome};
    use tollgate_module_basic_rust::session::SessionManager;

    let cfg_dir = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(QuoteStore::load(dir.path()));

    let mut rec = quote_record("replace-ln");
    rec.minted = true;
    rec.allotment = 500;
    rec.metric = "bytes".to_string();
    store.upsert(rec).await.unwrap();

    // Expired record STILL IN MEMORY (monitor has not cleaned it yet):
    // the tombstone id answers has_grant, is_active is false.
    let mut sm = SessionManager::new();
    sm.apply_grant_once("aa:bb:cc:dd:ee:ff", 500, "bytes", 3600, "ln:replace-ln");
    if let Some(s) = sm.sessions.get_mut("aa:bb:cc:dd:ee:ff") {
        s.expiry = 1;
    }
    let sessions = tokio::sync::Mutex::new(sm);
    let portal = FakePortal {
        granted: std::sync::Mutex::new(vec![]),
    };

    let config = tollgate_module_basic_rust::config::Config::default();
    let wallet = tollgate_module_basic_rust::wallet::TollWallet::new(
        [0u8; 64],
        vec![],
        dir.path().to_path_buf(),
    );
    let outcome = settle_quote(
        store.clone(),
        &wallet,
        &sessions,
        &portal,
        &config,
        cfg_dir.path(),
        store.get("replace-ln").await.unwrap(),
    )
    .await;

    assert_eq!(outcome, SettleOutcome::Granted { allotment: 500 });
    {
        let sm = sessions.lock().await;
        let s = sm.get_session("aa:bb:cc:dd:ee:ff").expect("live session");
        assert_eq!(
            s.allotment, 500,
            "the recreated grant must REPLACE the expired record, not extend it"
        );
        assert!(sm.is_active("aa:bb:cc:dd:ee:ff"));
    }
    assert_eq!(
        portal.granted.lock().unwrap().as_slice(),
        ["aa:bb:cc:dd:ee:ff"]
    );
}

/// Codex P1 on #68 (round 14): with TWO undelivered tombstoned quotes
/// for one MAC, recreating the first makes the MAC active — settling the
/// second must still deliver ITS allotment (extend the sibling), not
/// terminalize it as "delivered".
#[tokio::test]
async fn second_undelivered_quote_extends_the_recreated_sibling() {
    use tollgate_module_basic_rust::lightning_quotes::{settle_quote, SettleOutcome};
    use tollgate_module_basic_rust::session::SessionManager;

    let cfg_dir = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(QuoteStore::load(dir.path()));

    for (q, amt) in [("sib-a", 300u64), ("sib-b", 500u64)] {
        let mut rec = quote_record(q);
        rec.minted = true;
        rec.allotment = amt;
        rec.metric = "bytes".to_string();
        store.upsert(rec).await.unwrap();
    }

    // Both quotes' grants were applied once; both sessions expired away
    // (tombstones on disk, no live session).
    {
        let mut sm = SessionManager::new();
        sm.apply_grant_once("aa:bb:cc:dd:ee:ff", 300, "bytes", 3600, "ln:sib-a");
        sm.apply_grant_once("aa:bb:cc:dd:ee:ff", 500, "bytes", 3600, "ln:sib-b");
        if let Some(s) = sm.sessions.get_mut("aa:bb:cc:dd:ee:ff") {
            s.expiry = 1;
        }
        sm.save_now(cfg_dir.path()).unwrap();
    }
    let sessions = tokio::sync::Mutex::new(SessionManager::load_from_disk(cfg_dir.path()));
    let portal = FakePortal {
        granted: std::sync::Mutex::new(vec![]),
    };
    let config = tollgate_module_basic_rust::config::Config::default();
    let wallet = tollgate_module_basic_rust::wallet::TollWallet::new(
        [0u8; 64],
        vec![],
        dir.path().to_path_buf(),
    );

    // Settle A: recreates (replaces) — 300.
    let out = settle_quote(
        store.clone(),
        &wallet,
        &sessions,
        &portal,
        &config,
        cfg_dir.path(),
        store.get("sib-a").await.unwrap(),
    )
    .await;
    assert_eq!(out, SettleOutcome::Granted { allotment: 300 });

    // Settle B: the MAC is now ACTIVE from A — B must still deliver its
    // own allotment (extend the sibling), never terminalize as delivered.
    let out = settle_quote(
        store.clone(),
        &wallet,
        &sessions,
        &portal,
        &config,
        cfg_dir.path(),
        store.get("sib-b").await.unwrap(),
    )
    .await;
    assert_eq!(out, SettleOutcome::Granted { allotment: 500 });
    {
        let sm = sessions.lock().await;
        let s = sm.get_session("aa:bb:cc:dd:ee:ff").expect("live session");
        assert_eq!(
            s.allotment, 800,
            "both paid quotes' credit is live (300 + 500)"
        );
    }
}

/// Codex P2 on #68, round 17: the terminal sweep needs `settled()` to
/// expose session_granted records — `ungranted()` excludes them, so a
/// crash between the durable settle marker and the forget left the ln
/// grant id behind forever (a permanent flash-rewritten tombstone).
#[tokio::test]
async fn settled_exposes_terminal_quotes_for_the_grant_sweep() {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let store = QuoteStore::load(tmp.path());
    let granted = LightningQuoteRecord {
        quote: "q-granted".to_string(),
        mint_url: "https://m.example".to_string(),
        mac: "aa:bb:cc:dd:ee:30".to_string(),
        amount_sat: 5,
        created_at: 1,
        expiry: 1_800_000_000,
        minted: true,
        allotment: 5000,
        metric: "bytes".to_string(),
        allotment_added: true,
        session_granted: true,
    };
    let open = LightningQuoteRecord {
        quote: "q-open".to_string(),
        mint_url: "https://m.example".to_string(),
        mac: "aa:bb:cc:dd:ee:31".to_string(),
        amount_sat: 5,
        created_at: 1,
        expiry: 1_800_000_000,
        minted: false,
        allotment: 0,
        metric: "bytes".to_string(),
        allotment_added: false,
        session_granted: false,
    };
    store.upsert(granted).await.expect("seed granted");
    store.upsert(open).await.expect("seed open");
    let settled = store.settled().await;
    let ids: Vec<&str> = settled.iter().map(|q| q.quote.as_str()).collect();
    assert_eq!(
        ids,
        vec!["q-granted"],
        "only terminal records — the sweep must not touch open quotes"
    );
}
