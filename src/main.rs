//! tollgate-module-basic-rust — main entry point.

use std::sync::Arc;
use tollgate_module_basic_rust::{
    cli, config, http, identity, lightning_quotes, migration, monitor, payment_journal,
    portal::{self, CaptivePortal},
    session, tracing_setup, wallet, wireless,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// One payment-journal reconciliation pass: decide undecided payments and
/// grant what customers are owed. Shared by the startup run and the
/// periodic re-check.
async fn reconcile_payments_once(state: &Arc<http::AppState>) {
    let cfg_dir = config::config_dir();
    // Codex P1 on #43 (thread 4141963797): `ensure_mint` can fail at boot
    // (e.g. saga recovery contacts an unavailable mint), leaving no wallet
    // registered for the mint — undecided payments for it would then hit
    // `WalletNotFound` on every pass and stay undecided forever. The 30s
    // mint-retry loop only covers mints in the CURRENT config and only
    // while some configured mint is failing; retry wallet init here for
    // every undecided entry's PERSISTED mint before its proofs are queried
    // (bounded: one attempt per pass — `ensure_mint` is idempotent and a
    // map lookup once registered).
    {
        let journal = payment_journal::read_journal(&cfg_dir);
        let folded = payment_journal::fold_last(&journal);
        // Sweep grant ids whose journal entries are already TERMINAL
        // (Codex P2 on #68, round 12): a crash between the terminal
        // append and the forget/save sequence left the id in
        // sessions.json with nothing ever reconciling it again — it
        // would resurrect as a permanent tombstone when its session
        // goes. The pass is idempotent and cheap (no-op once clean).
        let terminal_ids: Vec<String> = folded
            .values()
            .filter(|e| !e.phase.needs_reconciliation())
            .map(|e| e.id.clone())
            .collect();
        if !terminal_ids.is_empty() {
            let mut sessions = state.sessions.lock().await;
            // Save only when the sweep actually changed durable state —
            // a normal journal keeps terminal entries forever, and an
            // unconditional save would rewrite sessions.json every 60s
            // for as long as any payment stays undecided (Codex P2 on
            // #68, round 13).
            if sessions.forget_grants(terminal_ids) {
                if let Err(e) = sessions.save_now(&cfg_dir) {
                    tracing::warn!(error = %e, "grant-cleanup sweep save failed; debounced save will retry");
                }
            }
        }
        let mut undecided_mints: Vec<String> = folded
            .values()
            .filter(|e| e.phase.needs_reconciliation())
            .map(|e| e.mint.clone())
            .collect();
        undecided_mints.sort();
        undecided_mints.dedup();
        if !undecided_mints.is_empty() {
            let mut w = state.wallet.write().await;
            if let Some(wallet) = w.as_mut() {
                for mint in &undecided_mints {
                    // Failure logs and leaves the entries undecided — the
                    // next pass retries. MintNotAccepted (the entry's mint
                    // left the config after intent time) surfaces here
                    // loudly: that payment needs an operator decision.
                    if let Err(e) = wallet.ensure_mint(mint).await {
                        tracing::warn!(
                            mint,
                            error = %e,
                            "payment reconciliation: wallet init retry failed for an undecided entry's mint"
                        );
                    }
                }
            }
        }
    }
    let (report, grants) = {
        let w = state.wallet.read().await;
        let Some(wallet) = w.as_ref() else { return };
        payment_journal::reconcile(&cfg_dir, wallet).await
    };
    for (entry, amount_sat) in grants {
        // CLI fund entries (#46) owe no session/gate: the value lands in
        // the wallet via the same saga recovery; the operator sees the
        // balance. Advance the journal and continue.
        if entry.mac == payment_journal::CLI_FUND_MAC {
            match payment_journal::append_entry(
                &cfg_dir,
                &payment_journal::PaymentEntry {
                    phase: payment_journal::PaymentPhase::ReconcileSpent { amount_sat },
                    ..entry.clone()
                },
            ) {
                Ok(()) => tracing::info!(
                    amount_sat,
                    "reconciled CLI fund: value recovered into the wallet (no session owed)"
                ),
                Err(e) => tracing::error!(
                    error = %e,
                    "CRITICAL: terminal journal append failed for a reconciled CLI fund — entry stays undecided and re-reconciles next pass"
                ),
            }
            continue;
        }
        apply_reconciled_grant(
            state,
            &cfg_dir,
            &entry,
            amount_sat,
            granted_pending_terminal(),
        )
        .await;
    }
    if report.granted_sessions + report.closed_unspent + report.zero_steps + report.undecided > 0 {
        tracing::info!(
            granted = report.granted_sessions,
            closed_unspent = report.closed_unspent,
            zero_steps = report.zero_steps,
            undecided = report.undecided,
            "payment journal reconciled"
        );
    }
}

/// Entry ids whose reconciled grant (session + gate) was applied but whose
/// terminal `ReconcileSpent` append failed (Codex P1 on #43, thread
/// 4141963821): later passes re-run ONLY the append — re-granting would
/// reset the session's usage/expiry on every pass while the append keeps
/// failing. Process-lifetime, not durable: after a restart at most one
/// idempotent re-grant happens before the set repopulates; the journal
/// stays the authority.
fn granted_pending_terminal() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static SET: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    SET.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// Apply one reconciled grant: durable session, gate open, then the
/// terminal `ReconcileSpent` append — treating an append failure as
/// actionable instead of discarding it (Codex P1 on #43, thread
/// 4141963821). A discarded append error would leave the entry undecided
/// forever while the 60s loop keeps re-granting, resetting the session's
/// usage/expiry each pass. The first failure records the entry in
/// `granted_pending_terminal`; later passes skip the session/gate
/// re-grant and retry ONLY the append until it lands.
async fn apply_reconciled_grant(
    state: &Arc<http::AppState>,
    cfg_dir: &std::path::Path,
    entry: &payment_journal::PaymentEntry,
    amount_sat: u64,
    granted_pending_terminal: &std::sync::Mutex<std::collections::HashSet<String>>,
) {
    // Grant from the pricing facts frozen at intent time (Codex P2 on
    // #43), not current config.
    let steps = amount_sat / entry.price_per_step.max(1);
    let allotment = steps * entry.step_size.max(1);
    let already_granted = granted_pending_terminal.lock().unwrap().contains(&entry.id);
    if !already_granted {
        let grant_applied_durable;
        {
            let mut sessions = state.sessions.lock().await;
            // Snapshot BEFORE granting: on a failed durable save the
            // ENTIRE prior state is restored (Codex P1 on #68) — leaving
            // the granted session in memory without its idempotency key
            // would let the monitor's next usage-tick persist it keyless,
            // and a restart would replenish it again.
            let prior = sessions.snapshot_session(&entry.mac);
            // apply_grant_once (Codex P1 on #58, round 2): the grant id
            // is durable in sessions.json, so a restart between the
            // grant and the terminal append recognizes the applied
            // grant instead of re-creating the session (used=0, fresh
            // expiry — repeated restarts replenished one token's
            // access). Boundary: multiple undecided payments for one MAC
            // need the durable multi-grant ledger (#63).
            grant_applied_durable =
                sessions.apply_grant_once(&entry.mac, allotment, &entry.metric, 3600, &entry.id);
            if grant_applied_durable {
                // save_now: durable before the terminal journal append may
                // advance — debounced save returns Ok without writing (Codex
                // P1 on #43).
                if let Err(e) = sessions.save_now(cfg_dir) {
                    let changed = sessions.instance_of(&entry.mac);
                    sessions.rollback_session(&entry.mac, changed, prior);
                    tracing::error!(mac = %entry.mac, error = %e, "CRITICAL: reconciled session not durable — rolled back, leaving payment undecided for retry");
                    return;
                }
            }
        }
        // Gate handling differs by which durable state answers:
        // - fresh grant this pass → open the gate (normal path);
        // - live session already carries the grant (restart case) → the
        //   session is preserved untouched, but the portal/nftables
        //   state died with the old process and nothing re-opens it for
        //   loaded sessions — re-open idempotently (Codex P1 on #68)
        //   BEFORE the terminal append closes recovery;
        // - only a TOMBSTONE answers (the session expired while the
        //   append was broken) → nothing to give access to; retry only
        //   the append (re-opening the gate would grant free access
        //   with no session behind it — Codex P1 on #68, round 6).
        // (already_granted from the in-memory set is the same-boot
        // append-only retry: the gate is known open in THIS process.)
        // GRANT-level, not MAC-level (round 16, mirroring the Lightning
        // path's round 14): an active session from a SIBLING payment must
        // not count as delivery of THIS grant — has_live_grant requires
        // the live session to carry this entry's id. Expired-but-loaded
        // records fail it too (r8) and take the tombstone paths below.
        let this_grant_live = state
            .sessions
            .lock()
            .await
            .has_live_grant(&entry.mac, &entry.id);
        if this_grant_live || grant_applied_durable {
            // The gate is opened where the grant's session is delivered. A
            // rebind may have carried it away from the address the payment
            // was made from; opening it there would be an open gate with no
            // session behind it.
            let gate_mac = state
                .sessions
                .lock()
                .await
                .grant_address(&entry.mac, &entry.id)
                .unwrap_or_else(|| entry.mac.clone());
            if let Err(e) =
                monitor::open_paid_gate(&state.sessions, state.portal.as_ref(), &gate_mac).await
            {
                // A failed gate (re-)open must NOT terminalize: the paid
                // customer would stay blocked with recovery closed. Return
                // undecided — the durable grant id makes the next pass safe
                // (session preserved, only the gate retried). This is the
                // reconcile-path half of the gate-pending family (#64) and
                // the live path's own contract (gate failure → re-mark,
                // never settle).
                tracing::warn!(mac = %entry.mac, error = %e, "gate open after payment reconcile failed — staying undecided for retry");
                return;
            }
            if !entry.gate_opened {
                // Durably record DELIVERY (Codex P1 on #68, round 15):
                // if gate failures later outlive the session, the
                // tombstone path must distinguish delivered-then-expired
                // (terminalize) from UNDELIVERED credit (recreate).
                let _ = payment_journal::append_entry(
                    cfg_dir,
                    &payment_journal::PaymentEntry {
                        gate_opened: true,
                        ..entry.clone()
                    },
                );
            }
        } else if !entry.gate_opened {
            // Tombstone-only AND never delivered: the grant expired while
            // the gate kept failing — recreate it (same contract as the
            // Lightning path, round 14/15): fresh session carrying the id,
            // durable, gate opened, and only then terminalize.
            let mut sessions = state.sessions.lock().await;
            let prior = sessions.snapshot_session(&entry.mac);
            // add_allotment (not apply_grant_once): a live SIBLING session
            // is EXTENDED additively — replacing it would discard the
            // sibling's paid allotment. The tombstone is deliberately NOT
            // forgotten upfront: it survives a failed (rolled-back)
            // recreation so the next pass still recognizes the payment
            // as applied — an upfront forget made the retry path treat
            // it as new and REPLACE the sibling (Codex P1 on #68, r17).
            // The terminal forget below clears it once durable.
            sessions.add_allotment(&entry.mac, &entry.metric, allotment, 3600, Some(&entry.id));
            match sessions.save_now(cfg_dir) {
                Ok(()) => {}
                Err(e) => {
                    let changed = sessions.instance_of(&entry.mac);
                    sessions.rollback_session(&entry.mac, changed, prior);
                    tracing::warn!(mac = %entry.mac, error = %e, "undelivered-grant recreation not durable; retrying next pass");
                    return;
                }
            }
            // The session lock is not held while the gate is asked.
            drop(sessions);
            if let Err(e) =
                monitor::open_paid_gate(&state.sessions, state.portal.as_ref(), &entry.mac).await
            {
                tracing::warn!(mac = %entry.mac, error = %e, "gate open for the recreated grant failed; retrying next pass");
                return;
            }
            let _ = payment_journal::append_entry(
                cfg_dir,
                &payment_journal::PaymentEntry {
                    gate_opened: true,
                    ..entry.clone()
                },
            );
            tracing::info!(mac = %entry.mac, "recreated an undelivered grant that expired during gate failures");
        }
        if grant_applied_durable {
            tracing::info!(
                mac = %entry.mac,
                allotment,
                amount_sat,
                "reconciled payment: session granted for a previously-undecided outcome"
            );
        }
    }
    // Terminal append AFTER the granted session is durable (Codex P1 on
    // #43): a crash before this leaves the entry reconcilable again —
    // the same-MAC session overwrite makes the re-grant idempotent.
    match payment_journal::append_entry(
        cfg_dir,
        &payment_journal::PaymentEntry {
            phase: payment_journal::PaymentPhase::ReconcileSpent { amount_sat },
            ..entry.clone()
        },
    ) {
        Ok(()) => {
            granted_pending_terminal.lock().unwrap().remove(&entry.id);
            // The journal is terminal: the grant tombstone has served its
            // purpose — drop it so the set stays bounded by in-flight
            // failures (Codex P1 on #68, round 6).
            let mut sessions = state.sessions.lock().await;
            sessions.forget_grants([&entry.id]);
            // Durable now, not debounced: a crash before the next save
            // would reload the id from sessions.json and later resurrect
            // it as a permanent tombstone (Codex P2 on #68, r8).
            if let Err(e) = sessions.save_now(cfg_dir) {
                tracing::warn!(error = %e, "session save after grant cleanup failed; debounced save will retry");
            }
        }
        Err(e) => {
            granted_pending_terminal
                .lock()
                .unwrap()
                .insert(entry.id.clone());
            tracing::error!(
                id = %entry.id,
                mac = %entry.mac,
                error = %e,
                "CRITICAL: terminal journal append failed after the reconciled grant was applied — retrying the append only (no session reset) on the next pass"
            );
        }
    }
}

#[tokio::main]
async fn main() {
    // Multi-call dispatch: no argv args => run the server (this binary is
    // installed as /usr/bin/tollgate-wrt); any args => behave as the
    // `tollgate` operator CLI (a /usr/bin/tollgate symlink points here).
    // Must run before tracing/server init so client mode never touches the
    // socket, the wallet, or the log subscriber.
    let argv: Vec<String> = std::env::args().collect();
    if argv.len() > 1 {
        std::process::exit(cli::client::run(&argv).await);
    }

    // Initialize tracing — must happen before anything else
    tracing_setup::init();

    tracing::info!("RunInitialProbe: tollgate-module-basic-rust v{VERSION} starting");

    // Load config (Go parity: a missing/empty/broken config.json is created
    // from defaults on first boot — EnsureDefaultConfig).
    let config_obj = config::ensure_default_config().unwrap_or_else(|e| {
        tracing::warn!(error = %e, "config ensure failed, using built-in defaults");
        config::Config::new_default()
    });
    tracing::info!(
        metric = %config_obj.metric,
        mints = config_obj.accepted_mints.len(),
        "config loaded"
    );

    // Load or generate merchant identity
    let identity = identity::MerchantIdentity::load_or_generate()
        .expect("failed to load/generate merchant identity");
    tracing::info!(pubkey = %identity.pubkey_hex(), "merchant identity loaded");

    // Load or generate wallet seed
    let db_dir = config::config_dir();
    let seed_path = db_dir.join("wallet_seed.bin");
    if let Some(parent) = seed_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // First-boot gonuts → CDK migration (value-retaining, #12)
    let migration = migration::FirstBootMigration::new(&db_dir);
    let mut export_outcome = migration::ExportOutcome::NotRun;
    if migration.should_run() {
        tracing::info!("detected gonuts bbolt wallet, attempting auto-migration");
        let export_tool = std::env::var("GONUTS_EXPORT_PATH")
            .unwrap_or_else(|_| "/usr/bin/gonuts-export".to_string());
        let exported = tokio::process::Command::new(&export_tool)
            .arg(&migration.old_db)
            .arg(&migration.tokens_file)
            .output()
            .await;
        match exported {
            Ok(o) if o.status.success() => {
                tracing::info!(tokens_file = %migration.tokens_file.display(), "gonuts-export completed");
                export_outcome = migration::ExportOutcome::Succeeded;
            }
            Ok(o) => {
                tracing::error!(
                    stderr = String::from_utf8_lossy(&o.stderr).to_string(),
                    "gonuts-export failed; tokens not imported this boot (wallet.db retained)"
                );
                export_outcome = migration::ExportOutcome::Failed;
            }
            Err(e) => {
                // Spawn failure = nothing touched tokens.jsonl this boot, so a
                // manually exported file (MIGRATION.md) stays importable.
                tracing::error!(error = %e, export_tool = %export_tool, "gonuts-export not found; manual: gonuts-export wallet.db tokens.jsonl — migration will retry next boot (wallet.db retained)");
            }
        }
    }

    let seed = match wallet::TollWallet::load_or_create_seed(&seed_path).await {
        Ok(seed) => seed,
        Err(e) => {
            // Remediation guidance is in the error log emitted by
            // load_or_create_seed (seed/mnemonic mismatch or corruption).
            tracing::error!(error = %e, "refusing to start with an unsafe wallet seed state");
            std::process::exit(1);
        }
    };

    // Build wallet with accepted mints from config
    let mint_urls: Vec<String> = config_obj
        .accepted_mints
        .iter()
        .map(|m| m.url.clone())
        .collect();
    let verifier = Arc::new(wallet::verify::TokenVerifier::new(mint_urls.clone()));
    let mint_urls_for_retry = mint_urls.clone();
    let rate_limiter = Arc::new(tollgate_module_basic_rust::rate_limiter::RateLimiter::from_env());
    let mut toll_wallet = wallet::TollWallet::new(seed, mint_urls, db_dir.clone());
    for mint in &config_obj.accepted_mints {
        match toll_wallet.ensure_mint(&mint.url).await {
            Ok(()) => tracing::info!(mint = %mint.url, "wallet registered for mint"),
            Err(e) => tracing::warn!(mint = %mint.url, error = %e, "failed to register mint"),
        }
    }

    if migration::should_import_tokens(
        migration.should_run(),
        migration.tokens_file.exists(),
        export_outcome,
    ) {
        match migration.import_tokens(&toll_wallet).await {
            Ok(summary) => {
                tracing::info!(
                    imported_sat = summary.imported,
                    failed = summary.failed,
                    skipped_already_imported = summary.skipped_already_imported,
                    pending = summary.pending,
                    spent = summary.spent,
                    spent_sat = summary.spent_sat,
                    partially_spent = summary.partially_spent,
                    partially_spent_unspent_sat = summary.partially_spent_unspent_sat,
                    remainder_recovered_sat = summary.remainder_recovered_sat,
                    "migration import pass complete"
                );
                match migration.finish(summary) {
                    Ok(migration::MigrationFinish::Complete) => tracing::info!(
                        "migration complete: all tokens imported, wallet.db renamed to wallet.db.pre-migration"
                    ),
                    Ok(migration::MigrationFinish::Partial) => tracing::error!(
                        "migration PARTIAL: failed token(s) retained in {}; wallet.db kept as recovery source; retry happens on next boot",
                        migration.journal.display()
                    ),
                    Err(e) => tracing::error!(error = %e, "migration finalize failed; will retry next boot"),
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "migration import pass failed; will retry next boot")
            }
        }
    }

    // Load persisted sessions from disk (sessions.json) so sessions survive restarts
    let sessions = session::SessionManager::load_from_disk(&config::config_dir());
    tracing::info!(count = sessions.sessions.len(), "sessions loaded from disk");

    #[cfg(not(feature = "embedded-portal"))]
    let portal: Arc<dyn CaptivePortal> = Arc::new(portal::NdsPortal::new());

    #[cfg(feature = "embedded-portal")]
    let portal: Arc<dyn CaptivePortal> = {
        let embedded = portal::embedded::EmbeddedPortal::new();
        if let Err(e) = embedded.install() {
            tracing::warn!(error = %e, "nftables install failed");
        }
        Arc::new(embedded)
    };

    let ln_quotes = Arc::new(lightning_quotes::QuoteStore::load(&config::config_dir()));
    let state = Arc::new(http::AppState {
        config: Arc::new(config_obj),
        identity: Arc::new(identity),
        wallet: Arc::new(tokio::sync::RwLock::new(Some(toll_wallet))),
        sessions: Arc::new(tokio::sync::Mutex::new(sessions)),
        portal: portal.clone(),
        verifier,
        rate_limiter,
        ln_quotes: ln_quotes.clone(),
        tickets: Arc::new(tokio::sync::Mutex::new(
            crate::session::ticket::TicketState::new(),
        )),
    });

    {
        let state = state.clone();
        tokio::spawn(async move {
            lightning_quotes::run_monitor(state, ln_quotes, std::time::Duration::from_secs(5)).await
        });
    }

    // Payment-journal reconciliation (#40): decide every payment left
    // intent-only (crash mid-receive) or timeout-unknown, by asking the
    // mint (NUT-07). Spent => the customer paid => grant the session they
    // are owed; unspent => nothing owed. Runs at startup AND periodically
    // (Codex P1 on #43: a long-running router must not hold recovered
    // value indefinitely without granting — the 504 promised automatic
    // reconciliation). Boot is never blocked; undecided entries retry.
    {
        let state = state.clone();
        tokio::spawn(async move {
            reconcile_payments_once(&state).await;
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            tick.tick().await; // fires immediately; the pass above already ran
            loop {
                tick.tick().await;
                if payment_journal::summarize(&config::config_dir()).needs_reconciliation == 0 {
                    continue;
                }
                reconcile_payments_once(&state).await;
            }
        });
    }

    let monitor_handle = {
        let sessions = state.sessions.clone();
        let portal = state.portal.clone();
        let tickets = state.tickets.clone();
        monitor::Monitor::new(sessions, portal, tickets).start()
    };

    // Re-register configured mints that failed at boot (mint/WAN down when
    // the process started). ensure_mint is idempotent, so retrying the full
    // configured set until every mint is live heals without a restart —
    // the in-process counterpart of Go's hotplug one-shot service restart.
    let mint_retry_wallet = state.wallet.clone();
    let mint_retry_mints: Vec<String> = mint_urls_for_retry.clone();
    let _mint_retry_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
        interval.tick().await; // first tick fires immediately; skip it
        loop {
            interval.tick().await;
            let mut all_live = true;
            for mint in &mint_retry_mints {
                let mut w = mint_retry_wallet.write().await;
                if let Some(wallet) = w.as_mut() {
                    match wallet.ensure_mint(mint).await {
                        Ok(()) => {}
                        Err(e) => {
                            all_live = false;
                            tracing::warn!(mint = %mint, error = %e, "mint registration retry failed");
                        }
                    }
                }
            }
            if all_live {
                tracing::info!("all configured mints registered");
                return;
            }
        }
    });

    // Keyset hygiene sweep (R10/#13): every 6h per mint, refresh keysets
    // and (1) warn when held keysets expire within 30 days, (2) rotate
    // unspent proofs off keysets the mint retired (same-mint self-swap —
    // value never leaves the mint). Errors log and retry next sweep.
    {
        let state = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(6 * 60 * 60));
            interval.tick().await; // immediate first tick: run once at boot
            loop {
                let cfg = state.config.clone();
                let mints: Vec<String> = cfg.accepted_mints.iter().map(|m| m.url.clone()).collect();
                for mint in &mints {
                    let wallet = state.wallet.read().await;
                    if let Some(w) = wallet.as_ref() {
                        match w.keyset_hygiene(mint, 30).await {
                            Ok(h) => {
                                if h.proofs_on_inactive_keysets > 0 {
                                    tracing::warn!(
                                        mint = %mint,
                                        proofs = h.proofs_on_inactive_keysets,
                                        "keyset hygiene: proofs on retired keysets — rotating (same-mint swap)"
                                    );
                                    // rotate takes &self (the mint's wallet
                                    // serializes internally) — keep the READ
                                    // guard so maintenance never blocks
                                    // payments or Lightning (Codex P2 on #57).
                                    match w.rotate_inactive_keyset_proofs(mint).await {
                                        Ok(n) => {
                                            tracing::info!(mint = %mint, rotated = n, "keyset hygiene: rotated proofs to active keyset")
                                        }
                                        Err(e) => {
                                            tracing::warn!(mint = %mint, error = %e, "keyset rotation failed; retrying next sweep")
                                        }
                                    }
                                    continue;
                                }
                                if !h.soonest_expiry_keysets.is_empty() {
                                    tracing::warn!(
                                        mint = %mint,
                                        keysets = ?h.soonest_expiry_keysets,
                                        "keyset hygiene: held keysets expire within 30 days — plan rotation"
                                    );
                                }
                            }
                            Err(e) => {
                                tracing::debug!(mint = %mint, error = %e, "keyset hygiene check unavailable (mint unreachable?)")
                            }
                        }
                    }
                }
                interval.tick().await;
            }
        });
    }

    // Reseller gate: the upstream manager is the only task that moves
    // wallet funds outbound (upstream purchases paid via wallet.send()).
    // `reseller_mode` defaults to false — ordinary installations must
    // never spawn the money-moving loop.
    let upstream_handle = if state.config.reseller_mode {
        tracing::info!("reseller_mode enabled — starting upstream WiFi manager");
        let upstream_config = wireless::UpstreamWifiConfig::default();
        let mut mgr = wireless::UpstreamManager::new(upstream_config)
            .with_probe_config(state.config.upstream_detector.clone());
        let wallet_arc = state.wallet.clone();
        Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(
                wireless::UpstreamWifiConfig::default().scan_interval_seconds,
            ));
            interval.tick().await;
            loop {
                interval.tick().await;
                let action = {
                    let w = wallet_arc.read().await;
                    mgr.tick(w.as_ref()).await
                };
                if action != wireless::ManagerAction::NoAction {
                    tracing::info!(action = ?action, "upstream manager action");
                }
            }
        }))
    } else {
        None
    };

    // Start HTTP server + CLI socket
    let http_state = state.clone();
    let http_handle = tokio::spawn(async move {
        let app = http::create_router((*http_state).clone());
        // Go binds ":2121" — dual-stack, so [::1]:2121 answers too (PRTA's
        // backend_url probes the IPv6 loopback). Mirror that: [::] first
        // (dual-stack on Linux), fall back to IPv4-only when IPv6 is off.
        let listener = match tokio::net::TcpListener::bind("[::]:2121").await {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                tracing::error!(
                    "Port 2121 already in use. Another TollGate process is likely running.\n\
                     Find and kill it:\n\
                     sudo ss -tlnp sport = :2121\n\
                     sudo kill -9 <PID>\n\
                     Or: fuser -k 2121/tcp"
                );
                std::process::exit(1);
            }
            Err(e) => {
                tracing::warn!(error = %e, "IPv6 bind failed, falling back to 0.0.0.0");
                match tokio::net::TcpListener::bind("0.0.0.0:2121").await {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::error!(error = %e, "failed to bind 0.0.0.0:2121");
                        std::process::exit(1);
                    }
                }
            }
        };
        tracing::info!("HTTP server listening on :2121 (dual-stack)");
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .expect("HTTP server error");
    });

    let cli_state = state.clone();
    let cli_handle = tokio::spawn(async move {
        if let Err(e) = cli::serve(cli_state).await {
            tracing::error!(error = %e, "CLI socket server error");
        }
    });

    #[cfg(feature = "embedded-portal")]
    let redirect_handle = {
        let redirect_state = state.clone();
        tokio::spawn(async move {
            let app = portal::redirect_server::create_redirect_router((*redirect_state).clone());
            match tokio::net::TcpListener::bind("0.0.0.0:80").await {
                Ok(listener) => {
                    tracing::info!("Port-80 redirect server listening on 0.0.0.0:80");
                    if let Err(e) = axum::serve(
                        listener,
                        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                    )
                    .await
                    {
                        tracing::error!(error = %e, "redirect server error");
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "failed to bind port 80 — redirect server disabled (requires root)"
                    );
                }
            }
        })
    };

    #[cfg(feature = "embedded-portal")]
    let watchdog_handle = {
        let nft = portal::nft_manager::NftManager::new();
        tokio::spawn(async move {
            let mut consecutive_failures = 0u32;
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                match tokio::net::TcpStream::connect("127.0.0.1:2121").await {
                    Ok(_) => {
                        if consecutive_failures > 0 {
                            tracing::info!("HTTP recovered after {consecutive_failures} failures");
                        }
                        consecutive_failures = 0;
                    }
                    Err(_) => {
                        consecutive_failures += 1;
                        tracing::warn!("HTTP health check failed ({consecutive_failures}/3)");
                        if consecutive_failures >= 3 {
                            tracing::error!("HTTP unresponsive 90s — removing nftables table to prevent lockout");
                            let _ = nft.teardown();
                            consecutive_failures = 0;
                        }
                    }
                }
            }
        })
    };

    // Wait for shutdown signal
    let shutdown_int = tokio::signal::ctrl_c();

    tokio::pin!(shutdown_int);

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("failed to install SIGTERM handler");

    tokio::select! {
        _ = shutdown_int => {
            tracing::info!("SIGINT received, shutting down");
        }
        _ = sigterm.recv() => {
            tracing::info!("SIGTERM received, shutting down");
        }
    }

    // Cleanup
    let socket_path = cli::socket_path();
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }

    http_handle.abort();
    cli_handle.abort();
    _mint_retry_handle.abort();
    monitor_handle.abort();
    if let Some(upstream_handle) = upstream_handle {
        upstream_handle.abort();
    }
    #[cfg(feature = "embedded-portal")]
    redirect_handle.abort();
    #[cfg(feature = "embedded-portal")]
    watchdog_handle.abort();
    tracing::info!("shutdown complete");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Offline gate double: counts grant_access calls, never fails.
    type Event = Box<dyn Fn() + Send + Sync>;

    struct FakePortal {
        grants: std::sync::Mutex<u32>,
        grant_fails: std::sync::atomic::AtomicBool,
        /// The address of each gate the pass opened, in order.
        granted_at: std::sync::Mutex<Vec<String>>,
        /// The address of each gate the pass closed, in order.
        revoked_at: std::sync::Mutex<Vec<String>>,
        /// What a test wants to happen while a grant is being made for an
        /// address, each used once.
        while_granting: std::sync::Mutex<Vec<(String, Event)>>,
    }

    impl FakePortal {
        fn counting() -> Self {
            Self {
                grants: std::sync::Mutex::new(0),
                grant_fails: std::sync::atomic::AtomicBool::new(false),
                granted_at: std::sync::Mutex::new(Vec::new()),
                revoked_at: std::sync::Mutex::new(Vec::new()),
                while_granting: std::sync::Mutex::new(Vec::new()),
            }
        }

        /// Run `event` the next time a grant is being made for `address`,
        /// before the gate answers.
        fn while_granting(
            &self,
            address: impl Into<String>,
            event: impl Fn() + Send + Sync + 'static,
        ) {
            self.while_granting
                .lock()
                .unwrap()
                .push((address.into(), Box::new(event)));
        }
    }

    #[async_trait::async_trait]
    impl portal::CaptivePortal for FakePortal {
        async fn grant_access(
            &self,
            mac: &str,
        ) -> Result<(), tollgate_module_basic_rust::error::AppError> {
            if self.grant_fails.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(tollgate_module_basic_rust::error::AppError::Internal(
                    "injected gate failure".to_string(),
                ));
            }
            *self.grants.lock().unwrap() += 1;
            self.granted_at.lock().unwrap().push(mac.to_string());
            let event = {
                let mut waiting = self.while_granting.lock().unwrap();
                let at = waiting.iter().position(|(address, _)| address == mac);
                at.map(|at| waiting.remove(at).1)
            };
            if let Some(event) = event {
                event();
            }
            Ok(())
        }
        async fn revoke_access(
            &self,
            mac: &str,
        ) -> Result<(), tollgate_module_basic_rust::error::AppError> {
            self.revoked_at.lock().unwrap().push(mac.to_string());
            Ok(())
        }
        async fn poll_usage(
            &self,
            _mac: &str,
        ) -> Result<(u64, u64), tollgate_module_basic_rust::error::AppError> {
            Ok((0, 0))
        }
        async fn is_authenticated(&self, _mac: &str) -> bool {
            true
        }
    }

    fn test_state(
        dir: &Path,
        wallet: Option<wallet::TollWallet>,
    ) -> (Arc<http::AppState>, Arc<FakePortal>) {
        test_state_with_sessions(dir, wallet, session::SessionManager::new())
    }

    fn test_state_with_sessions(
        dir: &Path,
        wallet: Option<wallet::TollWallet>,
        sessions: session::SessionManager,
    ) -> (Arc<http::AppState>, Arc<FakePortal>) {
        let portal = Arc::new(FakePortal::counting());
        let identity =
            Arc::new(identity::MerchantIdentity::from_privkey_hex(&"01".repeat(32)).unwrap());
        let state = Arc::new(http::AppState {
            config: Arc::new(config::Config::new_default()),
            identity,
            wallet: Arc::new(tokio::sync::RwLock::new(wallet)),
            sessions: Arc::new(tokio::sync::Mutex::new(sessions)),
            portal: portal.clone(),
            verifier: Arc::new(wallet::verify::TokenVerifier::new(vec![])),
            rate_limiter: Arc::new(tollgate_module_basic_rust::rate_limiter::RateLimiter::new(
                1000,
            )),
            ln_quotes: Arc::new(lightning_quotes::QuoteStore::load(dir)),
            tickets: Arc::new(tokio::sync::Mutex::new(
                crate::session::ticket::TicketState::new(),
            )),
        });
        (state, portal)
    }

    fn undecided_entry(
        id: &str,
        phase: payment_journal::PaymentPhase,
    ) -> payment_journal::PaymentEntry {
        payment_journal::PaymentEntry {
            id: id.to_string(),
            ts: 1,
            token: "not-a-cashu-token".to_string(),
            mac: "aa:bb:cc:dd:ee:ff".to_string(),
            mint: "https://test-mint.example".to_string(),
            price_per_step: 1,
            step_size: 1000,
            metric: "bytes".to_string(),
            phase,
            gate_opened: false,
        }
    }

    const MOVED_TO: &str = "02:11:22:33:44:66";

    /// A payment undecided at a crash is reconciled against the session
    /// that carries its id, wherever a rebind has by then carried that
    /// session. Looked up only at the address the payment was made from,
    /// the grant was not found: the pass delivered the payment a second
    /// time, as a new session at that address, and opened a gate there
    /// with the original session standing elsewhere.
    #[tokio::test]
    async fn reconciliation_finds_a_grant_where_a_rebind_carried_its_session() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let mut sessions = session::SessionManager::new();
        sessions.create_session(MOVED_TO, 5 * 1000, "bytes", 3600);
        let bought = sessions.sessions.get_mut(MOVED_TO).unwrap();
        bought.applied_grants.insert("moved-grant-test".to_string());
        bought.last_grant_id = Some("moved-grant-test".to_string());
        let (state, portal) = test_state_with_sessions(&dir, None, sessions);
        let entry = undecided_entry(
            "moved-grant-test",
            payment_journal::PaymentPhase::TimeoutUnknown,
        );
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());

        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;

        assert_eq!(
            *portal.granted_at.lock().unwrap(),
            vec![MOVED_TO.to_string()],
            "opened where the session is, once"
        );
        let sessions = state.sessions.lock().await;
        assert!(
            sessions.get_session("aa:bb:cc:dd:ee:ff").is_none(),
            "and nothing is created at the address the payment was made from"
        );
        assert_eq!(
            sessions.get_session(MOVED_TO).unwrap().allotment,
            5 * 1000,
            "the payment is not delivered a second time"
        );
    }

    /// Codex P1 on #43 (thread 4141963797): when boot's `ensure_mint`
    /// failed for an undecided payment's mint, the reconciliation pass
    /// must retry wallet init for that persisted mint instead of hitting
    /// `WalletNotFound` forever. The unparseable token keeps the entry
    /// undecided via a LOCAL parse error (no network), so the wallet
    /// registration is the pass's only assertable effect.
    #[tokio::test]
    #[serial_test::serial]
    async fn reconcile_pass_registers_wallet_for_undecided_entries_mints() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        std::env::set_var("TOLLGATE_TEST_CONFIG_DIR", &dir);
        let w = wallet::TollWallet::new(
            [7u8; 64],
            vec!["https://test-mint.example".to_string()],
            dir.clone(),
        );
        let (state, _portal) = test_state(&dir, Some(w));
        payment_journal::append_entry(
            &dir,
            &undecided_entry("reg-retry-test", payment_journal::PaymentPhase::Intent),
        )
        .unwrap();

        reconcile_payments_once(&state).await;

        let guard = state.wallet.read().await;
        let registered = guard.as_ref().unwrap().get_balance_by_mint().await.unwrap();
        std::env::remove_var("TOLLGATE_TEST_CONFIG_DIR");
        assert!(
            registered.iter().any(|(m, _)| m == "https://test-mint.example"),
            "reconciler must (re-)initialize the wallet for an undecided entry's persisted mint, got {registered:?}"
        );
    }

    /// Codex P1 on #43 (thread 4141963821): a terminal-append failure
    /// after the grant was applied must not be discarded — while the
    /// append keeps failing, later passes retry ONLY the append; the
    /// session (usage/expiry) is never reset and the gate is not
    /// re-opened. Once the append lands, the entry terminalizes and the
    /// pending tracking clears. The journal file is made read-only for
    /// one pass (uid != 0) to inject exactly one append failure.
    #[tokio::test]
    async fn terminal_append_failure_retries_append_without_resetting_session() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (state, portal) = test_state(&dir, None);
        let entry = undecided_entry(
            "append-retry-test",
            payment_journal::PaymentPhase::TimeoutUnknown,
        );
        payment_journal::append_entry(&dir, &entry).unwrap();
        let journal_file = dir.join(payment_journal::PAYMENT_JOURNAL_NAME);
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());

        // Pass 1: the terminal append fails (journal read-only), after the
        // session + gate were applied.
        std::fs::set_permissions(&journal_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;
        assert!(pending.lock().unwrap().contains("append-retry-test"));
        assert_eq!(*portal.grants.lock().unwrap(), 1);
        {
            let mut sessions = state.sessions.lock().await;
            assert!(sessions.get_session("aa:bb:cc:dd:ee:ff").is_some());
            sessions.update_usage("aa:bb:cc:dd:ee:ff", 400);
        }

        // Pass 2: the append heals — ONLY the append re-runs.
        std::fs::set_permissions(&journal_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;
        {
            let sessions = state.sessions.lock().await;
            assert_eq!(
                sessions.get_session("aa:bb:cc:dd:ee:ff").unwrap().used,
                400,
                "a terminal-append retry must not recreate (reset) the session"
            );
        }
        assert_eq!(
            *portal.grants.lock().unwrap(),
            1,
            "the gate is not re-opened on an append-only retry"
        );
        assert!(pending.lock().unwrap().is_empty());
        let journal = payment_journal::read_journal(&dir);
        let folded = payment_journal::fold_last(&journal);
        assert!(matches!(
            folded["append-retry-test"].phase,
            payment_journal::PaymentPhase::ReconcileSpent { .. }
        ));
    }
    /// Codex P1 on #58 (round 2): the pending-terminal set is
    /// process-lifetime state — a restart between a failed terminal
    /// append and its retry loses it while the journal still says the
    /// payment needs reconciliation. The durable grant id in
    /// sessions.json must carry the idempotency across the restart:
    /// the session is NOT recreated (used/expiry preserved) and the
    /// gate is not re-opened; only the append is retried.
    #[tokio::test]
    async fn restart_after_failed_terminal_append_does_not_replenish() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (state, portal) = test_state(&dir, None);
        let entry = undecided_entry(
            "restart-replenish-test",
            payment_journal::PaymentPhase::TimeoutUnknown,
        );
        payment_journal::append_entry(&dir, &entry).unwrap();
        let journal_file = dir.join(payment_journal::PAYMENT_JOURNAL_NAME);
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());

        // Pass 1: the grant applies; the terminal append fails.
        std::fs::set_permissions(&journal_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;
        {
            let mut sessions = state.sessions.lock().await;
            sessions.update_usage("aa:bb:cc:dd:ee:ff", 400);
        }
        assert_eq!(*portal.grants.lock().unwrap(), 1);

        // Make the usage bump durable, then RESTART for real: fresh
        // AppState with a SessionManager LOADED FROM sessions.json and a
        // fresh process-lifetime set — the journal is still failing, so
        // the durable grant id must answer from disk, not memory
        // (Codex P1 on #68, round 5).
        {
            let sessions = state.sessions.lock().await;
            sessions.save_now(&dir).unwrap();
        }
        let (state, portal) =
            test_state_with_sessions(&dir, None, session::SessionManager::load_from_disk(&dir));
        let fresh_pending_after_restart = std::sync::Mutex::new(std::collections::HashSet::new());
        apply_reconciled_grant(&state, &dir, &entry, 5, &fresh_pending_after_restart).await;
        {
            let sessions = state.sessions.lock().await;
            assert_eq!(
                sessions.get_session("aa:bb:cc:dd:ee:ff").unwrap().used,
                400,
                "a restart must not recreate (reset) the session for an already-applied grant"
            );
            assert!(
                sessions.has_grant("aa:bb:cc:dd:ee:ff", "restart-replenish-test"),
                "the applied grant id stays recorded across the restart"
            );
        }
        assert_eq!(
            *portal.grants.lock().unwrap(),
            1,
            "the reloaded session is preserved but the gate is idempotently \
             RE-OPENED (portal state died with the old process)"
        );

        // Heal: the append lands and terminalizes.
        std::fs::set_permissions(&journal_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        apply_reconciled_grant(&state, &dir, &entry, 5, &fresh_pending_after_restart).await;
        let journal = payment_journal::read_journal(&dir);
        let folded = payment_journal::fold_last(&journal);
        assert!(matches!(
            folded["restart-replenish-test"].phase,
            payment_journal::PaymentPhase::ReconcileSpent { .. }
        ));
    }
    /// Codex P1 on #68: when the durable session save fails, the ENTIRE
    /// prior state is restored — a granted session left in memory
    /// without its idempotency key could be persisted keyless by the
    /// monitor's next usage tick, and a restart would replenish it.
    #[tokio::test]
    async fn failed_session_save_rolls_the_grant_back_entirely() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (state, portal) = test_state(&dir, None);
        let entry = undecided_entry(
            "save-rollback-test",
            payment_journal::PaymentPhase::TimeoutUnknown,
        );
        payment_journal::append_entry(&dir, &entry).unwrap();
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());

        // The config dir is read-only: the grant applies in memory, the
        // durable save fails, the whole grant must roll back.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;
        {
            let sessions = state.sessions.lock().await;
            assert!(
                sessions.get_session("aa:bb:cc:dd:ee:ff").is_none(),
                "the granted session must not survive a failed durable save"
            );
        }
        assert_eq!(*portal.grants.lock().unwrap(), 0);
        assert!(pending.lock().unwrap().is_empty());
        let journal = payment_journal::read_journal(&dir);
        let folded = payment_journal::fold_last(&journal);
        assert!(
            !matches!(
                folded["save-rollback-test"].phase,
                payment_journal::PaymentPhase::ReconcileSpent { .. }
            ),
            "the entry must stay undecided while its grant is not durable"
        );

        // Heal: the next pass grants fresh and lands everything.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;
        assert_eq!(*portal.grants.lock().unwrap(), 1);
        // Terminalized: the grant id is deliberately forgotten everywhere
        // (round 7) — it must not linger to resurrect as a tombstone.
        let sessions = state.sessions.lock().await;
        assert!(!sessions.has_grant("aa:bb:cc:dd:ee:ff", "save-rollback-test"));
    }
    /// Codex P1 on #68 (round 4): a FAILED gate (re-)open must not
    /// terminalize the payment — the paid customer would stay blocked
    /// with recovery closed. The entry stays undecided; the next pass
    /// preserves the durable session (grant id) and retries only the
    /// gate, then terminalizes once it opens.
    #[tokio::test]
    async fn failed_gate_open_keeps_the_payment_reconcilable() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (state, portal) = test_state(&dir, None);
        let entry = undecided_entry(
            "gate-retry-test",
            payment_journal::PaymentPhase::TimeoutUnknown,
        );
        payment_journal::append_entry(&dir, &entry).unwrap();
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());

        // Pass 1: the gate is down — the grant must not terminalize.
        portal
            .grant_fails
            .store(true, std::sync::atomic::Ordering::SeqCst);
        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;
        {
            let sessions = state.sessions.lock().await;
            assert!(sessions.has_grant("aa:bb:cc:dd:ee:ff", "gate-retry-test"));
        }
        let journal = payment_journal::read_journal(&dir);
        let folded = payment_journal::fold_last(&journal);
        assert!(
            !matches!(
                folded["gate-retry-test"].phase,
                payment_journal::PaymentPhase::ReconcileSpent { .. }
            ),
            "a failed gate must keep the payment undecided"
        );

        // Pass 2: the gate heals — session preserved, gate retried,
        // terminal append lands.
        portal
            .grant_fails
            .store(false, std::sync::atomic::Ordering::SeqCst);
        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;
        assert_eq!(*portal.grants.lock().unwrap(), 1);
        {
            let sessions = state.sessions.lock().await;
            // The session survives; its grant id is forgotten on
            // terminalization (round 7) — the session itself remains.
            assert!(
                sessions.get_session("aa:bb:cc:dd:ee:ff").is_some(),
                "the session survives the gate retry"
            );
        }
        let journal = payment_journal::read_journal(&dir);
        let folded = payment_journal::fold_last(&journal);
        assert!(matches!(
            folded["gate-retry-test"].phase,
            payment_journal::PaymentPhase::ReconcileSpent { .. }
        ));
    }
    /// Codex P1 on #68 (round 5): two payments for one MAC — the second
    /// grant must not erase the first's durable id. After a reload, BOTH
    /// grants are recognized; the first payment's re-reconcile does not
    /// re-grant. (Allotment ADDITIVITY for same-MAC payments remains the
    /// #63 design; this pins the idempotency-key storage.)
    #[tokio::test]
    async fn second_grant_does_not_erase_the_firsts_durable_id() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (state, _portal) = test_state(&dir, None);
        let entry_a = undecided_entry("pay-a", payment_journal::PaymentPhase::TimeoutUnknown);
        let entry_b = undecided_entry("pay-b", payment_journal::PaymentPhase::TimeoutUnknown);
        payment_journal::append_entry(&dir, &entry_a).unwrap();
        payment_journal::append_entry(&dir, &entry_b).unwrap();
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());

        // Both terminal appends FAIL (journal read-only): both entries
        // stay undecided — the exact state where the grant ids must
        // survive each other AND the reload.
        use std::os::unix::fs::PermissionsExt;
        let journal_file = dir.join(payment_journal::PAYMENT_JOURNAL_NAME);
        std::fs::set_permissions(&journal_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        apply_reconciled_grant(&state, &dir, &entry_a, 5, &pending).await;
        apply_reconciled_grant(&state, &dir, &entry_b, 5, &pending).await;
        {
            let mut sessions = state.sessions.lock().await;
            sessions.update_usage("aa:bb:cc:dd:ee:ff", 250);
            sessions.save_now(&dir).unwrap();
        }
        std::fs::set_permissions(&journal_file, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Reload from disk: BOTH grant ids must be recognized.
        let (state, portal) =
            test_state_with_sessions(&dir, None, session::SessionManager::load_from_disk(&dir));
        {
            let sessions = state.sessions.lock().await;
            assert!(
                sessions.has_grant("aa:bb:cc:dd:ee:ff", "pay-a")
                    && sessions.has_grant("aa:bb:cc:dd:ee:ff", "pay-b"),
                "both grants' ids survive the reload"
            );
        }
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());
        apply_reconciled_grant(&state, &dir, &entry_a, 5, &pending).await;
        assert_eq!(
            *portal.grants.lock().unwrap(),
            1,
            "the FIRST payment's re-reconcile after a restart must not re-grant"
        );
        {
            let sessions = state.sessions.lock().await;
            assert_eq!(
                sessions.get_session("aa:bb:cc:dd:ee:ff").unwrap().used,
                250,
                "usage survives the first payment's re-reconcile"
            );
        }

        // Terminalize B as well, then let the session expire and reload:
        // NO id may resurrect as a tombstone (Codex P2 on #68, round 7 —
        // the tombstone file must stay bounded by undecided payments).
        apply_reconciled_grant(&state, &dir, &entry_b, 5, &pending).await;
        {
            let mut sessions = state.sessions.lock().await;
            if let Some(s) = sessions.sessions.get_mut("aa:bb:cc:dd:ee:ff") {
                s.expiry = 1;
            }
            sessions.save_now(&dir).unwrap();
        }
        let reloaded = session::SessionManager::load_from_disk(&dir);
        assert!(
            !reloaded.has_grant("aa:bb:cc:dd:ee:ff", "pay-a")
                && !reloaded.has_grant("aa:bb:cc:dd:ee:ff", "pay-b"),
            "terminalized grants must not resurrect as tombstones"
        );
    }
    /// Codex P1 on #68 (round 6): a grant id must outlive its SESSION —
    /// if the terminal append stays broken until the session expires,
    /// the id retires into grant-tombstones.json and the spent token
    /// still cannot be re-granted after a reload. Once the append lands,
    /// the tombstone is dropped (bounded by in-flight failures).
    #[tokio::test]
    async fn expired_session_keeps_grant_idempotency_across_reload() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (state, _portal) = test_state(&dir, None);
        let entry = undecided_entry(
            "tombstone-test",
            payment_journal::PaymentPhase::TimeoutUnknown,
        );
        payment_journal::append_entry(&dir, &entry).unwrap();
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());

        // Grant while the terminal append FAILS (journal read-only): the
        // entry stays undecided — then let the session expire before the
        // append ever lands.
        use std::os::unix::fs::PermissionsExt;
        let journal_file = dir.join(payment_journal::PAYMENT_JOURNAL_NAME);
        std::fs::set_permissions(&journal_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;
        {
            let mut sessions = state.sessions.lock().await;
            if let Some(s) = sessions.sessions.get_mut("aa:bb:cc:dd:ee:ff") {
                s.expiry = 1; // far past
            }
            sessions.save_now(&dir).unwrap(); // expiry filter retires the ids
        }

        // Reload from disk: the tombstone must answer has_grant.
        std::fs::set_permissions(&journal_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let (state, portal) =
            test_state_with_sessions(&dir, None, session::SessionManager::load_from_disk(&dir));
        {
            let sessions = state.sessions.lock().await;
            assert!(
                sessions.has_grant("aa:bb:cc:dd:ee:ff", "tombstone-test"),
                "the grant id survives its expired session"
            );
        }
        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;
        assert_eq!(
            *portal.grants.lock().unwrap(),
            0,
            "a spent token must not be re-granted after its session expired"
        );
        {
            let journal = payment_journal::read_journal(&dir);
            let folded = payment_journal::fold_last(&journal);
            assert!(matches!(
                folded["tombstone-test"].phase,
                payment_journal::PaymentPhase::ReconcileSpent { .. }
            ));
        }
        // Terminalized: the tombstone is forgotten (bounded set).
        {
            let sessions = state.sessions.lock().await;
            sessions.save_now(&dir).unwrap();
        }
        assert!(
            !std::path::Path::new(&dir)
                .join("grant-tombstones.json")
                .exists()
                || {
                    let reloaded = session::SessionManager::load_from_disk(&dir);
                    !reloaded.has_grant("aa:bb:cc:dd:ee:ff", "tombstone-test")
                },
            "a terminalized grant drops its tombstone"
        );
    }
    /// Codex P1 on #68 (r8): an expired-but-loaded session record must
    /// NOT reopen the gate — is_active decides, not record existence.
    /// The entry terminalizes through its tombstone; no free access.
    #[tokio::test]
    async fn expired_loaded_record_does_not_reopen_the_gate() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (state, _portal) = test_state(&dir, None);
        let entry = undecided_entry(
            "expired-live-test",
            payment_journal::PaymentPhase::TimeoutUnknown,
        );
        payment_journal::append_entry(&dir, &entry).unwrap();
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());

        // Pass 1 with a failing terminal append: the entry stays
        // UNDECIDED (the state where the grant id must survive) while
        // the session is then expired and reloaded.
        use std::os::unix::fs::PermissionsExt;
        let journal_file = dir.join(payment_journal::PAYMENT_JOURNAL_NAME);
        std::fs::set_permissions(&journal_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;
        std::fs::set_permissions(&journal_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        {
            // Expire the session WITHOUT cleaning it up — sessions.json
            // still carries the expired record when the process restarts.
            let mut sessions = state.sessions.lock().await;
            if let Some(s) = sessions.sessions.get_mut("aa:bb:cc:dd:ee:ff") {
                s.expiry = 1;
            }
            sessions.save_now(&dir).unwrap();
        }
        let (state, portal) =
            test_state_with_sessions(&dir, None, session::SessionManager::load_from_disk(&dir));
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());
        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;
        // Delivery was never DURABLY proven (the gate-opened marker
        // write failed with the read-only journal), so the recreation
        // fires: gate opened WITH a fresh durable session — the paid
        // outcome, not free access (round 15's contract).
        assert_eq!(
            *portal.grants.lock().unwrap(),
            1,
            "unproven delivery recreates the grant (gate with a session)"
        );
        assert!(
            state.sessions.lock().await.is_active("aa:bb:cc:dd:ee:ff"),
            "the recreated grant is a live session"
        );
        let journal = payment_journal::read_journal(&dir);
        let folded = payment_journal::fold_last(&journal);
        assert!(matches!(
            folded["expired-live-test"].phase,
            payment_journal::PaymentPhase::ReconcileSpent { .. }
        ));
    }
    /// Codex P2 on #68 (round 12): ids of TERMINAL journal entries are
    /// swept by every reconciliation pass — a crash between the terminal
    /// append and the forget/save leaves the id in sessions.json with
    /// nothing reconciling it again; without the sweep it resurrects as
    /// a permanent tombstone when its session goes.
    #[serial_test::serial]
    #[tokio::test]
    async fn reconciliation_sweeps_grant_ids_of_terminal_entries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (state, _portal) = test_state(&dir, None);
        // reconcile_payments_once reads config::config_dir() — point it
        // at the test dir for this test (restored on drop).
        let _guard = TestConfigDir::new(&dir);

        // A terminal entry in the journal...
        let entry = undecided_entry("sweep-test", payment_journal::PaymentPhase::TimeoutUnknown);
        let mut terminal = entry.clone();
        terminal.phase = payment_journal::PaymentPhase::ReconcileSpent { amount_sat: 5 };
        payment_journal::append_entry(&dir, &entry).unwrap();
        payment_journal::append_entry(&dir, &terminal).unwrap();
        // ...whose grant id still sits on a live session (the crash shape).
        {
            let mut sessions = state.sessions.lock().await;
            sessions.apply_grant_once("aa:bb:cc:dd:ee:ff", 100, "bytes", 3600, "sweep-test");
            sessions.save_now(&dir).unwrap();
            assert!(sessions.has_grant("aa:bb:cc:dd:ee:ff", "sweep-test"));
        }

        reconcile_payments_once(&state).await;

        let sessions = state.sessions.lock().await;
        assert!(
            !sessions.has_grant("aa:bb:cc:dd:ee:ff", "sweep-test"),
            "a terminal entry's grant id must be swept"
        );
    }
    /// Scoped TOLLGATE_TEST_CONFIG_DIR for tests that exercise code
    /// reading config::config_dir() directly.
    struct TestConfigDir {
        prior: Option<String>,
    }

    impl TestConfigDir {
        fn new(dir: &Path) -> Self {
            let prior = std::env::var("TOLLGATE_TEST_CONFIG_DIR").ok();
            std::env::set_var("TOLLGATE_TEST_CONFIG_DIR", dir);
            Self { prior }
        }
    }

    impl Drop for TestConfigDir {
        fn drop(&mut self) {
            match &self.prior {
                Some(v) => std::env::set_var("TOLLGATE_TEST_CONFIG_DIR", v),
                None => std::env::remove_var("TOLLGATE_TEST_CONFIG_DIR"),
            }
        }
    }
    /// Codex P1 on #68 (round 15), delivered half: when delivery IS
    /// durably proven (gate_opened), a grant that expired during later
    /// gate failures terminalizes WITHOUT recreating — the customer
    /// already had their access.
    #[tokio::test]
    async fn delivered_grant_that_expired_terminalizes_without_recreation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (state, _portal) = test_state(&dir, None);
        let entry = undecided_entry(
            "delivered-test",
            payment_journal::PaymentPhase::TimeoutUnknown,
        );
        payment_journal::append_entry(&dir, &entry).unwrap();
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());

        use std::os::unix::fs::PermissionsExt;
        let journal_file = dir.join(payment_journal::PAYMENT_JOURNAL_NAME);
        std::fs::set_permissions(&journal_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;
        std::fs::set_permissions(&journal_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        // The gate-opened marker could not persist (journal was
        // read-only) — write it now, mirroring a pass where it did.
        let mut delivered = entry.clone();
        delivered.gate_opened = true;
        payment_journal::append_entry(&dir, &delivered).unwrap();

        {
            let mut sessions = state.sessions.lock().await;
            if let Some(s) = sessions.sessions.get_mut("aa:bb:cc:dd:ee:ff") {
                s.expiry = 1;
            }
            sessions.save_now(&dir).unwrap();
        }
        let (state, portal) =
            test_state_with_sessions(&dir, None, session::SessionManager::load_from_disk(&dir));
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());
        // The reconciler passes the FOLDED entry (gate_opened=true) —
        // mirror that here.
        apply_reconciled_grant(&state, &dir, &delivered, 5, &pending).await;
        assert_eq!(
            *portal.grants.lock().unwrap(),
            0,
            "a DELIVERED grant that expired must not recreate or reopen"
        );
        assert!(
            !state.sessions.lock().await.is_active("aa:bb:cc:dd:ee:ff"),
            "no session is recreated for a delivered grant"
        );
        let journal = payment_journal::read_journal(&dir);
        let folded = payment_journal::fold_last(&journal);
        assert!(matches!(
            folded["delivered-test"].phase,
            payment_journal::PaymentPhase::ReconcileSpent { .. }
        ));
    }
    /// Codex P1 on #68 (round 16): an undelivered tombstoned Cashu grant
    /// sharing its MAC with a SIBLING payment's active session must not
    /// be treated as delivered — its allotment is recreated additively
    /// (the grant id is then forgotten on terminalization, per round 7).
    #[tokio::test]
    async fn sibling_session_does_not_mask_undelivered_cashu_grant() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let (state, _portal) = test_state(&dir, None);

        // Payment A: granted and delivered (its session is LIVE).
        let entry_a = undecided_entry("cashu-a", payment_journal::PaymentPhase::TimeoutUnknown);
        payment_journal::append_entry(&dir, &entry_a).unwrap();
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());
        apply_reconciled_grant(&state, &dir, &entry_a, 5, &pending).await;
        assert!(state.sessions.lock().await.is_active("aa:bb:cc:dd:ee:ff"));

        // Payment B: same MAC, applied once then expired away with A's
        // session replaced (tombstone-only, never delivered) — while A
        // stays live on the recreated session.
        let entry_b = undecided_entry("cashu-b", payment_journal::PaymentPhase::TimeoutUnknown);
        payment_journal::append_entry(&dir, &entry_b).unwrap();
        {
            let mut sessions = state.sessions.lock().await;
            sessions.apply_grant_once("aa:bb:cc:dd:ee:ff", 5000, "bytes", 3600, "cashu-b");
            if let Some(s) = sessions.sessions.get_mut("aa:bb:cc:dd:ee:ff") {
                s.expiry = 1;
            }
            sessions.save_now(&dir).unwrap(); // both ids tombstoned, session dropped
                                              // A comes back live on its own (a later sibling payment —
                                              // its tombstone is consumed by the fresh grant).
            sessions.forget_grants(["cashu-a"]);
            sessions.apply_grant_once("aa:bb:cc:dd:ee:ff", 5000, "bytes", 3600, "cashu-a");
            sessions.save_now(&dir).unwrap();
        }

        // B reconciles: the live A session must NOT mask B as delivered —
        // B's paid allotment is added to the live session.
        apply_reconciled_grant(&state, &dir, &entry_b, 5, &pending).await;
        {
            let sessions = state.sessions.lock().await;
            let s = sessions.get_session("aa:bb:cc:dd:ee:ff").unwrap();
            assert_eq!(
                s.allotment,
                5000 + 5000,
                "both payments' allotment is live (sibling extended additively)"
            );
            assert!(sessions.is_active("aa:bb:cc:dd:ee:ff"));
        }
        let journal = payment_journal::read_journal(&dir);
        let folded = payment_journal::fold_last(&journal);
        assert!(matches!(
            folded["cashu-b"].phase,
            payment_journal::PaymentPhase::ReconcileSpent { .. }
        ));
    }

    /// The move of the session a payment's grant rides may not be finished
    /// when the payment is reconciled. The attachment is delivered by the
    /// move, once its metering baseline is on disk: reconciliation opens
    /// nothing for it, or the attachment would take traffic before its
    /// baseline was read, and that traffic would be nobody's.
    #[tokio::test]
    async fn reconciliation_opens_nothing_while_the_move_of_the_grants_session_is_unfinished() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let mut sessions = session::SessionManager::new();
        sessions.create_session(MOVED_TO, 5 * 1000, "bytes", 3600);
        let moved = sessions.sessions.get_mut(MOVED_TO).unwrap();
        moved.applied_grants.insert("moved-grant-test".to_string());
        moved.last_grant_id = Some("moved-grant-test".to_string());
        moved.rebind_from = Some("aa:bb:cc:dd:ee:ff".to_string());
        let (state, portal) = test_state_with_sessions(&dir, None, sessions);
        let entry = undecided_entry(
            "moved-grant-test",
            payment_journal::PaymentPhase::TimeoutUnknown,
        );
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());

        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;

        assert!(
            portal.granted_at.lock().unwrap().is_empty(),
            "the gate is the move's to open"
        );
        assert_eq!(
            state
                .sessions
                .lock()
                .await
                .get_session(MOVED_TO)
                .unwrap()
                .rebind_from
                .as_deref(),
            Some("aa:bb:cc:dd:ee:ff"),
            "and the move is still there for recovery to finish"
        );
        assert_eq!(
            state
                .sessions
                .lock()
                .await
                .get_session(MOVED_TO)
                .unwrap()
                .allotment,
            5 * 1000,
            "the payment is not delivered a second time"
        );
    }

    /// A rebind can carry a session away from its address while
    /// reconciliation is opening that address's gate, and closes the old
    /// gate itself. The gate reconciliation asked for may be opened after
    /// that close. It is looked at again, and closed, so that no address is
    /// left open with nobody behind it.
    #[tokio::test]
    async fn reconciliation_closes_again_the_gate_it_opened_for_an_address_the_session_has_left() {
        const ELSEWHERE: &str = "02:11:22:33:44:77";
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let mut sessions = session::SessionManager::new();
        sessions.create_session(MOVED_TO, 5 * 1000, "bytes", 3600);
        let bought = sessions.sessions.get_mut(MOVED_TO).unwrap();
        bought.applied_grants.insert("moved-grant-test".to_string());
        bought.last_grant_id = Some("moved-grant-test".to_string());
        bought.ticket_handle = Some("hndl".to_string());
        let (state, portal) = test_state_with_sessions(&dir, None, sessions);
        {
            let sessions = state.sessions.clone();
            let moved_to = MOVED_TO.to_string();
            portal.while_granting(MOVED_TO, move || {
                let mut mgr = sessions.try_lock().unwrap();
                mgr.rebind_move(&moved_to, ELSEWHERE, "hndl", None)
                    .expect("the record moves");
                mgr.sessions.get_mut(ELSEWHERE).unwrap().rebind_from = None;
            });
        }
        let entry = undecided_entry(
            "moved-grant-test",
            payment_journal::PaymentPhase::TimeoutUnknown,
        );
        let pending = std::sync::Mutex::new(std::collections::HashSet::new());

        apply_reconciled_grant(&state, &dir, &entry, 5, &pending).await;

        assert_eq!(
            *portal.granted_at.lock().unwrap(),
            vec![MOVED_TO.to_string()],
            "the gate the pass asked for was opened"
        );
        assert_eq!(
            *portal.revoked_at.lock().unwrap(),
            vec![MOVED_TO.to_string()],
            "and closed again: the session is not there any more"
        );
    }
}
