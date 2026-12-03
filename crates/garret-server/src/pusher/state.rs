//! State shared by the HTTP handlers, the admin socket, GC and fsck.

use std::sync::Arc;

use crate::{
    auth::Authenticator,
    db,
    inflight::InFlight,
    narinfo::SigningKeyFile,
    storage::{Storage, UploadLimits},
};
use anyhow::Result;
use parking_lot::Mutex;
use tokio::sync::Semaphore;

use crate::pusher::gc;

pub(crate) struct AppState {
    pub conn: Arc<Mutex<rusqlite::Connection>>,
    /// The database file, for `garret-admin backup` to copy on a connection
    /// of its own.
    pub db_path: String,
    pub storage: Storage,
    pub keys: Vec<SigningKeyFile>,
    pub store_dir: String,
    pub auth: Authenticator,
    pub limits: UploadLimits,
    pub uploads: Arc<Semaphore>,
    pub in_flight: InFlight,
    /// How old a rowless blob must be before the sweep and fsck treat it as
    /// an orphan.
    pub orphan_grace: std::time::Duration,
    /// `None` without a `[gc]` section.
    pub gc: Option<Arc<gc::Gc>>,
}

/// Runs a database call on the Pusher's connection; see [`db::run_locked`].
pub(crate) async fn db_run<T, F>(conn: &Arc<Mutex<rusqlite::Connection>>, f: F) -> Result<T>
where
    F: FnOnce(&mut rusqlite::Connection) -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    db::run_locked(conn, "pusher", true, None, f).await
}

/// [`db_run`] without a span of its own, for a loop that runs one query per
/// candidate (GC eviction).
pub(crate) async fn db_run_quiet<T, F>(conn: &Arc<Mutex<rusqlite::Connection>>, f: F) -> Result<T>
where
    F: FnOnce(&mut rusqlite::Connection) -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    db::run_locked(conn, "pusher", false, None, f).await
}

#[cfg(test)]
pub(crate) mod testing {
    use std::time::Duration;

    use crate::{db, testing::unreachable_storage};

    use super::*;

    pub(crate) async fn test_state(conn: rusqlite::Connection) -> Arc<AppState> {
        test_state_with_storage(conn, unreachable_storage().await).await
    }

    pub(crate) async fn test_state_with_storage(
        conn: rusqlite::Connection,
        storage: Storage,
    ) -> Arc<AppState> {
        Arc::new(AppState {
            conn: Arc::new(Mutex::new(conn)),
            db_path: ":memory:".into(),
            storage,
            keys: vec![],
            store_dir: "/nix/store".into(),
            auth: Authenticator::new(vec![crate::testing::dev_issuer("unused")]).unwrap(),
            limits: UploadLimits::new(1024 * 1024, 4, 4 * 1024 * 1024, Duration::from_secs(60)),
            uploads: Arc::new(Semaphore::new(1)),
            in_flight: InFlight::new(),
            orphan_grace: Duration::from_secs(86400),
            gc: None,
        })
    }

    pub(crate) fn open_db() -> rusqlite::Connection {
        let conn = db::open(":memory:", true).unwrap();
        db::migrate(&conn).unwrap();
        conn
    }
}
