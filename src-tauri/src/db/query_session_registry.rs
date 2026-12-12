//! Connection-scoped, bounded SQL session leases + manual transaction timeout enforcement.
//! No credentials or durable storage.
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use crate::db::{
    driver::Driver,
    query_control::{QueryGuard, RunningQueries},
    query_session::TransactionAction,
    DbError,
};

const MAX_PER_CONNECTION: usize = 16;
const MAX_TOTAL: usize = 128;
pub const SESSION_LEASE_SECONDS: u64 = 30 * 60;
/// Default maximum lifetime for an uncommitted manual transaction (not refreshed by `ping`).
pub const DEFAULT_MANUAL_TX_TIMEOUT_SECS: u64 = 300;

struct Entry {
    parent: String,
    driver: Option<Arc<dyn Driver>>,
    cancelled: CancellationToken,
    touched: Instant,
    /// Independent timestamp for when a manual transaction started; NEVER refreshed by `ping`/`touch`.
    tx_started_at: Option<Instant>,
    /// Timeout after which an open manual transaction is automatically rolled back.
    tx_timeout: Duration,
    /// Marked true when the reaper automatically rolls back an expired manual transaction.
    auto_rolled_back: bool,
    operation: Arc<tokio::sync::Mutex<()>>,
}

struct Inner {
    entries: Mutex<HashMap<String, Entry>>,
    running: RunningQueries,
    reaper_started: AtomicBool,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for (id, entry) in self.entries.get_mut().drain() {
            entry.cancelled.cancel();
            self.running.cancel_connection(&id);
            if let Some(driver) = entry.driver {
                driver.close();
            }
        }
    }
}

#[derive(Clone)]
pub struct QuerySessions {
    inner: Arc<Inner>,
}

pub(crate) struct OpeningSession {
    registry: QuerySessions,
    pub id: String,
    pub cancel: CancellationToken,
    activated: bool,
}

impl Drop for OpeningSession {
    fn drop(&mut self) {
        if !self.activated {
            if let Some(entry) = self.registry.inner.entries.lock().remove(&self.id) {
                entry.cancelled.cancel();
                if let Some(driver) = entry.driver {
                    driver.close();
                }
            }
        }
    }
}

fn missing() -> DbError {
    DbError::NotFound("SQL query session (closed, expired, or owned by another connection)".into())
}

impl QuerySessions {
    pub fn new(running: RunningQueries) -> Self {
        Self {
            inner: Arc::new(Inner {
                entries: Mutex::new(HashMap::new()),
                running,
                reaper_started: AtomicBool::new(false),
            }),
        }
    }

    /// Caller holds the parent-connection map lock while reserving, preventing disconnect/create races.
    #[cfg(test)]
    pub(crate) fn reserve(&self, parent: &str) -> Result<OpeningSession, DbError> {
        self.reserve_with_tx_timeout(parent, None)
    }

    pub(crate) fn reserve_with_tx_timeout(
        &self,
        parent: &str,
        tx_timeout_secs: Option<u64>,
    ) -> Result<OpeningSession, DbError> {
        let mut entries = self.inner.entries.lock();
        if entries.len() >= MAX_TOTAL
            || entries.values().filter(|e| e.parent == parent).count() >= MAX_PER_CONNECTION
        {
            return Err(DbError::Unsupported(
                "Too many SQL sessions; close unused query tabs".into(),
            ));
        }
        let id = format!("sql-{:032x}", rand::random::<u128>());
        let cancel = CancellationToken::new();
        let tx_timeout = Duration::from_secs(
            tx_timeout_secs
                .filter(|s| *s > 0)
                .unwrap_or(DEFAULT_MANUAL_TX_TIMEOUT_SECS),
        );
        entries.insert(
            id.clone(),
            Entry {
                parent: parent.into(),
                driver: None,
                cancelled: cancel.clone(),
                touched: Instant::now(),
                tx_started_at: None,
                tx_timeout,
                auto_rolled_back: false,
                operation: Arc::new(tokio::sync::Mutex::new(())),
            },
        );
        drop(entries);
        self.start_reaper();
        Ok(OpeningSession {
            registry: self.clone(),
            id,
            cancel,
            activated: false,
        })
    }

    pub(crate) fn activate(
        &self,
        ticket: &mut OpeningSession,
        driver: Arc<dyn Driver>,
    ) -> Result<(), DbError> {
        let mut entries = self.inner.entries.lock();
        let Some(entry) = entries
            .get_mut(&ticket.id)
            .filter(|e| !e.cancelled.is_cancelled())
        else {
            driver.close();
            return Err(missing());
        };
        entry.driver = Some(driver);
        entry.touched = Instant::now();
        ticket.activated = true;
        Ok(())
    }

    fn usable(entry: &Entry, parent: &str) -> bool {
        entry.parent == parent
            && !entry.cancelled.is_cancelled()
            && entry.touched.elapsed() < Duration::from_secs(SESSION_LEASE_SECONDS)
    }

    pub(crate) fn driver(&self, parent: &str, id: &str) -> Result<Arc<dyn Driver>, DbError> {
        let mut entries = self.inner.entries.lock();
        let entry = entries
            .get_mut(id)
            .filter(|e| Self::usable(e, parent))
            .ok_or_else(missing)?;
        let driver = entry.driver.clone().ok_or_else(missing)?;
        // Touch refreshes the session lease ONLY — NEVER `tx_started_at`!
        entry.touched = Instant::now();
        Ok(driver)
    }

    /// Register cancellation under the SAME critical section as lookup, so close
    /// cannot miss an execution between looking up its driver and registering it.
    pub(crate) fn acquire(
        &self,
        parent: &str,
        id: &str,
        execution: &str,
    ) -> Result<(Arc<dyn Driver>, Arc<tokio::sync::Mutex<()>>, QueryGuard), DbError> {
        let mut entries = self.inner.entries.lock();
        let entry = entries
            .get_mut(id)
            .filter(|e| Self::usable(e, parent))
            .ok_or_else(missing)?;
        let driver = entry.driver.clone().ok_or_else(missing)?;
        let guard = self.inner.running.register(id, execution)?;
        entry.touched = Instant::now();
        Ok((driver, entry.operation.clone(), guard))
    }

    pub(crate) fn touch(&self, parent: &str, id: &str) -> Result<(), DbError> {
        self.driver(parent, id).map(|_| ())
    }

    /// Record that a manual transaction is now open (idempotent if already open).
    pub(crate) fn mark_transaction_started(&self, parent: &str, id: &str) {
        let mut entries = self.inner.entries.lock();
        if let Some(entry) = entries.get_mut(id).filter(|e| Self::usable(e, parent)) {
            if entry.tx_started_at.is_none() {
                entry.tx_started_at = Some(Instant::now());
            }
            entry.auto_rolled_back = false;
        }
    }

    /// Record that a manual transaction has committed or rolled back explicitly.
    pub(crate) fn mark_transaction_ended(&self, parent: &str, id: &str) {
        let mut entries = self.inner.entries.lock();
        if let Some(entry) = entries.get_mut(id).filter(|e| e.parent == parent) {
            entry.tx_started_at = None;
            entry.auto_rolled_back = false;
        }
    }

    /// True if the last manual transaction on this session was automatically rolled back on timeout.
    pub(crate) fn is_auto_rolled_back(&self, parent: &str, id: &str) -> bool {
        let entries = self.inner.entries.lock();
        entries
            .get(id)
            .is_some_and(|e| Self::usable(e, parent) && e.auto_rolled_back)
    }

    /// True if `parent` currently owns at least one active, uncancelled SQL query session.
    /// Used by `idle_disconnect_secs` so connections with active sessions are never reaped.
    pub fn has_active_sessions(&self, parent: &str) -> bool {
        let entries = self.inner.entries.lock();
        entries.values().any(|e| Self::usable(e, parent))
    }

    pub(crate) fn cancel(&self, parent: &str, id: &str, execution: &str) -> Result<(), DbError> {
        let driver = self.driver(parent, id)?;
        if !driver.supports_query_cancel() {
            return Err(DbError::Unsupported(
                "This engine cannot interrupt a statement without closing its SQL session".into(),
            ));
        }
        self.inner.running.cancel(id, execution)
    }

    pub(crate) async fn close(&self, parent: &str, id: &str) -> Result<(), DbError> {
        let entry = {
            let mut entries = self.inner.entries.lock();
            let Some(existing) = entries.get(id) else {
                return Ok(());
            };
            if existing.parent != parent {
                return Err(missing());
            }
            entries.remove(id).expect("validated session")
        };
        self.retire(id, entry).await;
        Ok(())
    }

    pub(crate) async fn close_parent(&self, parent: &str) {
        let retired = {
            let mut entries = self.inner.entries.lock();
            let ids: Vec<_> = entries
                .iter()
                .filter(|(_, e)| e.parent == parent)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| entries.remove(&id).map(|entry| (id, entry)))
                .collect::<Vec<_>>()
        };
        futures_util::future::join_all(
            retired
                .into_iter()
                .map(|(id, entry)| async move { self.retire(&id, entry).await }),
        )
        .await;
    }

    async fn retire(&self, id: &str, entry: Entry) {
        entry.cancelled.cancel();
        self.inner.running.cancel_connection(id);
        if let Some(driver) = entry.driver {
            // Cleanup must survive the caller dropping its HTTP/IPC future.
            let task = tokio::spawn(async move {
                struct CloseOnDrop(Arc<dyn Driver>);
                impl Drop for CloseOnDrop {
                    fn drop(&mut self) {
                        self.0.close();
                    }
                }
                let closing = CloseOnDrop(driver);
                let _ = tokio::time::timeout(
                    Duration::from_secs(6),
                    closing.0.close_query_session(),
                )
                .await;
            });
            let _ = task.await;
        }
    }

    /// Roll back any manual transaction whose independent `tx_started_at` exceeded `tx_timeout`.
    pub(crate) async fn rollback_expired_transactions_at(&self, now: Instant) {
        let expired: Vec<(String, Arc<dyn Driver>, Arc<tokio::sync::Mutex<()>>)> = {
            let mut entries = self.inner.entries.lock();
            let mut list = Vec::new();
            for (id, entry) in entries.iter_mut() {
                if entry.cancelled.is_cancelled() {
                    continue;
                }
                if let Some(started) = entry.tx_started_at {
                    if now.saturating_duration_since(started) >= entry.tx_timeout {
                        if let Some(driver) = entry.driver.clone() {
                            entry.tx_started_at = None;
                            entry.auto_rolled_back = true;
                            list.push((id.clone(), driver, entry.operation.clone()));
                        }
                    }
                }
            }
            list
        };
        for (_id, driver, operation) in expired {
            let _op = operation.lock().await;
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                driver.transaction_command(TransactionAction::Rollback, CancellationToken::new()),
            )
            .await;
        }
    }

    pub(crate) async fn reap_expired_at(&self, now: Instant) {
        self.rollback_expired_transactions_at(now).await;
        let retired = {
            let mut entries = self.inner.entries.lock();
            let ids: Vec<_> = entries
                .iter()
                .filter(|(_, e)| {
                    now.saturating_duration_since(e.touched)
                        >= Duration::from_secs(SESSION_LEASE_SECONDS)
                })
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| entries.remove(&id).map(|entry| (id, entry)))
                .collect::<Vec<_>>()
        };
        futures_util::future::join_all(
            retired
                .into_iter()
                .map(|(id, entry)| async move { self.retire(&id, entry).await }),
        )
        .await;
    }

    fn start_reaper(&self) {
        if self.inner.reaper_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            let mut ticks: u64 = 0;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let registry = QuerySessions { inner };
                let now = Instant::now();
                ticks = ticks.wrapping_add(1);
                if ticks % 30 == 0 {
                    registry.reap_expired_at(now).await;
                } else {
                    registry.rollback_expired_transactions_at(now).await;
                }
            }
        });
    }

    pub fn count(&self) -> usize {
        self.inner.entries.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{
        driver::{connect, ConnectArgs},
        DatabaseType,
    };
    use serde_json::json;

    async fn sqlite() -> Arc<dyn Driver> {
        connect(&ConnectArgs {
            db_type: DatabaseType::Sqlite,
            host: ":memory:".into(),
            port: 0,
            user: String::new(),
            ..Default::default()
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn abandoned_opening_releases_its_slot() {
        let sessions = QuerySessions::new(RunningQueries::default());
        let ticket = sessions.reserve("a").unwrap();
        let cancel = ticket.cancel.clone();
        assert_eq!(sessions.count(), 1);
        drop(ticket);
        assert_eq!(sessions.count(), 0);
        assert!(cancel.is_cancelled());
    }

    #[tokio::test]
    async fn parent_close_during_opening_rejects_late_activation() {
        let sessions = QuerySessions::new(RunningQueries::default());
        let mut ticket = sessions.reserve("a").unwrap();
        sessions.close_parent("a").await;
        let child = sqlite().await;
        assert!(sessions.activate(&mut ticket, child.clone()).is_err());
        assert!(child.query("SELECT 1", 1).await.is_err());
        assert_eq!(sessions.count(), 0);
    }

    #[tokio::test]
    async fn expired_lease_rolls_back_the_actual_database_transaction() {
        let sessions = QuerySessions::new(RunningQueries::default());
        let parent = sqlite().await;
        parent
            .query("CREATE TABLE lease_data(id INT)", 0)
            .await
            .unwrap();
        let child = parent.fork_query_session().await.unwrap();
        let mut ticket = sessions.reserve("a").unwrap();
        sessions.activate(&mut ticket, child.clone()).unwrap();
        child.query("BEGIN", 0).await.unwrap();
        child
            .query("INSERT INTO lease_data VALUES(1)", 0)
            .await
            .unwrap();
        sessions
            .reap_expired_at(Instant::now() + Duration::from_secs(SESSION_LEASE_SECONDS + 1))
            .await;
        assert_eq!(sessions.count(), 0);
        assert!(sessions.touch("a", &ticket.id).is_err());
        assert_eq!(
            parent
                .query("SELECT COUNT(*) FROM lease_data", 1)
                .await
                .unwrap()
                .rows[0][0],
            json!(0)
        );
        sessions.close("a", &ticket.id).await.unwrap(); // idempotent close of an expired lease
    }
}
