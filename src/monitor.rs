use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::portal::CaptivePortal;
use crate::session::ticket::TicketState;
use crate::session::SessionManager;

pub struct Monitor {
    sessions: Arc<Mutex<SessionManager>>,
    portal: Arc<dyn CaptivePortal>,
    /// Held by a rebind for as long as it is making a move. The monitor
    /// takes it to finish a move no process got to the end of, so that the
    /// two never work on one move.
    tickets: Arc<Mutex<TicketState>>,
    interval_secs: u64,
    /// Where the session records live.
    config_dir: std::path::PathBuf,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn is_time_metric(metric: &str) -> bool {
    metric == "milliseconds" || metric == "time"
}

impl Monitor {
    pub fn new(
        sessions: Arc<Mutex<SessionManager>>,
        portal: Arc<dyn CaptivePortal>,
        tickets: Arc<Mutex<TicketState>>,
    ) -> Self {
        Monitor {
            sessions,
            portal,
            tickets,
            interval_secs: 2,
            config_dir: crate::config::config_dir(),
        }
    }

    pub fn with_interval(mut self, secs: u64) -> Self {
        self.interval_secs = secs;
        self
    }

    pub fn with_config_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.config_dir = dir.into();
        self
    }

    pub fn start(self) -> JoinHandle<()> {
        let interval = Duration::from_secs(self.interval_secs.max(1));
        let sessions = self.sessions;
        let portal = self.portal;
        let tickets = self.tickets;
        let config_dir = self.config_dir;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                ticker.tick().await;
                run_tick(&sessions, &portal, &tickets, &config_dir).await;
            }
        })
    }
}

/// Whether the record a move worked for has run out since. A purchase can
/// replace the record while a gate is being asked, since no session lock is
/// held then: what stands there then is another session's, with the note of
/// the move, and the move is finished for it like any other. Only the record
/// that moved, found over, ends the move with nothing delivered.
async fn move_has_run_out(sessions: &Mutex<SessionManager>, mac: &str, instance: u64) -> bool {
    sessions
        .lock()
        .await
        .get_session(mac)
        .is_some_and(|session| session.instance == instance && session.expiry <= now_secs())
}

/// One move a dead process left unfinished, as it stood when the tick began.
struct InterruptedMove {
    mac: String,
    from: String,
    metric: String,
    instance: u64,
}

const ENDING: &str = "retiring a move that was not delivered";
const FINISHING: &str = "finishing an interrupted rebind";
const EXHAUSTED: &str = "closing the gate of a session whose allotment is used up";

/// Close the gate at an address a session has left, or run out at, and say
/// so in the log when it cannot be confirmed closed.
///
/// Purchases do not take the ticket lock, and no session lock is held while
/// a gate is asked: a session can be bought at the address while the move
/// that left it is still working on gates. A live session standing there
/// owns the gate now, and it is left alone. One that is bought while the
/// gate is being closed has it opened again: the close would otherwise have
/// taken the gate it had just been given.
pub(crate) async fn close_vacated_gate(
    sessions: &Mutex<SessionManager>,
    portal: &dyn CaptivePortal,
    address: &str,
    context: &str,
) {
    if sessions.lock().await.occupied(address) {
        return;
    }
    if let Err(e) = portal.revoke_access(address).await {
        tracing::error!(
            address = %address,
            error = %e,
            "{context}: could NOT confirm the address's gate is closed: it must be deauthorized by hand"
        );
    }
    if sessions.lock().await.occupied(address) {
        if let Err(e) = portal.grant_access(address).await {
            tracing::error!(
                address = %address,
                error = %e,
                "{context}: a session was bought at the address as its gate was being closed, and the gate could NOT be opened again"
            );
        }
    }
}

const PAID_GATE: &str =
    "closing the gate a payment opened for a session a rebind has since carried away";

/// Open the gate a payment is delivering its session through, and leave it
/// no wider than that. Says whether the gate could be opened.
///
/// An attachment whose move is not finished is delivered by the move, once
/// its metering baseline is on disk: nothing is opened for it here.
///
/// The address is looked up and the gate is asked for with the session lock
/// released, and a rebind takes no payment lock: a session can be carried
/// away from the address while its gate is being opened. The rebind closes
/// the old address itself, but the gate asked for here may be opened after
/// that close, and an open gate with no session behind it is free access.
/// So the address is looked at again once the gate is open, and the gate is
/// closed again when no live session stands there.
pub async fn open_paid_gate(
    sessions: &Mutex<SessionManager>,
    portal: &dyn CaptivePortal,
    address: &str,
) -> Result<(), crate::error::AppError> {
    if sessions.lock().await.gate_is_pending(address) {
        return Ok(());
    }
    portal.grant_access(address).await?;
    if !sessions.lock().await.occupied(address) {
        close_vacated_gate(sessions, portal, address, PAID_GATE).await;
    }
    Ok(())
}

/// A move is over without being delivered: its session ran out, and its
/// record still stands. Nothing is left open for it. A gate is closed at
/// each end of the move, and the record is dropped once its gates are seen
/// to.
async fn drop_move(
    sessions: &Mutex<SessionManager>,
    portal: &dyn CaptivePortal,
    mac: &str,
    from: &str,
) {
    close_vacated_gate(sessions, portal, mac, ENDING).await;
    if from != mac {
        close_vacated_gate(sessions, portal, from, ENDING).await;
    }
    sessions.lock().await.retire_ended_move(mac);
}

struct SessionSnapshot {
    mac: String,
    metric: String,
    allotment: u64,
    granted_at: u64,
    carried: u64,
    attachment_baseline: u64,
    /// Which record the reading is for: it is applied only while that
    /// record still stands at the address.
    instance: u64,
}

async fn run_tick(
    sessions: &Arc<Mutex<SessionManager>>,
    portal: &Arc<dyn CaptivePortal>,
    tickets: &Mutex<TicketState>,
    config_dir: &std::path::Path,
) {
    let now = now_secs();

    // Everything here about a move happens under the ticket lock. A rebind
    // holds it from before it moves a record until the move is finished, so
    // under it a move that says it is unfinished is one no rebind is making:
    // what a process that died mid-move leaves behind. Without that, the
    // monitor could finish a live rebind's gates and then watch that rebind
    // fail and put the session back, leaving an open gate with no session.
    //
    // Purchases do not take that lock, and no session lock is held while a
    // gate is being asked: a session can be bought at either end of a move
    // while its gates are being worked on. So no gate is closed on an address
    // without asking first who stands there, and a record is acted on only
    // while it is still the one the work was started for.
    let mut finished: Vec<String> = Vec::new();
    {
        let _rebinds = tickets.lock().await;

        // A move whose session ran out before it was finished. Nothing is
        // delivered for a session that is over: a gate is closed at each end
        // of the move, and then the record goes. These are left alone by
        // cleanup_expired, so they are never dropped ahead of their gates.
        let ended: Vec<(String, String)> = {
            let mgr = sessions.lock().await;
            mgr.sessions
                .iter()
                .filter(|(_, session)| session.expiry <= now && session.rebind_from.is_some())
                .map(|(mac, session)| {
                    (mac.clone(), session.rebind_from.clone().unwrap_or_default())
                })
                .collect()
        };
        for (mac, from) in &ended {
            drop_move(sessions, portal.as_ref(), mac, from).await;
        }

        let unfinished: Vec<InterruptedMove> = {
            let mgr = sessions.lock().await;
            mgr.sessions
                .iter()
                .filter(|(_, session)| session.expiry > now && session.rebind_from.is_some())
                .map(|(mac, session)| InterruptedMove {
                    mac: mac.clone(),
                    from: session.rebind_from.clone().unwrap_or_default(),
                    metric: session.metric.clone(),
                    instance: session.instance,
                })
                .collect()
        };
        for entry in &unfinished {
            let InterruptedMove {
                mac,
                from,
                metric,
                instance,
            } = entry;

            // The baseline first: what the new address's counters read
            // before it was delivered is not the customer's. One already on
            // the record is kept: it was saved before the address was
            // opened, so a later reading would count the customer's own
            // traffic since as if it came before the attachment. A new one
            // is saved before anything is opened, for the same reason.
            let established = sessions
                .lock()
                .await
                .get_session(mac)
                .is_some_and(|session| session.attachment_baseline.is_some());
            if metric == "bytes" && !established {
                let reading = match portal.poll_usage(mac).await {
                    Ok((reading, _)) => reading,
                    Err(e) => {
                        tracing::warn!(
                            mac = %mac,
                            error = %e,
                            "finishing an interrupted rebind: could not read the new address's counters, retrying next tick"
                        );
                        continue;
                    }
                };
                let established = {
                    let mut mgr = sessions.lock().await;
                    mgr.establish_attachment_baseline(mac, *instance, reading, config_dir)
                };
                if let Err(e) = established {
                    tracing::warn!(
                        mac = %mac,
                        error = %e,
                        "finishing an interrupted rebind: could not save the new address's metering baseline, retrying next tick"
                    );
                    continue;
                }
            }

            // Nothing is opened for a session that has run out since. A
            // purchase that took the address meanwhile carries the note, and
            // the move is finished for it below like any other.
            if move_has_run_out(sessions, mac, *instance).await {
                drop_move(sessions, portal.as_ref(), mac, from).await;
                continue;
            }

            if let Err(e) = portal.grant_access(mac).await {
                tracing::warn!(
                    mac = %mac,
                    error = %e,
                    "finishing an interrupted rebind: could not open the new address, retrying next tick"
                );
                continue;
            }

            // The session may have run out while its new address was being
            // opened. Nothing is left open for a session that is over. A
            // purchase that took the address in that while has its gate open
            // now, and the move is finished for it below.
            if move_has_run_out(sessions, mac, *instance).await {
                drop_move(sessions, portal.as_ref(), mac, from).await;
                continue;
            }
            if from != mac {
                close_vacated_gate(sessions, portal.as_ref(), from, FINISHING).await;
            }
            sessions.lock().await.rebind_gates_attempted(mac);
            finished.push(mac.clone());
        }
        // Written now rather than left to the debounced flush: a repaired
        // move is rare, and the file should stop saying "unfinished" as soon
        // as one is.
        if !finished.is_empty() {
            if let Err(e) = sessions.lock().await.save_now(config_dir) {
                tracing::warn!(error = %e, "could not save a finished rebind");
            }
        }
    }

    let snapshots: Vec<SessionSnapshot> = {
        let mgr = sessions.lock().await;
        mgr.sessions
            .iter()
            // A session whose move is not finished is neither metered nor
            // revoked: its counters belong to an attachment that is not
            // delivered yet, and reading them as its usage would revoke a
            // session over traffic that is not its customer's.
            .filter(|(_, s)| s.expiry > now && s.rebind_from.is_none())
            .map(|(mac, s)| SessionSnapshot {
                mac: mac.clone(),
                metric: s.metric.clone(),
                allotment: s.allotment,
                granted_at: s.granted_at,
                carried: s.carried,
                attachment_baseline: s.attachment_baseline.unwrap_or(0),
                instance: s.instance,
            })
            .collect()
    };

    let mut updates: Vec<(String, u64, u64)> = Vec::new();
    let mut to_revoke: Vec<(String, u64)> = Vec::new();

    for snap in &snapshots {
        if snap.metric == "bytes" {
            let reading = match portal.poll_usage(&snap.mac).await {
                Ok((used, _total)) => used,
                Err(e) => {
                    // An unreadable meter is no reading, not a reading of
                    // zero. Writing zero handed back everything the customer
                    // had consumed, and it is the normal state of an address
                    // a device has just rotated away from: the record must
                    // keep the last good reading for the rebind to carry.
                    tracing::debug!(
                        mac = %snap.mac,
                        error = %e,
                        "portal.poll_usage failed, keeping the last reading"
                    );
                    continue;
                }
            };
            let used = snap.carried + reading.saturating_sub(snap.attachment_baseline);
            updates.push((snap.mac.clone(), snap.instance, reading));
            if used >= snap.allotment {
                to_revoke.push((snap.mac.clone(), snap.instance));
            }
        } else if is_time_metric(&snap.metric) {
            let elapsed_ms = now.saturating_sub(snap.granted_at) * 1000;
            updates.push((snap.mac.clone(), snap.instance, elapsed_ms));
            if elapsed_ms >= snap.allotment {
                to_revoke.push((snap.mac.clone(), snap.instance));
            }
        }
    }

    // Applied under the lock, and only to the record each reading was taken
    // for: metering runs outside the ticket lock, so a rebind or a purchase
    // can have put another session at an address while its gate was being
    // asked. What was found out about the session that left is not done to
    // the one that came: a reading that used up the allotment of a session a
    // rebind has since displaced must not revoke the session moved there in
    // its place, nor close its gate.
    let mut revoked: Vec<String> = Vec::new();
    {
        let mut mgr = sessions.lock().await;
        let mut touched = false;
        for (mac, instance, reading) in &updates {
            if mgr.update_usage_if(mac, *instance, *reading) {
                touched = true;
            }
        }
        for (mac, instance) in &to_revoke {
            if mgr.revoke_session_if(mac, *instance) {
                revoked.push(mac.clone());
                touched = true;
            }
        }
        mgr.cleanup_expired();
        if touched {
            if let Err(e) = mgr.save_to_disk(config_dir) {
                tracing::warn!(error = %e, "failed to persist session updates to disk");
            }
        } else if let Err(e) = mgr.flush_if_dirty(config_dir) {
            tracing::warn!(error = %e, "failed to flush dirty sessions to disk");
        }
    }

    // A session can have been bought at the address since the one before it
    // was revoked: that one's gate is its own.
    for mac in &revoked {
        tracing::warn!(mac = %mac, "allotment reached, closing gate");
        close_vacated_gate(sessions, portal.as_ref(), mac, EXHAUSTED).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;

    /// One tick, with the ticket lock and the records to itself.
    async fn tick(sessions: &Arc<Mutex<SessionManager>>, portal: &Arc<dyn CaptivePortal>) {
        let tickets = Mutex::new(TicketState::new());
        let dir = tempfile::tempdir().unwrap();
        run_tick(sessions, portal, &tickets, dir.path()).await;
    }

    /// What a test wants to happen while the gate is inside one command.
    type Event = Box<dyn Fn() + Send + Sync>;

    struct MockPortal {
        usage_map: StdMutex<HashMap<String, u64>>,
        revoked: StdMutex<Vec<String>>,
        granted: StdMutex<Vec<String>>,
        fail_poll: StdMutex<bool>,
        fail_grant: StdMutex<bool>,
        /// What the gate was asked, in order.
        calls: StdMutex<Vec<String>>,
        /// What a test wants to happen while the gate is inside a command,
        /// each matched once against "<command> <address>".
        inside: StdMutex<Vec<(String, Event)>>,
    }

    impl MockPortal {
        fn new() -> Self {
            MockPortal {
                usage_map: StdMutex::new(HashMap::new()),
                revoked: StdMutex::new(Vec::new()),
                granted: StdMutex::new(Vec::new()),
                fail_poll: StdMutex::new(false),
                fail_grant: StdMutex::new(false),
                calls: StdMutex::new(Vec::new()),
                inside: StdMutex::new(Vec::new()),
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

        fn set_usage(&self, mac: &str, bytes: u64) {
            self.usage_map
                .lock()
                .unwrap()
                .insert(mac.to_string(), bytes);
        }

        fn set_fail_poll(&self, fail: bool) {
            *self.fail_poll.lock().unwrap() = fail;
        }

        fn was_revoked(&self, mac: &str) -> bool {
            self.revoked.lock().unwrap().iter().any(|m| m == mac)
        }

        fn was_granted(&self, mac: &str) -> bool {
            self.granted.lock().unwrap().iter().any(|m| m == mac)
        }

        fn set_fail_grant(&self, fail: bool) {
            *self.fail_grant.lock().unwrap() = fail;
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl CaptivePortal for MockPortal {
        async fn grant_access(&self, mac: &str) -> Result<(), crate::error::AppError> {
            if *self.fail_grant.lock().unwrap() {
                return Err(crate::error::AppError::Internal(
                    "mock grant failure".to_string(),
                ));
            }
            self.event_inside(&format!("grant {mac}"));
            self.granted.lock().unwrap().push(mac.to_string());
            self.calls.lock().unwrap().push(format!("grant {mac}"));
            Ok(())
        }

        async fn revoke_access(&self, mac: &str) -> Result<(), crate::error::AppError> {
            self.event_inside(&format!("revoke {mac}"));
            self.revoked.lock().unwrap().push(mac.to_string());
            self.calls.lock().unwrap().push(format!("revoke {mac}"));
            Ok(())
        }

        async fn poll_usage(&self, mac: &str) -> Result<(u64, u64), crate::error::AppError> {
            if *self.fail_poll.lock().unwrap() {
                return Err(crate::error::AppError::Internal(
                    "mock poll failure".to_string(),
                ));
            }
            self.event_inside(&format!("poll {mac}"));
            let usage = self
                .usage_map
                .lock()
                .unwrap()
                .get(mac)
                .copied()
                .unwrap_or(0);
            Ok((usage, 0))
        }

        async fn is_authenticated(&self, _mac: &str) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn test_monitor_creates_and_starts() {
        let sessions = Arc::new(Mutex::new(SessionManager::new()));
        let portal: Arc<dyn CaptivePortal> = Arc::new(MockPortal::new());
        let dir = tempfile::tempdir().unwrap();
        let monitor = Monitor::new(sessions, portal, Arc::new(Mutex::new(TicketState::new())))
            .with_interval(1)
            .with_config_dir(dir.path());
        let handle = monitor.start();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!handle.is_finished(), "monitor task should be running");
        handle.abort();
    }

    #[tokio::test]
    async fn test_bytes_session_expires_on_usage() {
        let mock = Arc::new(MockPortal::new());
        mock.set_usage("aa:bb:cc:dd:ee:02", 2_000_000);

        let sessions = Arc::new(Mutex::new(SessionManager::new()));
        {
            let mut mgr = sessions.lock().await;
            mgr.create_session("aa:bb:cc:dd:ee:02", 1024, "bytes", 3600);
        }

        let portal: Arc<dyn CaptivePortal> = mock.clone();
        let dir = tempfile::tempdir().unwrap();
        let monitor = Monitor::new(
            sessions.clone(),
            portal,
            Arc::new(Mutex::new(TicketState::new())),
        )
        .with_interval(1)
        .with_config_dir(dir.path());
        let handle = monitor.start();

        tokio::time::sleep(Duration::from_secs(3)).await;
        handle.abort();

        let mgr = sessions.lock().await;
        assert!(
            mgr.get_session("aa:bb:cc:dd:ee:02").is_none(),
            "bytes session should be revoked after usage exceeds allotment"
        );
        assert!(
            mock.was_revoked("aa:bb:cc:dd:ee:02"),
            "portal.revoke_access should be called for expired session"
        );
    }

    #[tokio::test]
    async fn test_ms_session_expires_on_time() {
        let sessions = Arc::new(Mutex::new(SessionManager::new()));
        let portal: Arc<dyn CaptivePortal> = Arc::new(MockPortal::new());
        {
            let mut mgr = sessions.lock().await;
            mgr.create_session("aa:bb:cc:dd:ee:03", 1, "milliseconds", 3600);
        }

        let dir = tempfile::tempdir().unwrap();
        let monitor = Monitor::new(
            sessions.clone(),
            portal,
            Arc::new(Mutex::new(TicketState::new())),
        )
        .with_interval(1)
        .with_config_dir(dir.path());
        let handle = monitor.start();

        tokio::time::sleep(Duration::from_secs(3)).await;
        handle.abort();

        let mgr = sessions.lock().await;
        assert!(
            mgr.get_session("aa:bb:cc:dd:ee:03").is_none(),
            "time session should be revoked after allotment exceeded"
        );
    }

    #[tokio::test]
    async fn test_portal_poll_error_doesnt_crash() {
        let mock = Arc::new(MockPortal::new());
        mock.set_fail_poll(true);

        let sessions = Arc::new(Mutex::new(SessionManager::new()));
        {
            let mut mgr = sessions.lock().await;
            mgr.create_session("aa:bb:cc:dd:ee:01", 1_000_000, "bytes", 3600);
        }

        let portal: Arc<dyn CaptivePortal> = mock.clone();
        let dir = tempfile::tempdir().unwrap();
        let monitor = Monitor::new(
            sessions.clone(),
            portal,
            Arc::new(Mutex::new(TicketState::new())),
        )
        .with_interval(1)
        .with_config_dir(dir.path());
        let handle = monitor.start();

        tokio::time::sleep(Duration::from_secs(3)).await;

        assert!(
            !handle.is_finished(),
            "monitor should still be running when portal.poll_usage errors"
        );

        {
            let mgr = sessions.lock().await;
            assert!(
                mgr.get_session("aa:bb:cc:dd:ee:01").is_some(),
                "session should persist when portal.poll_usage errors"
            );
        }

        handle.abort();
    }

    #[tokio::test]
    async fn an_unreadable_meter_keeps_the_last_reading() {
        let mock = Arc::new(MockPortal::new());
        let sessions = Arc::new(Mutex::new(SessionManager::new()));
        sessions
            .lock()
            .await
            .create_session("aa:bb:cc:dd:ee:03", 1_000_000, "bytes", 3600);
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        mock.set_usage("aa:bb:cc:dd:ee:03", 600);
        tick(&sessions, &portal).await;
        assert_eq!(
            sessions
                .lock()
                .await
                .get_session("aa:bb:cc:dd:ee:03")
                .unwrap()
                .used,
            600
        );

        // The address no longer answers: what a rotation looks like from here.
        mock.set_fail_poll(true);
        tick(&sessions, &portal).await;
        let mgr = sessions.lock().await;
        let session = mgr
            .get_session("aa:bb:cc:dd:ee:03")
            .expect("the record stays");
        assert_eq!(
            session.used, 600,
            "an unreadable meter is no reading of zero"
        );
        assert!(!mock.was_revoked("aa:bb:cc:dd:ee:03"));
        drop(mgr);

        mock.set_fail_poll(false);
        mock.set_usage("aa:bb:cc:dd:ee:03", 900);
        tick(&sessions, &portal).await;
        assert_eq!(
            sessions
                .lock()
                .await
                .get_session("aa:bb:cc:dd:ee:03")
                .unwrap()
                .used,
            900
        );
    }

    #[tokio::test]
    async fn a_moved_session_counts_what_it_carried_plus_its_new_attachment() {
        let mock = Arc::new(MockPortal::new());
        let sessions = Arc::new(Mutex::new(SessionManager::new()));
        {
            let mut mgr = sessions.lock().await;
            mgr.create_session("aa:bb:cc:dd:ee:04", 560, "bytes", 3600);
            let moved = mgr.sessions.get_mut("aa:bb:cc:dd:ee:04").unwrap();
            moved.carried = 500;
            moved.attachment_baseline = Some(100);
        }
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        // The counter already includes the 100 bytes before the baseline.
        mock.set_usage("aa:bb:cc:dd:ee:04", 150);
        tick(&sessions, &portal).await;
        assert_eq!(
            sessions
                .lock()
                .await
                .get_session("aa:bb:cc:dd:ee:04")
                .unwrap()
                .used,
            550
        );

        mock.set_usage("aa:bb:cc:dd:ee:04", 160);
        tick(&sessions, &portal).await;
        assert!(
            sessions
                .lock()
                .await
                .get_session("aa:bb:cc:dd:ee:04")
                .is_none(),
            "the carried total is what gets spent"
        );
        assert!(mock.was_revoked("aa:bb:cc:dd:ee:04"));
    }

    #[tokio::test]
    async fn an_unmoved_session_still_counts_its_own_counter() {
        let mock = Arc::new(MockPortal::new());
        let sessions = Arc::new(Mutex::new(SessionManager::new()));
        sessions
            .lock()
            .await
            .create_session("aa:bb:cc:dd:ee:05", 1_000, "bytes", 3600);
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        mock.set_usage("aa:bb:cc:dd:ee:05", 400);
        tick(&sessions, &portal).await;
        assert_eq!(
            sessions
                .lock()
                .await
                .get_session("aa:bb:cc:dd:ee:05")
                .unwrap()
                .used,
            400
        );
    }

    const MOVED_TO: &str = "02:11:22:33:44:66";
    const MOVED_FROM: &str = "02:11:22:33:44:55";

    /// A move saved and not finished: what a process that died in the middle
    /// of one leaves on disk. Built the way the route builds it, and read
    /// back the way a boot reads it. The directory stays alive as long as the
    /// test, so the file can be read afterwards.
    fn unfinished_move() -> (tempfile::TempDir, Arc<Mutex<SessionManager>>) {
        let mut before = SessionManager::new();
        before.create_session(MOVED_FROM, 1_000_000, "bytes", 3600);
        before.update_usage(MOVED_FROM, 400);
        before.sessions.get_mut(MOVED_FROM).unwrap().ticket_handle = Some("hndl".to_string());
        let dir = tempfile::tempdir().unwrap();
        before
            .rebind_move(MOVED_FROM, MOVED_TO, "hndl", None)
            .expect("the record moves");
        before.save_now(dir.path()).unwrap();
        let sessions = Arc::new(Mutex::new(SessionManager::load_from_disk(dir.path())));
        (dir, sessions)
    }

    /// The note that a move is not finished, on the moved record.
    async fn note_of(sessions: &Arc<Mutex<SessionManager>>) -> Option<String> {
        sessions
            .lock()
            .await
            .get_session(MOVED_TO)
            .unwrap()
            .rebind_from
            .clone()
    }

    #[tokio::test]
    async fn an_unfinished_move_is_finished_on_the_next_tick_from_the_baseline_up() {
        let (dir, sessions) = unfinished_move();
        assert_eq!(note_of(&sessions).await.as_deref(), Some(MOVED_FROM));
        let mock = Arc::new(MockPortal::new());
        // The new address's counters already stand somewhere: traffic that
        // is not the customer's.
        mock.set_usage(MOVED_TO, 9_000);
        let portal: Arc<dyn CaptivePortal> = mock.clone();
        let tickets = Mutex::new(TicketState::new());

        run_tick(&sessions, &portal, &tickets, dir.path()).await;

        assert_eq!(
            mock.calls(),
            [format!("grant {MOVED_TO}"), format!("revoke {MOVED_FROM}")],
            "the new address is opened, and only then is the old one closed"
        );
        let session = sessions.lock().await.get_session(MOVED_TO).unwrap().clone();
        assert_eq!(
            session.rebind_from, None,
            "and the record stops saying the move is unfinished"
        );
        assert_eq!(
            session.attachment_baseline,
            Some(9_000),
            "metered from where the new address's counters stood"
        );
        assert_eq!(
            session.used, 400,
            "so that traffic which is not the customer's is not charged to them"
        );
        let on_disk = SessionManager::load_from_disk(dir.path());
        let saved = on_disk.get_session(MOVED_TO).unwrap();
        assert_eq!(
            saved.rebind_from, None,
            "written at once, not left to a later flush"
        );
        assert_eq!(
            saved.attachment_baseline,
            Some(9_000),
            "together with the baseline"
        );
    }

    #[tokio::test]
    async fn an_unfinished_move_is_neither_metered_nor_revoked_and_keeps_the_old_address_open() {
        let (_dir, sessions) = unfinished_move();
        let mock = Arc::new(MockPortal::new());
        // Read as the customer's usage, this would exhaust the session many
        // times over.
        mock.set_usage(MOVED_TO, 90_000_000);
        mock.set_fail_grant(true);
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        tick(&sessions, &portal).await;

        // The guard is released before the tick below, which takes the lock.
        {
            let mgr = sessions.lock().await;
            let session = mgr.get_session(MOVED_TO).expect("the session stands");
            assert_eq!(
                session.used, 400,
                "traffic at an address the session is not delivered to yet is not charged"
            );
            assert_eq!(
                session.rebind_from.as_deref(),
                Some(MOVED_FROM),
                "the move stays unfinished"
            );
            assert!(
                !mock.was_revoked(MOVED_TO),
                "and the session is not revoked over it"
            );
            assert!(
                !mock.was_revoked(MOVED_FROM),
                "make before break: the old address stays open while the new one cannot be"
            );
        }

        mock.set_fail_grant(false);
        tick(&sessions, &portal).await;
        assert!(mock.was_granted(MOVED_TO));
        assert!(mock.was_revoked(MOVED_FROM));
        assert_eq!(note_of(&sessions).await, None);
        assert_eq!(
            sessions.lock().await.get_session(MOVED_TO).unwrap().used,
            400
        );
    }

    #[tokio::test]
    async fn finishing_a_move_waits_for_the_rebind_that_owns_it() {
        let (_dir, sessions) = unfinished_move();
        let mock = Arc::new(MockPortal::new());
        let portal: Arc<dyn CaptivePortal> = mock.clone();
        let tickets = Arc::new(Mutex::new(TicketState::new()));

        // A rebind is in flight. It holds the ticket lock for as long as it
        // works on the move.
        let held = tickets.lock().await;
        let monitor = tokio::spawn({
            let sessions = sessions.clone();
            let portal = portal.clone();
            let tickets = tickets.clone();
            async move {
                let dir = tempfile::tempdir().unwrap();
                run_tick(&sessions, &portal, &tickets, dir.path()).await;
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!monitor.is_finished(), "the monitor waits for the lock");
        assert!(mock.calls().is_empty(), "and touches no gate meanwhile");

        drop(held);
        monitor.await.unwrap();
        assert!(mock.was_granted(MOVED_TO));
        assert!(mock.was_revoked(MOVED_FROM));
        assert_eq!(note_of(&sessions).await, None);
    }

    #[tokio::test]
    async fn an_unfinished_move_stays_unfinished_while_its_baseline_cannot_be_read() {
        let (_dir, sessions) = unfinished_move();
        let mock = Arc::new(MockPortal::new());
        mock.set_fail_poll(true);
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        tick(&sessions, &portal).await;
        assert!(
            mock.calls().is_empty(),
            "no gate is touched before the baseline is known"
        );
        assert_eq!(note_of(&sessions).await.as_deref(), Some(MOVED_FROM));

        mock.set_fail_poll(false);
        tick(&sessions, &portal).await;
        assert_eq!(
            mock.calls(),
            [format!("grant {MOVED_TO}"), format!("revoke {MOVED_FROM}")]
        );
        assert_eq!(note_of(&sessions).await, None);
    }

    #[tokio::test]
    async fn an_unfinished_move_whose_session_has_run_out_closes_a_gate_at_each_end_and_goes() {
        let (_dir, sessions) = unfinished_move();
        sessions
            .lock()
            .await
            .sessions
            .get_mut(MOVED_TO)
            .unwrap()
            .expiry = 1;
        let mock = Arc::new(MockPortal::new());
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        tick(&sessions, &portal).await;

        assert_eq!(
            mock.calls(),
            [format!("revoke {MOVED_TO}"), format!("revoke {MOVED_FROM}")],
            "nothing is opened for a session that is over, and both ends of the move are closed"
        );
        assert!(
            sessions.lock().await.get_session(MOVED_TO).is_none(),
            "and the record goes"
        );
    }

    #[tokio::test]
    async fn finishing_a_move_keeps_the_baseline_the_record_already_has() {
        let (dir, sessions) = unfinished_move();
        // The gate was opened, and the process died before the move was
        // marked finished. The baseline the address was opened on is on the
        // record: it was saved before anything was opened.
        {
            let mut mgr = sessions.lock().await;
            mgr.set_attachment_baseline(MOVED_TO, 9_000);
            mgr.save_now(dir.path()).unwrap();
        }
        // The customer has used the new address since.
        let mock = Arc::new(MockPortal::new());
        mock.set_usage(MOVED_TO, 9_500);
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        tick(&sessions, &portal).await;
        assert_eq!(note_of(&sessions).await, None, "the move is finished");
        tick(&sessions, &portal).await;

        let session = sessions.lock().await.get_session(MOVED_TO).unwrap().clone();
        assert_eq!(
            session.attachment_baseline,
            Some(9_000),
            "the baseline is not read again"
        );
        assert_eq!(
            session.used, 900,
            "so what the customer used since the address was opened is charged: 400 carried, 500 since"
        );
    }

    #[tokio::test]
    async fn finishing_a_move_opens_nothing_until_a_new_baseline_is_saved() {
        let (dir, sessions) = unfinished_move();
        let mock = Arc::new(MockPortal::new());
        let portal: Arc<dyn CaptivePortal> = mock.clone();
        let tickets = Mutex::new(TicketState::new());
        // Not a directory: nothing can be saved there.
        let nowhere = tempfile::NamedTempFile::new().unwrap();

        run_tick(&sessions, &portal, &tickets, nowhere.path()).await;

        assert!(
            mock.calls().is_empty(),
            "nothing is opened for a baseline that is not on disk: {:?}",
            mock.calls()
        );
        assert_eq!(note_of(&sessions).await.as_deref(), Some(MOVED_FROM));
        assert_eq!(
            sessions
                .lock()
                .await
                .get_session(MOVED_TO)
                .unwrap()
                .attachment_baseline,
            None,
            "a baseline that did not reach the disk is not kept as one"
        );

        // Where it can be saved, it is, before anything is opened.
        run_tick(&sessions, &portal, &tickets, dir.path()).await;

        assert_eq!(
            mock.calls(),
            [format!("grant {MOVED_TO}"), format!("revoke {MOVED_FROM}"),]
        );
        assert_eq!(note_of(&sessions).await, None);
        let baseline = sessions
            .lock()
            .await
            .get_session(MOVED_TO)
            .unwrap()
            .attachment_baseline;
        assert_eq!(baseline, Some(0), "the reading taken this time");
        let on_disk = SessionManager::load_from_disk(dir.path());
        assert_eq!(
            on_disk.get_session(MOVED_TO).unwrap().attachment_baseline,
            Some(0),
            "and it is on disk"
        );
    }

    #[tokio::test]
    async fn a_move_whose_session_runs_out_as_recovery_opens_its_new_address_gets_it_closed_again()
    {
        let (_dir, sessions) = unfinished_move();
        let mock = Arc::new(MockPortal::new());
        {
            let sessions = sessions.clone();
            mock.while_inside(format!("grant {MOVED_TO}"), move || {
                sessions
                    .try_lock()
                    .unwrap()
                    .sessions
                    .get_mut(MOVED_TO)
                    .unwrap()
                    .expiry = 1;
            });
        }
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        tick(&sessions, &portal).await;

        assert_eq!(
            mock.calls(),
            [
                format!("grant {MOVED_TO}"),
                format!("revoke {MOVED_TO}"),
                format!("revoke {MOVED_FROM}"),
            ],
            "the address that was just opened is closed again, and so is the one the move came from"
        );
        assert!(
            sessions.lock().await.get_session(MOVED_TO).is_none(),
            "and the record goes"
        );
    }

    /// The gate is asked for a reading with the locks released. A rebind can
    /// have put another session at the address before the reading comes
    /// back, and what the reading says about the one that left is not done
    /// to the one that came.
    #[tokio::test]
    async fn a_reading_of_the_session_a_rebind_displaced_is_not_applied_to_the_one_moved_there() {
        let mut records = SessionManager::new();
        records.create_session(MOVED_TO, 1_000, "bytes", 3600);
        records.update_usage(MOVED_TO, 900);
        records.create_session(MOVED_FROM, 1_000_000, "bytes", 3600);
        records.sessions.get_mut(MOVED_FROM).unwrap().ticket_handle = Some("hndl".to_string());
        let sessions = Arc::new(Mutex::new(records));
        let mock = Arc::new(MockPortal::new());
        // Enough to use up the session at the address as it stood when the
        // reading was asked for.
        mock.set_usage(MOVED_TO, 9_500);
        {
            let sessions = sessions.clone();
            mock.while_inside(format!("poll {MOVED_TO}"), move || {
                sessions
                    .try_lock()
                    .unwrap()
                    .rebind_move(MOVED_FROM, MOVED_TO, "hndl", None)
                    .expect("the record moves");
            });
        }
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        tick(&sessions, &portal).await;

        let moved = sessions
            .lock()
            .await
            .get_session(MOVED_TO)
            .expect("the moved session stands")
            .clone();
        assert_eq!(
            moved.allotment, 1_000_000,
            "it is not revoked over a reading of the session it displaced"
        );
        assert!(
            !mock.was_revoked(MOVED_TO),
            "and its gate is not closed: {:?}",
            mock.calls()
        );
        assert!(mock.calls().is_empty());

        // The next tick finishes the move as any other.
        tick(&sessions, &portal).await;
        assert_eq!(
            mock.calls(),
            [format!("grant {MOVED_TO}"), format!("revoke {MOVED_FROM}"),]
        );
        assert!(sessions.lock().await.get_session(MOVED_TO).is_some());
    }

    /// Purchases take no ticket lock, so a session can be bought at either
    /// end of a move while its gates are being worked on. A session standing
    /// at an address owns its gate, and it is not closed on that address.
    #[tokio::test]
    async fn a_session_bought_at_the_address_a_move_came_from_keeps_its_gate() {
        let (_dir, sessions) = unfinished_move();
        sessions
            .lock()
            .await
            .create_session(MOVED_FROM, 7_000, "bytes", 3600);
        let mock = Arc::new(MockPortal::new());
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        tick(&sessions, &portal).await;

        assert_eq!(note_of(&sessions).await, None, "the move is finished");
        assert_eq!(
            mock.calls(),
            [format!("grant {MOVED_TO}")],
            "and the address it came from is left alone"
        );
        assert_eq!(
            sessions
                .lock()
                .await
                .get_session(MOVED_FROM)
                .unwrap()
                .allotment,
            7_000
        );
    }

    #[tokio::test]
    async fn a_session_bought_at_the_old_address_as_its_gate_was_being_closed_has_it_opened_again()
    {
        let (_dir, sessions) = unfinished_move();
        let mock = Arc::new(MockPortal::new());
        {
            let sessions = sessions.clone();
            mock.while_inside(format!("revoke {MOVED_FROM}"), move || {
                sessions
                    .try_lock()
                    .unwrap()
                    .create_session(MOVED_FROM, 7_000, "bytes", 3600);
            });
        }
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        tick(&sessions, &portal).await;

        assert_eq!(
            mock.calls(),
            [
                format!("grant {MOVED_TO}"),
                format!("revoke {MOVED_FROM}"),
                format!("grant {MOVED_FROM}"),
            ],
            "the close took the gate the purchase had just been given, so it is opened again"
        );
        assert_eq!(note_of(&sessions).await, None);
        assert_eq!(
            sessions
                .lock()
                .await
                .get_session(MOVED_FROM)
                .unwrap()
                .allotment,
            7_000
        );
    }

    #[tokio::test]
    async fn an_ended_move_leaves_the_gate_of_a_session_bought_at_either_end_alone() {
        let (_dir, sessions) = unfinished_move();
        {
            let mut mgr = sessions.lock().await;
            mgr.sessions.get_mut(MOVED_TO).unwrap().expiry = 1;
            mgr.create_session(MOVED_FROM, 7_000, "bytes", 3600);
        }
        let mock = Arc::new(MockPortal::new());
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        tick(&sessions, &portal).await;

        assert_eq!(
            mock.calls(),
            [format!("revoke {MOVED_TO}")],
            "only the address nobody stands at is closed"
        );
        assert!(sessions.lock().await.get_session(MOVED_TO).is_none());
        assert!(sessions.lock().await.get_session(MOVED_FROM).is_some());
    }

    #[tokio::test]
    async fn a_session_bought_where_one_ran_out_as_its_gate_was_being_closed_keeps_its_gate() {
        const MAC: &str = "02:11:22:33:44:77";
        let mut records = SessionManager::new();
        records.create_session(MAC, 1_000, "bytes", 3600);
        let sessions = Arc::new(Mutex::new(records));
        let mock = Arc::new(MockPortal::new());
        mock.set_usage(MAC, 9_500);
        {
            let sessions = sessions.clone();
            mock.while_inside(format!("revoke {MAC}"), move || {
                sessions
                    .try_lock()
                    .unwrap()
                    .create_session(MAC, 7_000, "bytes", 3600);
            });
        }
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        tick(&sessions, &portal).await;

        assert_eq!(
            mock.calls(),
            [format!("revoke {MAC}"), format!("grant {MAC}")],
            "the session that ran out is closed, and the one bought as it was being closed is opened again"
        );
        assert_eq!(
            sessions.lock().await.get_session(MAC).unwrap().allotment,
            7_000
        );
    }

    /// A purchase that takes the place of an unfinished move takes over its
    /// note. Recovery finishes the move for it: the gate of its address
    /// opened, once a baseline is on disk, and the address the move came
    /// from closed, unless a session stands there, as when the rebind that
    /// made the move failed and put its session back.
    #[tokio::test]
    async fn recovery_finishes_a_move_a_purchase_took_over_and_leaves_a_session_back_at_the_old_address_alone(
    ) {
        let (_dir, sessions) = unfinished_move();
        {
            let mut mgr = sessions.lock().await;
            mgr.create_session(MOVED_TO, 7_000, "bytes", 3600);
            mgr.create_session(MOVED_FROM, 9_000, "bytes", 3600);
        }
        let mock = Arc::new(MockPortal::new());
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        tick(&sessions, &portal).await;

        assert_eq!(
            mock.calls(),
            [format!("grant {MOVED_TO}")],
            "the purchase's gate is opened, and the old address is left alone: a session stands there"
        );
        assert_eq!(
            note_of(&sessions).await,
            None,
            "the note is retired with the move"
        );
        assert_eq!(
            sessions
                .lock()
                .await
                .get_session(MOVED_TO)
                .unwrap()
                .allotment,
            7_000
        );
        assert_eq!(
            sessions
                .lock()
                .await
                .get_session(MOVED_FROM)
                .unwrap()
                .allotment,
            9_000
        );
    }

    /// The purchase can land while recovery is opening the new address. The
    /// address is open then, and the purchase's record stands there with the
    /// note: the move is finished for it like any other. The old address is
    /// closed, the note retired, and the purchase's record left as it is.
    #[tokio::test]
    async fn a_purchase_taking_over_a_move_as_recovery_opens_its_new_address_gets_it_finished() {
        let (_dir, sessions) = unfinished_move();
        let mock = Arc::new(MockPortal::new());
        {
            let sessions = sessions.clone();
            mock.while_inside(format!("grant {MOVED_TO}"), move || {
                sessions
                    .try_lock()
                    .unwrap()
                    .create_session(MOVED_TO, 7_000, "bytes", 3600);
            });
        }
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        tick(&sessions, &portal).await;

        assert_eq!(
            mock.calls(),
            [format!("grant {MOVED_TO}"), format!("revoke {MOVED_FROM}"),],
            "the new address is open, and the old one is closed behind it"
        );
        assert_eq!(
            note_of(&sessions).await,
            None,
            "the note is retired with the move"
        );
        let purchase = sessions.lock().await.get_session(MOVED_TO).unwrap().clone();
        assert_eq!(
            (purchase.allotment, purchase.used, purchase.rebind_from),
            (7_000, 0, None),
            "and the purchase's record is left as it is"
        );

        // It is an ordinary session now.
        tick(&sessions, &portal).await;
        assert_eq!(mock.calls().len(), 2, "{:?}", mock.calls());
    }

    /// A payment opens the gate of an attachment whose move is not finished
    /// nowhere but in the move: opened before its metering baseline is on
    /// disk, the attachment would take traffic that is nobody's.
    #[tokio::test]
    async fn a_payment_opens_nothing_for_an_attachment_whose_move_is_unfinished() {
        let (_dir, sessions) = unfinished_move();
        let mock = Arc::new(MockPortal::new());
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        open_paid_gate(&sessions, portal.as_ref(), MOVED_TO)
            .await
            .expect("nothing is asked for");

        assert!(mock.calls().is_empty(), "{:?}", mock.calls());
    }

    /// A rebind carries a session away from its address while a payment is
    /// opening that address's gate, and closes the old gate itself. The gate
    /// the payment asked for may be opened after that close. It is looked at
    /// again, and closed, so that no address is left open with nobody behind
    /// it. The session, where it is now, is delivered by its own move.
    #[tokio::test]
    async fn a_gate_a_payment_opened_for_a_session_a_rebind_carried_away_is_closed_again() {
        const HERE: &str = "02:11:22:33:44:77";
        const THERE: &str = "02:11:22:33:44:78";
        let mut mgr = SessionManager::new();
        mgr.create_session(HERE, 1_000, "bytes", 3600);
        let session = mgr.sessions.get_mut(HERE).unwrap();
        session.ticket_handle = Some("hndl".to_string());
        session.ticket_expires_at = now_secs() + 3600;
        let sessions = Arc::new(Mutex::new(mgr));
        let mock = Arc::new(MockPortal::new());
        {
            let sessions = sessions.clone();
            mock.while_inside(format!("grant {HERE}"), move || {
                // The rebind: the session is carried to another address,
                // and this address's gate is closed behind it.
                let mut mgr = sessions.try_lock().unwrap();
                mgr.rebind_move(HERE, THERE, "hndl", None)
                    .expect("the record moves");
                mgr.sessions.get_mut(THERE).unwrap().rebind_from = None;
            });
        }
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        open_paid_gate(&sessions, portal.as_ref(), HERE)
            .await
            .expect("the gate opens");

        assert_eq!(
            mock.calls(),
            [format!("grant {HERE}"), format!("revoke {HERE}"),],
            "the address is not left open with nobody behind it"
        );
    }

    /// A session that stays where it is keeps the gate its payment opened.
    #[tokio::test]
    async fn a_gate_a_payment_opened_for_a_session_that_stays_is_left_open() {
        const HERE: &str = "02:11:22:33:44:77";
        let mut mgr = SessionManager::new();
        mgr.create_session(HERE, 1_000, "bytes", 3600);
        let sessions = Mutex::new(mgr);
        let mock = Arc::new(MockPortal::new());
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        open_paid_gate(&sessions, portal.as_ref(), HERE)
            .await
            .expect("the gate opens");

        assert_eq!(mock.calls(), [format!("grant {HERE}")]);
    }

    /// A gate that cannot be opened is the payment's to hear of, and of
    /// that alone: nothing else is asked for.
    #[tokio::test]
    async fn a_payment_whose_gate_cannot_be_opened_hears_of_it_and_of_nothing_else() {
        const HERE: &str = "02:11:22:33:44:77";
        let mut mgr = SessionManager::new();
        mgr.create_session(HERE, 1_000, "bytes", 3600);
        let sessions = Mutex::new(mgr);
        let mock = Arc::new(MockPortal::new());
        mock.set_fail_grant(true);
        let portal: Arc<dyn CaptivePortal> = mock.clone();

        assert!(open_paid_gate(&sessions, portal.as_ref(), HERE)
            .await
            .is_err());

        assert!(
            mock.calls().is_empty(),
            "nothing else is asked for: {:?}",
            mock.calls()
        );
    }
}
