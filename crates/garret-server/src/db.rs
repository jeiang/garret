//! SQLite access. The Pusher owns all writes.

use anyhow::{Context, Result};
use garret_common::{PUSH_GRACE, PUSH_GRACE_HOURS, admin::Pin};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, TransactionBehavior, named_params, params,
};

/// One cached store path: the unit of content in the cache, keyed by its
/// store path hash. A row implies its blob; a blob without a row is an orphan
/// the sweep removes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Object {
    /// 32-char nix-base32 store path hash — the object key, and the blob key
    /// via [`crate::storage::key_for`].
    pub store_path_hash: String,
    /// Full store path, e.g. `/nix/store/<hash>-<name>`.
    pub store_path: String,
    /// Basename after the hash (`hello-1.0`).
    pub name: String,
    /// Hash of the uncompressed NAR, `sha256:<nix-base32>` — client-claimed,
    /// and verified against the uploaded NAR before the row is written.
    pub nar_hash: String,
    /// Size of the uncompressed NAR in bytes.
    pub nar_size: i64,
    /// Hash of the stored zstd blob. Only objects stored by older Pushers
    /// have one: nix checks NarHash after decompressing, so it adds nothing.
    /// Stored as an empty string when absent.
    pub file_hash: Option<String>,
    /// Size of the stored zstd blob in bytes; what quota accounting counts.
    pub file_size: i64,
    /// Deriving `.drv` store path, when the client reported one.
    pub deriver: Option<String>,
    /// Content-address string for CA paths; input-addressed paths have none.
    pub ca: Option<String>,
    /// Reference basenames (`<hash>-<name>`), as narinfo prints them.
    pub references: Vec<String>,
    /// Ed25519 signatures (`<key-name>:<base64>`), computed on write.
    pub sigs: Vec<String>,
    /// OIDC subject that pushed this object, kept for audit.
    pub pushed_by: Option<String>,
}

/// Runs `f` with `conn` locked on the blocking pool, not an async worker:
/// SQLite can wait seconds on another writer's lock, and that must park a
/// blocking thread. The wait for the lock is recorded under `which` as
/// [`crate::metrics::DB_LOCK_WAIT_SECONDS`] and, when `traced`, on a `db.call`
/// span entered on that thread as a child of the caller's (a loop running one
/// query per item passes `false`, or its trace drowns in them).
pub(crate) async fn run_locked<T, F>(
    conn: &std::sync::Arc<parking_lot::Mutex<Connection>>,
    which: &'static str,
    traced: bool,
    f: F,
) -> Result<T>
where
    F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let span = traced.then(|| {
        tracing::debug_span!(
            "db.call",
            db.conn = which,
            db.lock_wait_ms = tracing::field::Empty,
        )
    });
    let conn = conn.clone();
    tokio::task::spawn_blocking(move || {
        let _entered = span.as_ref().map(tracing::Span::enter);
        let waited = std::time::Instant::now();
        let mut conn = conn.lock();
        let waited = waited.elapsed();
        metrics::histogram!(crate::metrics::DB_LOCK_WAIT_SECONDS, "conn" => which).record(waited);
        if let Some(span) = &span {
            span.record("db.lock_wait_ms", waited.as_millis() as u64);
        }
        f(&mut conn)
    })
    .await
    .with_context(|| format!("{which} database task failed"))?
}

/// Records `garret_db_query_duration_seconds{query=...}` when dropped, so
/// every return path of a statement family is timed, errors included.
struct QueryTimer {
    query: &'static str,
    started: std::time::Instant,
}

impl QueryTimer {
    fn start(query: &'static str) -> Self {
        Self {
            query,
            started: std::time::Instant::now(),
        }
    }
}

impl Drop for QueryTimer {
    fn drop(&mut self) {
        metrics::histogram!("garret_db_query_duration_seconds", "query" => self.query)
            .record(self.started.elapsed());
    }
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS objects (
  store_path_hash   TEXT PRIMARY KEY,
  store_path        TEXT NOT NULL,
  name              TEXT NOT NULL,
  nar_hash          TEXT NOT NULL,
  nar_size          INTEGER NOT NULL,
  file_hash         TEXT NOT NULL,
  file_size         INTEGER NOT NULL,
  deriver           TEXT,
  ca                TEXT,
  sigs              TEXT NOT NULL,
  pushed_by         TEXT,
  created_at        INTEGER NOT NULL,
  last_accessed_at  INTEGER NOT NULL,
  pushed_at         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS objects_last_accessed ON objects(last_accessed_at);
DROP INDEX IF EXISTS objects_name;
DROP INDEX IF EXISTS objects_created;

CREATE TABLE IF NOT EXISTS object_refs (
  referrer  TEXT NOT NULL REFERENCES objects ON DELETE CASCADE,
  reference TEXT NOT NULL,          -- basename; may not be in the cache
  reference_hash TEXT GENERATED ALWAYS AS (substr(reference, 1, 32)) VIRTUAL,
  PRIMARY KEY (referrer, reference)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS object_refs_reference ON object_refs(reference_hash);

CREATE TABLE IF NOT EXISTS pins (
  name             TEXT PRIMARY KEY,
  store_path_hash  TEXT NOT NULL REFERENCES objects ON DELETE CASCADE,
  expires_at       INTEGER,          -- NULL = permanent
  created_at       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS pins_hash ON pins(store_path_hash);

CREATE TABLE IF NOT EXISTS stats (
  id           INTEGER PRIMARY KEY CHECK (id = 1),
  total_bytes  INTEGER NOT NULL
);
INSERT OR IGNORE INTO stats (id, total_bytes) VALUES (1, 0);
"#;

/// Opens the database with WAL and the pragmas both services rely on.
///
/// `create` belongs to the Pusher alone — it owns the schema. The Puller opens
/// read-write (it does debounced last-accessed bumps) but must never
/// conjure a database: an empty one at a typo'd path would serve silent 404s.
pub fn open(path: &str, create: bool) -> Result<Connection> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let conn = Connection::open_with_flags(path, flags)
        .with_context(|| format!("opening database {path}"))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // SQLite's auto-checkpoint (every 1000 pages, on commit) keeps the WAL
    // short, but never shrinks the file: without a limit, one large
    // transaction would leave the WAL at its size until the next restart.
    conn.pragma_update(None, "journal_size_limit", 64 * 1024 * 1024)?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "busy_timeout", 5000)?;
    conn.pragma_update(None, "mmap_size", 512 * 1024 * 1024)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    persist_wal(&conn)?;
    Ok(conn)
}

/// Keeps `-wal` and `-shm` on disk when the last connection closes. The Puller
/// runs as its own user and cannot create files in the database directory,
/// so it can open the database only while they exist, and a
/// Pusher exiting with an error after opening would otherwise delete them on
/// its way out and take the Puller down with it.
fn persist_wal(conn: &Connection) -> Result<()> {
    let mut on: std::ffi::c_int = 1;
    // SAFETY: `conn` holds an open handle for the whole call, the schema name
    // is NUL-terminated, and PERSIST_WAL only reads the int behind the pointer,
    // during the call.
    let rc = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_PERSIST_WAL,
            (&raw mut on).cast(),
        )
    };
    // An in-memory database has no file to keep.
    anyhow::ensure!(
        matches!(
            rc,
            rusqlite::ffi::SQLITE_OK | rusqlite::ffi::SQLITE_NOTFOUND
        ),
        "enabling persistent WAL: sqlite error {rc}"
    );
    Ok(())
}

/// How stale `pushed_at` must be before Negotiation rewrites it: a closure
/// pushed from several CI jobs in one run costs one write per path, not one
/// per job.
const PUSHED_AT_DEBOUNCE: i64 = 3600;

/// Applies the schema (idempotent `IF NOT EXISTS`). Pusher-only, like every
/// other write.
pub fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA).context("applying schema")?;
    // Databases created before `pushed_at` existed: the best record of when
    // those objects were last pushed is when they were first stored.
    let has_pushed_at: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('objects') WHERE name = 'pushed_at')",
            [],
            |row| row.get(0),
        )
        .context("checking for objects.pushed_at")?;
    if !has_pushed_at {
        conn.execute_batch(
            "BEGIN;
             ALTER TABLE objects ADD COLUMN pushed_at INTEGER NOT NULL DEFAULT 0;
             UPDATE objects SET pushed_at = created_at;
             COMMIT;",
        )
        .context("adding objects.pushed_at")?;
    }
    Ok(())
}

/// The Pusher creates the database, so a Puller started first would otherwise
/// die on a missing file. Wait instead — for the file, and for the schema,
/// since the file appears (empty, then unmigrated) before the Pusher has
/// finished migrating. Any other failure (permissions, corruption) is
/// returned at once. Gives up after `timeout` so a typo'd `db_path` still
/// fails loudly.
pub async fn open_when_ready(path: &str, timeout: std::time::Duration) -> Result<Connection> {
    use std::time::Duration;
    use tokio::time::Instant;

    let deadline = Instant::now() + timeout;
    let mut delay = Duration::from_millis(250);
    loop {
        match std::fs::metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!("waiting for {path}: pusher has not created it yet");
            }
            Err(e) => return Err(e).with_context(|| format!("checking database {path}")),
            Ok(meta) if meta.len() == 0 => {
                tracing::info!("waiting for {path}: pusher has not initialized it yet");
            }
            Ok(_) => {
                let conn = open(path, false)?;
                let migrated = conn
                    .query_row(
                        "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'objects'",
                        [],
                        |_| Ok(()),
                    )
                    .optional()
                    .context("checking for schema")?
                    .is_some();
                if migrated {
                    return Ok(conn);
                }
                tracing::info!("waiting for {path}: pusher has not migrated it yet");
            }
        }
        let now = Instant::now();
        anyhow::ensure!(
            now < deadline,
            "database {path} was not created within {timeout:?} — is the pusher running?"
        );
        tokio::time::sleep(delay.min(deadline - now)).await;
        delay = (delay * 2).min(Duration::from_secs(15));
    }
}

/// Inserts the object, its refs and the usage counter in one transaction —
/// only ever called after the blob is durable (row exists ⇒ blob exists).
///
/// IMMEDIATE, because it reads before it writes: a deferred transaction
/// would take a read lock first, and SQLite fails the later upgrade to a
/// write lock with SQLITE_BUSY at once, without waiting out `busy_timeout`,
/// whenever another connection (the Puller's bumps) holds the write lock.
#[tracing::instrument(name = "db.insert_object", level = "debug", skip_all, fields(object.hash = obj.store_path_hash.as_str()))]
pub fn insert_object(conn: &mut Connection, obj: &Object, now: i64) -> Result<()> {
    let _timer = QueryTimer::start("insert_object");
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // A re-push of an object we already hold must not count its bytes twice.
    let previous: i64 = tx
        .prepare_cached("SELECT file_size FROM objects WHERE store_path_hash = ?1")?
        .query_row(params![obj.store_path_hash], |row| row.get(0))
        .optional()?
        .unwrap_or(0);
    // An upsert, not INSERT OR REPLACE: REPLACE deletes the old row first,
    // and that delete cascades to the object's pins, so a re-push would
    // silently unpin it.
    tx.execute(
        "INSERT INTO objects (store_path_hash, store_path, name, nar_hash, nar_size,
             file_hash, file_size, deriver, ca, sigs, pushed_by, created_at, last_accessed_at,
             pushed_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?12,?12)
         ON CONFLICT (store_path_hash) DO UPDATE SET
             store_path = excluded.store_path, name = excluded.name,
             nar_hash = excluded.nar_hash, nar_size = excluded.nar_size,
             file_hash = excluded.file_hash, file_size = excluded.file_size,
             deriver = excluded.deriver, ca = excluded.ca, sigs = excluded.sigs,
             pushed_by = excluded.pushed_by, created_at = excluded.created_at,
             last_accessed_at = excluded.last_accessed_at, pushed_at = excluded.pushed_at",
        params![
            obj.store_path_hash,
            obj.store_path,
            obj.name,
            obj.nar_hash,
            obj.nar_size,
            obj.file_hash.as_deref().unwrap_or_default(),
            obj.file_size,
            obj.deriver,
            obj.ca,
            serde_json::to_string(&obj.sigs)?,
            obj.pushed_by,
            now,
        ],
    )?;
    tx.execute(
        "DELETE FROM object_refs WHERE referrer = ?1",
        params![obj.store_path_hash],
    )?;
    {
        let mut stmt =
            tx.prepare_cached("INSERT INTO object_refs (referrer, reference) VALUES (?1, ?2)")?;
        for r in &obj.references {
            // Self-references are stored: the signature covers the full
            // reference list, so a narinfo rendered without them produces a
            // fingerprint nix cannot match ("lacks a signature by a trusted
            // key"). `evictable` ignores self-edges for reachability instead.
            stmt.execute(params![obj.store_path_hash, r])?;
        }
    }
    tx.execute(
        "UPDATE stats SET total_bytes = total_bytes + ?1 WHERE id = 1",
        params![obj.file_size - previous],
    )?;
    tx.commit()?;
    Ok(())
}

/// Fetches an object with its references sorted, ready for narinfo rendering.
pub fn get_object(conn: &Connection, hash: &str) -> Result<Option<Object>> {
    Ok(get_object_and_last_accessed(conn, hash)?.map(|(obj, _)| obj))
}

/// [`get_object`] plus the row's `last_accessed_at`, read by the same query,
/// so the Puller decides whether a hit needs a bump without a second lookup
/// and without a write.
#[tracing::instrument(name = "db.get_object", level = "debug", skip_all, fields(object.hash = hash))]
pub fn get_object_and_last_accessed(
    conn: &Connection,
    hash: &str,
) -> Result<Option<(Object, i64)>> {
    let _timer = QueryTimer::start("get_object");
    let mut obj = conn
        .prepare_cached(
            "SELECT store_path, name, nar_hash, nar_size, file_hash, file_size, deriver, ca,
                    sigs, pushed_by, last_accessed_at
             FROM objects WHERE store_path_hash = ?1",
        )?
        .query_row(params![hash], |row| {
            let obj = Object {
                store_path_hash: hash.to_owned(),
                store_path: row.get(0)?,
                name: row.get(1)?,
                nar_hash: row.get(2)?,
                nar_size: row.get(3)?,
                file_hash: Some(row.get::<_, String>(4)?).filter(|hash| !hash.is_empty()),
                file_size: row.get(5)?,
                deriver: row.get(6)?,
                ca: row.get(7)?,
                references: Vec::new(),
                sigs: serde_json::from_str::<Vec<String>>(&row.get::<_, String>(8)?).map_err(
                    |e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            8,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    },
                )?,
                pushed_by: row.get(9)?,
            };
            Ok((obj, row.get(10)?))
        })
        .optional()?;

    if let Some((obj, _)) = obj.as_mut() {
        let mut stmt = conn.prepare_cached(
            "SELECT reference FROM object_refs WHERE referrer = ?1 ORDER BY reference",
        )?;
        obj.references = stmt
            .query_map(params![hash], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
    }
    Ok(obj)
}

/// Whether the cache holds this store path hash — and, by the row ⇒ blob
/// invariant, its blob.
#[tracing::instrument(name = "db.exists", level = "debug", skip_all, fields(object.hash = hash))]
pub fn exists(conn: &Connection, hash: &str) -> Result<bool> {
    let _timer = QueryTimer::start("exists");
    Ok(conn
        .prepare_cached("SELECT 1 FROM objects WHERE store_path_hash = ?1")?
        .query_row(params![hash], |_| Ok(()))
        .optional()?
        .is_some())
}

/// When the object's current row was written (`created_at`), if it has one.
pub fn created_at(conn: &Connection, hash: &str) -> Result<Option<i64>> {
    Ok(conn
        .prepare_cached("SELECT created_at FROM objects WHERE store_path_hash = ?1")?
        .query_row(params![hash], |r| r.get(0))
        .optional()?)
}

/// The object's blob size (`file_size`), if it has a row.
pub fn file_size(conn: &Connection, hash: &str) -> Result<Option<i64>> {
    Ok(conn
        .prepare_cached("SELECT file_size FROM objects WHERE store_path_hash = ?1")?
        .query_row(params![hash], |r| r.get(0))
        .optional()?)
}

/// Current cache usage from the maintained `stats` counter — a cheap read,
/// which is what lets every GC tick check quota without summing rows.
pub fn total_bytes(conn: &Connection) -> Result<i64> {
    Ok(conn
        .prepare_cached("SELECT total_bytes FROM stats WHERE id = 1")?
        .query_row([], |r| r.get(0))?)
}

/// Re-derives the maintained counter from the rows themselves (done once per
/// GC pass, so drift from any bug is corrected rather than compounded).
pub fn reconcile_total_bytes(conn: &Connection) -> Result<i64> {
    let actual: i64 =
        conn.query_row("SELECT COALESCE(SUM(file_size), 0) FROM objects", [], |r| {
            r.get(0)
        })?;
    conn.execute(
        "UPDATE stats SET total_bytes = ?1 WHERE id = 1",
        params![actual],
    )?;
    Ok(actual)
}

/// Whether object `o` may be evicted at `:now`: nothing else in the
/// cache refers to it, no live pin holds it, and it was not pushed or
/// negotiated within `:grace`. Shared by [`evictable`] and [`evict_object`],
/// so a candidate the delete refuses is one the next query no longer returns.
///
/// `r.referrer != o.store_path_hash` skips self-edges: an object referring to
/// itself must not count as a referrer keeping itself alive, or nothing would
/// ever be evictable.
macro_rules! evictable_where {
    () => {
        "NOT EXISTS (
             SELECT 1 FROM object_refs r
             WHERE r.reference_hash = o.store_path_hash
               AND r.referrer != o.store_path_hash
         )
         AND NOT EXISTS (
             SELECT 1 FROM pins p
             WHERE p.store_path_hash = o.store_path_hash
               AND (p.expires_at IS NULL OR p.expires_at > :now)
         )
         AND o.pushed_at < :now - :grace"
    };
}

/// Objects no surviving object in the cache references, least-recently-accessed
/// first. Everything returned is evictable *together*: removing one unreferenced
/// object cannot make another referenced.
///
/// Live pins are excluded. Only the pinned root needs excluding: eviction is
/// root-first, so while the pinned row survives, its `object_refs` keep every
/// closure member referenced and therefore out of this query — the whole
/// closure is protected without any walk. An expired pin simply stops
/// matching; no sweep runs.
///
/// So is anything pushed within [`PUSH_GRACE`]: a Negotiation that reported
/// it present refreshed its `pushed_at`, and that push may not have uploaded
/// the referrers that will keep it yet. To the reference check it looks like
/// an unreferenced root.
pub fn evictable(conn: &Connection, limit: usize, now: i64) -> Result<Vec<(String, i64)>> {
    let _timer = QueryTimer::start("evictable");
    let mut stmt = conn.prepare_cached(concat!(
        "SELECT o.store_path_hash, o.file_size FROM objects o WHERE ",
        evictable_where!(),
        " ORDER BY o.last_accessed_at ASC, o.store_path_hash ASC LIMIT :limit"
    ))?;
    Ok(stmt
        .query_map(
            named_params! {":limit": limit, ":now": now, ":grace": PUSH_GRACE},
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?)
}

/// GC's delete: [`delete_object`], but only if the object is still evictable
/// at `now`, re-checked inside the write transaction. The candidate list is a
/// snapshot; since it was taken a Negotiation may have reported the object
/// present, or an upload may have added a referrer. `None` means it stays.
pub fn evict_object(conn: &mut Connection, hash: &str, now: i64) -> Result<Option<i64>> {
    let _timer = QueryTimer::start("evict_object");
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let size: Option<i64> = tx
        .prepare_cached(concat!(
            "SELECT o.file_size FROM objects o WHERE o.store_path_hash = :hash AND ",
            evictable_where!()
        ))?
        .query_row(
            named_params! {":hash": hash, ":now": now, ":grace": PUSH_GRACE},
            |r| r.get(0),
        )
        .optional()?;
    if let Some(size) = size {
        remove_row(&tx, hash, size)?;
        tx.commit()?;
    }
    Ok(size)
}

/// Creates or replaces a pin (idempotent, ncps semantics). Pinning a hash not
/// in the cache is a hard error, not a no-op.
pub fn pin(
    conn: &Connection,
    name: &str,
    hash: &str,
    expires_at: Option<i64>,
    now: i64,
) -> Result<()> {
    anyhow::ensure!(
        exists(conn, hash)?,
        "{hash} is not in the cache — nothing to pin"
    );
    conn.execute(
        "INSERT OR REPLACE INTO pins (name, store_path_hash, expires_at, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![name, hash, expires_at, now],
    )?;
    Ok(())
}

/// Removes a pin; `false` means no pin had that name (reported, not swallowed,
/// so a typo does not look like a successful unpin).
pub fn unpin(conn: &Connection, name: &str) -> Result<bool> {
    Ok(conn.execute("DELETE FROM pins WHERE name = ?1", params![name])? > 0)
}

/// Every pin, by name.
pub fn pins(conn: &Connection) -> Result<Vec<Pin>> {
    Ok(conn
        .prepare(
            "SELECT p.name, o.store_path, p.expires_at
             FROM pins p JOIN objects o USING (store_path_hash)
             ORDER BY p.name",
        )?
        .query_map([], |row| {
            Ok(Pin {
                name: row.get(0)?,
                store_path: row.get(1)?,
                expires_at: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// Removes the row and its refs, and debits the usage counter, in one
/// transaction; `None` means there was no row. The blob is deleted after
/// this returns — row-then-blob, so a failure leaves an orphan for the sweep
/// rather than a row with no blob. IMMEDIATE for the same reason as
/// [`insert_object`].
pub fn delete_object(conn: &mut Connection, hash: &str) -> Result<Option<i64>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let size = file_size(&tx, hash)?;
    if let Some(size) = size {
        remove_row(&tx, hash, size)?;
        tx.commit()?;
    }
    Ok(size)
}

/// Deletes one row (refs and pins cascade) and debits its `size`, inside
/// the caller's write transaction.
fn remove_row(tx: &rusqlite::Transaction<'_>, hash: &str, size: i64) -> Result<()> {
    tx.execute(
        "DELETE FROM objects WHERE store_path_hash = ?1",
        params![hash],
    )?;
    debit(tx, size)
}

/// Takes `bytes` of deleted rows off the usage counter, never below zero.
fn debit(tx: &rusqlite::Transaction<'_>, bytes: i64) -> Result<()> {
    tx.execute(
        "UPDATE stats SET total_bytes = MAX(0, total_bytes - ?1) WHERE id = 1",
        params![bytes],
    )?;
    Ok(())
}

/// Replaces an object's stored signatures (`garret-admin resign`).
pub fn update_sigs(conn: &Connection, hash: &str, sigs: &[String]) -> Result<()> {
    conn.execute(
        "UPDATE objects SET sigs = ?2 WHERE store_path_hash = ?1",
        params![hash, serde_json::to_string(sigs)?],
    )?;
    Ok(())
}

/// The columns of one object row that listings act on, without the narinfo
/// fields a full [`get_object`] reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectBrief {
    /// The store path's hash part, the row's key.
    pub store_path_hash: String,
    /// The store path's name part.
    pub name: String,
    /// When the row was inserted; a re-push rewrites it, so fsck repair uses
    /// it to tell the listed row from a newer one.
    pub created_at: i64,
    /// The blob's size in bytes, as debited from the total on delete.
    pub file_size: i64,
}

/// The columns [`ObjectBrief::from_row`] reads, from `objects`.
const OBJECT_BRIEF_COLUMNS: &str = "store_path_hash, name, created_at, file_size";

impl ObjectBrief {
    /// Reads a row selecting [`OBJECT_BRIEF_COLUMNS`], by name.
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            store_path_hash: row.get("store_path_hash")?,
            name: row.get("name")?,
            created_at: row.get("created_at")?,
            file_size: row.get("file_size")?,
        })
    }
}

/// Rows per page for the sorted merge against the bucket listing: one page is
/// held in memory at a time, and the connection is released between pages.
pub const ROW_PAGE: usize = 1000;

/// One page of object rows in `store_path_hash` order, after `after` (from
/// the start when `None`) — exactly what `garret-admin fsck` needs to
/// classify rows, without an N+1 fetch through [`get_object`] per hash.
/// Keyset pagination, not `OFFSET`: the sweep walks the table once, and a row
/// deleted mid-walk must not shift the next page.
///
/// `store_path_hash` is the primary key with the default BINARY collation, so
/// this order is byte order — the same order `ListObjectsV2` returns the
/// `nar/<hash>.nar.zst` keys in.
pub fn objects_after(conn: &Connection, after: Option<&str>) -> Result<Vec<ObjectBrief>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {OBJECT_BRIEF_COLUMNS} FROM objects
         WHERE store_path_hash > ?1
         ORDER BY store_path_hash
         LIMIT ?2"
    ))?;
    Ok(stmt
        .query_map(
            params![after.unwrap_or(""), ROW_PAGE as i64],
            ObjectBrief::from_row,
        )?
        .collect::<rusqlite::Result<_>>()?)
}

/// Every object first pushed by `subject`, at or after `since` when given,
/// oldest first. Exact match: a subject is `<issuer>#<sub>`, and a prefix of
/// one GitHub ref's subject can be another's.
pub fn pushed_by(conn: &Connection, subject: &str, since: Option<i64>) -> Result<Vec<ObjectBrief>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {OBJECT_BRIEF_COLUMNS} FROM objects
         WHERE pushed_by = ?1 AND created_at >= ?2
         ORDER BY created_at, store_path_hash"
    ))?;
    Ok(stmt
        .query_map(
            params![subject, since.unwrap_or(i64::MIN)],
            ObjectBrief::from_row,
        )?
        .collect::<rusqlite::Result<_>>()?)
}

/// How many objects the cache holds (`garret-admin status`).
pub fn object_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM objects", [], |r| r.get(0))?)
}

/// Debounced last-accessed bumps, one IMMEDIATE transaction per
/// batch: the write lock is taken up front, so a busy database fails within
/// the connection's busy timeout instead of partway through. Day granularity
/// is enough for LRU, so a row touched in the last `stale_after` seconds is
/// left alone.
#[tracing::instrument(name = "db.bump_last_accessed", level = "debug", skip_all)]
pub fn bump_last_accessed<S: AsRef<str>>(
    conn: &mut Connection,
    hashes: impl IntoIterator<Item = S>,
    now: i64,
    stale_after: i64,
) -> Result<()> {
    let _timer = QueryTimer::start("bump_flush");
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    {
        let mut stmt = tx.prepare_cached(
            "UPDATE objects SET last_accessed_at = ?2
             WHERE store_path_hash = ?1 AND last_accessed_at < ?2 - ?3",
        )?;
        for hash in hashes {
            stmt.execute(params![hash.as_ref(), now, stale_after])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// The object read most recently: the blob least likely to be evicted from
/// under the Puller's deep-readiness probe. `None` on an empty cache.
pub fn most_recently_accessed(conn: &Connection) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached(
            "SELECT store_path_hash FROM objects ORDER BY last_accessed_at DESC LIMIT 1",
        )?
        .query_row([], |row| row.get(0))
        .optional()?)
}

/// Negotiation: the subset of `hashes` the cache does not hold. With
/// `refresh_at`, every hash it does hold has its `pushed_at` refreshed to it
/// (debounced): the client will now rely on that path instead of uploading
/// it, so to [`prunable`] and eviction it counts as pushed then. Without, the
/// answer is a plain read, for callers that only ask (a dry run, `doctor`).
///
/// Reads first and takes the write lock only when a bump is due, so the
/// usual, debounced Negotiation stays read-only; the IMMEDIATE transaction
/// makes `busy_timeout` apply, where a deferred read-to-write upgrade would
/// fail at once under contention. Prune cannot interleave: both run on
/// the Pusher's one writer connection, behind its mutex.
#[tracing::instrument(name = "db.negotiate", level = "debug", skip_all, fields(batch = hashes.len()))]
pub fn missing(
    conn: &mut Connection,
    hashes: &[String],
    refresh_at: Option<i64>,
) -> Result<Vec<String>> {
    let _timer = QueryTimer::start("missing");
    let mut missing = Vec::new();
    let mut stale = Vec::new();
    {
        let mut pushed_at =
            conn.prepare_cached("SELECT pushed_at FROM objects WHERE store_path_hash = ?1")?;
        for hash in hashes {
            match pushed_at
                .query_row(params![hash], |r| r.get::<_, i64>(0))
                .optional()?
            {
                None => missing.push(hash.clone()),
                Some(at) if refresh_at.is_some_and(|now| at < now - PUSHED_AT_DEBOUNCE) => {
                    stale.push(hash)
                }
                Some(_) => {}
            }
        }
    }
    if let (Some(now), false) = (refresh_at, stale.is_empty()) {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut touch =
                tx.prepare("UPDATE objects SET pushed_at = ?2 WHERE store_path_hash = ?1")?;
            for hash in stale {
                touch.execute(params![hash, now])?;
            }
        }
        tx.commit()?;
    }
    Ok(missing)
}

/// Rows [`delete_pruned`] deletes per write transaction, like GC's batches:
/// the Puller's last-accessed writes interleave between them instead of
/// waiting out one long transaction.
const PRUNE_BATCH: usize = 500;

/// Prune's mark: every object last pushed before `before` that no surviving
/// closure needs. It marks from the roots that stay — objects pushed at or
/// after the cutoff and live pins — through their references; what the mark
/// does not reach is returned. Store paths form a DAG (self-edges aside), so
/// this is exactly the set that repeated root-first deletion of old objects
/// would reach. Anything unmarked is older than the cutoff by construction.
///
/// A plain read, so a dry run takes no write lock. Everything it reads is
/// written only by the Pusher; the caller holds the Pusher's connection from
/// here through [`delete_pruned`], so no Negotiation can refresh a doomed
/// path in between.
pub fn prunable(conn: &Connection, before: i64, now: i64) -> Result<Vec<ObjectBrief>> {
    anyhow::ensure!(
        before <= now - PUSH_GRACE,
        "the cutoff must be at least {} hours ago, so a push in progress keeps its closure",
        PUSH_GRACE_HOURS
    );
    Ok(conn
        .prepare(&format!(
            "WITH RECURSIVE keep(hash) AS (
                 SELECT store_path_hash FROM objects WHERE pushed_at >= ?1
                 UNION
                 SELECT store_path_hash FROM pins WHERE expires_at IS NULL OR expires_at > ?2
                 UNION
                 SELECT r.reference_hash FROM object_refs r JOIN keep ON r.referrer = keep.hash
             )
             SELECT {OBJECT_BRIEF_COLUMNS} FROM objects
             WHERE store_path_hash NOT IN (SELECT hash FROM keep)
             ORDER BY name, store_path_hash"
        ))?
        .query_map(params![before, now], ObjectBrief::from_row)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Prune's delete: the rows [`prunable`] marked, in short batches, referrers
/// before their references, so the cache is closed after every commit. The
/// caller deletes the blobs afterwards: row first, blob second.
pub fn delete_pruned(conn: &mut Connection, doomed: &[ObjectBrief]) -> Result<()> {
    for batch in referrers_first(conn, doomed)?.chunks(PRUNE_BATCH) {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut delete = tx.prepare("DELETE FROM objects WHERE store_path_hash = ?1")?;
            for &i in batch {
                delete.execute(params![doomed[i].store_path_hash])?;
            }
        }
        debit(&tx, batch.iter().map(|&i| doomed[i].file_size).sum())?;
        tx.commit()?;
    }
    Ok(())
}

/// Indexes into `doomed`, every referrer before the objects it references
/// (Kahn's algorithm over the edges inside the set; self-edges ignored).
fn referrers_first(conn: &Connection, doomed: &[ObjectBrief]) -> Result<Vec<usize>> {
    let index: std::collections::HashMap<&str, usize> = doomed
        .iter()
        .enumerate()
        .map(|(i, row)| (row.store_path_hash.as_str(), i))
        .collect();
    let mut references = vec![Vec::new(); doomed.len()];
    let mut referrers = vec![0usize; doomed.len()];
    let mut stmt = conn.prepare("SELECT reference_hash FROM object_refs WHERE referrer = ?1")?;
    for (i, object) in doomed.iter().enumerate() {
        for reference in stmt.query_map(params![object.store_path_hash], |row| {
            row.get::<_, String>(0)
        })? {
            if let Some(&j) = index.get(reference?.as_str())
                && j != i
            {
                references[i].push(j);
                referrers[j] += 1;
            }
        }
    }
    let mut ready: Vec<usize> = (0..doomed.len()).filter(|&i| referrers[i] == 0).collect();
    let mut order = Vec::with_capacity(doomed.len());
    while let Some(i) = ready.pop() {
        order.push(i);
        for &j in &references[i] {
            referrers[j] -= 1;
            if referrers[j] == 0 {
                ready.push(j);
            }
        }
    }
    anyhow::ensure!(
        order.len() == doomed.len(),
        "reference cycle among objects to prune; nothing deleted"
    );
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{object, scratch_dir};

    fn db() -> Connection {
        let conn = open(":memory:", true).unwrap();
        migrate(&conn).unwrap();
        conn
    }

    /// A time past the push grace of every object these tests insert (at
    /// times up to 1000), so only references and pins decide evictability.
    const LATER: i64 = PUSH_GRACE + 1000;

    /// Matches only the exact subject -- never one it is a prefix of -- and
    /// `since` is inclusive, so the first push after a leak is not missed.
    #[test]
    fn pushed_by_matches_the_exact_subject_since_the_cutoff() {
        let mut conn = db();
        let leaked = "https://issuer#repo:o/r:ref:refs/heads/main";
        let [a, b, c, d] = ["a", "b", "c", "d"].map(|h| h.repeat(32));
        for (hash, subject, at) in [
            (&a, leaked.to_owned(), 100),
            (&b, leaked.to_owned(), 200),
            (&c, format!("{leaked}-other"), 200),
            (&d, "https://issuer#someone-else".to_owned(), 300),
        ] {
            let object = Object {
                pushed_by: Some(subject),
                ..object(hash)
            };
            insert_object(&mut conn, &object, at).unwrap();
        }
        // Negotiation refreshes pushed_at, never who pushed first or when.
        conn.execute("UPDATE objects SET pushed_at = 500", [])
            .unwrap();

        let hashes = |since| -> Vec<String> {
            pushed_by(&conn, leaked, since)
                .unwrap()
                .into_iter()
                .map(|row| {
                    assert_eq!((row.name.as_str(), row.file_size), ("thing", 5));
                    row.store_path_hash
                })
                .collect()
        };
        assert_eq!(hashes(None), [a, b.clone()]);
        assert_eq!(hashes(Some(200)), [b]);
        assert!(hashes(Some(201)).is_empty());
    }

    #[test]
    fn round_trips_an_object_with_sorted_references() {
        let mut conn = db();
        let a = "a".repeat(32);
        let obj = Object {
            sigs: vec!["k:sig".into()],
            ..object(&a).referencing(&[
                &format!("{}-zed", "c".repeat(32)),
                &format!("{}-abe", "b".repeat(32)),
            ])
        };
        insert_object(&mut conn, &obj, 100).unwrap();

        let got = get_object(&conn, &a).unwrap().unwrap();
        assert_eq!(
            got.references,
            vec![
                format!("{}-abe", "b".repeat(32)),
                format!("{}-zed", "c".repeat(32)),
            ]
        );
        assert_eq!(got.sigs, vec!["k:sig".to_string()]);
        assert!(exists(&conn, &a).unwrap());
        assert_eq!(
            missing(&mut conn, &[a.clone(), "nope".into()], Some(100)).unwrap(),
            vec!["nope"]
        );
    }

    #[test]
    fn self_references_survive_the_round_trip_and_stay_evictable() {
        let mut conn = db();
        let a = "a".repeat(32);
        let own = format!("{a}-thing");
        insert_object(&mut conn, &object(&a).referencing(&[&own]), 100).unwrap();

        assert_eq!(
            get_object(&conn, &a).unwrap().unwrap().references,
            vec![own],
            "self-reference must round-trip: it is covered by the signature"
        );

        // ...but a self-edge must not count as a referrer keeping the object
        // alive, or nothing would ever be evictable.
        assert!(
            evictable(&conn, 10, LATER)
                .unwrap()
                .iter()
                .any(|(h, _)| h == &a),
            "self-reference made the object unevictable"
        );
    }

    #[test]
    fn reinserting_does_not_double_count_usage() {
        let mut conn = db();
        let a = "a".repeat(32);
        insert_object(&mut conn, &object(&a), 100).unwrap();
        insert_object(&mut conn, &object(&a), 200).unwrap();
        assert_eq!(total_bytes(&conn).unwrap(), 5);
    }

    #[test]
    fn only_unreferenced_objects_are_evictable_and_lru_first() {
        let mut conn = db();
        let (a, b, c) = ("a".repeat(32), "b".repeat(32), "c".repeat(32));
        // a → b, so b is pinned by a. c is loose.
        insert_object(
            &mut conn,
            &object(&a).referencing(&[&format!("{b}-dep")]),
            300,
        )
        .unwrap();
        insert_object(&mut conn, &object(&b), 100).unwrap();
        insert_object(&mut conn, &object(&c), 200).unwrap();

        let candidates = evictable(&conn, 10, LATER).unwrap();
        let hashes: Vec<&str> = candidates.iter().map(|(h, _)| h.as_str()).collect();
        // b is referenced, so it must not appear at any price.
        assert!(
            !hashes.contains(&b.as_str()),
            "referenced object is evictable"
        );
        // c (200) is older than a (300), so it goes first.
        assert_eq!(hashes, vec![c.as_str(), a.as_str()]);

        // Evicting the root frees its dependency for the next pass — this is
        // what makes root-first eviction reclaim whole closures.
        delete_object(&mut conn, &a).unwrap();
        let after: Vec<String> = evictable(&conn, 10, LATER)
            .unwrap()
            .into_iter()
            .map(|(h, _)| h)
            .collect();
        assert!(after.contains(&b));
    }

    #[test]
    fn a_live_pin_protects_its_whole_closure_and_an_expired_one_does_not() {
        let mut conn = db();
        let (a, b) = ("a".repeat(32), "b".repeat(32));
        // a → b: pinning a must keep b too, via root-first eviction.
        insert_object(
            &mut conn,
            &object(&a).referencing(&[&format!("{b}-dep")]),
            100,
        )
        .unwrap();
        insert_object(&mut conn, &object(&b), 100).unwrap();

        pin(&conn, "release", &a, None, 500).unwrap();
        assert!(
            evictable(&conn, 10, LATER).unwrap().is_empty(),
            "pinned closure appeared as an eviction candidate"
        );

        // Idempotent re-pin with an expiry; once past it, protection lapses
        // with no sweep — the pin simply stops matching.
        pin(&conn, "release", &a, Some(LATER - 100), 500).unwrap();
        assert!(evictable(&conn, 10, LATER - 200).unwrap().is_empty());
        let after: Vec<String> = evictable(&conn, 10, LATER)
            .unwrap()
            .into_iter()
            .map(|(h, _)| h)
            .collect();
        assert_eq!(after, vec![a.clone()], "expired pin still protecting");

        assert!(unpin(&conn, "release").unwrap());
        assert!(
            !unpin(&conn, "release").unwrap(),
            "double unpin reported ok"
        );
    }

    #[test]
    fn a_path_negotiated_after_the_candidate_snapshot_is_not_evicted() {
        // GC deletes from a snapshot of candidates. A Negotiation that reports
        // one present in between tells its client not to upload it, and the
        // client's referrers are not in the cache yet to protect it.
        let mut conn = db();
        let d = "d".repeat(32);
        insert_object(&mut conn, &object(&d), 100).unwrap();
        assert_eq!(evictable(&conn, 10, LATER).unwrap(), vec![(d.clone(), 5)]);

        assert!(
            missing(&mut conn, std::slice::from_ref(&d), Some(LATER))
                .unwrap()
                .is_empty()
        );
        assert_eq!(evict_object(&mut conn, &d, LATER).unwrap(), None);
        assert!(exists(&conn, &d).unwrap(), "evicted a path just negotiated");

        // Protected for the push grace, then an ordinary candidate again.
        let after = LATER + PUSH_GRACE;
        assert!(evictable(&conn, 10, after - 1).unwrap().is_empty());
        assert_eq!(evict_object(&mut conn, &d, after + 1).unwrap(), Some(5));
        assert!(!exists(&conn, &d).unwrap());
        assert_eq!(total_bytes(&conn).unwrap(), 0);
    }

    #[test]
    fn a_referrer_uploaded_after_the_candidate_snapshot_keeps_its_dependency() {
        let mut conn = db();
        let (d, x) = ("d".repeat(32), "x".repeat(32));
        insert_object(&mut conn, &object(&d), 100).unwrap();
        assert_eq!(evictable(&conn, 10, LATER).unwrap(), vec![(d.clone(), 5)]);

        insert_object(
            &mut conn,
            &object(&x).referencing(&[&format!("{d}-dep")]),
            LATER,
        )
        .unwrap();
        assert_eq!(evict_object(&mut conn, &d, LATER).unwrap(), None);
        assert!(exists(&conn, &d).unwrap(), "evicted a referenced path");
    }

    #[test]
    fn pinning_an_unknown_hash_is_a_hard_error() {
        let conn = db();
        assert!(pin(&conn, "nope", &"f".repeat(32), None, 100).is_err());
    }

    #[test]
    fn re_pushing_a_pinned_object_keeps_it_pinned() {
        let mut conn = db();
        let (a, b) = ("a".repeat(32), "b".repeat(32));
        let dep = format!("{b}-dep");
        insert_object(&mut conn, &object(&a).referencing(&[&dep]), 100).unwrap();
        insert_object(&mut conn, &object(&b), 100).unwrap();
        pin(&conn, "release", &a, None, 100).unwrap();

        insert_object(&mut conn, &object(&a).referencing(&[&dep]), 200).unwrap();
        assert!(
            evictable(&conn, 10, LATER).unwrap().is_empty(),
            "re-push dropped the pin: the pinned closure became evictable"
        );
        assert_eq!(
            get_object(&conn, &a).unwrap().unwrap().references,
            vec![dep]
        );
    }

    #[test]
    fn deleting_a_pinned_object_drops_the_pin() {
        // `garret-admin delete` is the explicit operator override; the pin
        // must not linger pointing at nothing (FK cascade).
        let mut conn = db();
        let a = "a".repeat(32);
        insert_object(&mut conn, &object(&a), 100).unwrap();
        pin(&conn, "release", &a, None, 100).unwrap();
        delete_object(&mut conn, &a).unwrap();
        let pins: i64 = conn
            .query_row("SELECT COUNT(*) FROM pins", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pins, 0);
    }

    #[test]
    fn deleting_debits_usage_and_reconciles() {
        let mut conn = db();
        let (a, b) = ("a".repeat(32), "b".repeat(32));
        insert_object(&mut conn, &object(&a), 100).unwrap();
        insert_object(&mut conn, &object(&b), 100).unwrap();
        assert_eq!(total_bytes(&conn).unwrap(), 10);

        assert_eq!(delete_object(&mut conn, &a).unwrap(), Some(5));
        assert_eq!(total_bytes(&conn).unwrap(), 5);
        // Absent is not a zero-byte delete: nothing is reported or debited.
        assert_eq!(delete_object(&mut conn, &a).unwrap(), None);
        assert_eq!(total_bytes(&conn).unwrap(), 5);

        // Drift in the counter is corrected from the rows, not compounded.
        conn.execute("UPDATE stats SET total_bytes = 9999", [])
            .unwrap();
        assert_eq!(reconcile_total_bytes(&conn).unwrap(), 5);
        assert_eq!(total_bytes(&conn).unwrap(), 5);
    }

    #[test]
    fn pusher_writes_wait_out_another_connections_write_lock() {
        // The Puller's bumps take the WAL write lock on its own connection. A
        // deferred read-then-write transaction would fail the upgrade with
        // SQLITE_BUSY at once, ignoring busy_timeout. Needs a real file: WAL
        // does not apply to `:memory:`.
        let dir = scratch_dir();
        let path = dir.join("garret.sqlite");
        let path = path.to_str().unwrap();
        let mut conn = open(path, true).unwrap();
        migrate(&conn).unwrap();
        let hold_write_lock = || {
            let other = open(path, false).unwrap();
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                other.execute_batch("COMMIT").unwrap();
            })
        };
        let a = "a".repeat(32);

        let holder = hold_write_lock();
        insert_object(&mut conn, &object(&a), 100).unwrap();
        holder.join().unwrap();

        let holder = hold_write_lock();
        assert_eq!(delete_object(&mut conn, &a).unwrap(), Some(5));
        holder.join().unwrap();
    }

    #[test]
    fn prune_removes_old_closures_but_keeps_what_survivors_need() {
        const DAY: i64 = 86400;
        let mut conn = db();
        let [a, b, s, n, p, q, c] =
            ['a', 'b', 's', 'n', 'p', 'q', 'c'].map(|x| x.to_string().repeat(32));
        let dep = |h: &str| format!("{h}-dep");
        // Old root a (self-referencing) → b (exclusive) and s (shared with
        // the new root n). Old root p is pinned, keeping q. Old c is
        // re-negotiated today, which is a push as far as prune is concerned.
        insert_object(
            &mut conn,
            &object(&a).referencing(&[&dep(&a), &dep(&b), &dep(&s)]),
            100,
        )
        .unwrap();
        for h in [&b, &s, &q, &c] {
            insert_object(&mut conn, &object(h), 100).unwrap();
        }
        insert_object(&mut conn, &object(&p).referencing(&[&dep(&q)]), 100).unwrap();
        insert_object(&mut conn, &object(&n).referencing(&[&dep(&s)]), 10 * DAY).unwrap();
        pin(&conn, "release", &p, None, 100).unwrap();
        let now = 10 * DAY + 1;
        missing(&mut conn, std::slice::from_ref(&c), Some(now)).unwrap();

        assert!(
            prunable(&conn, now - 1, now).is_err(),
            "a cutoff inside the in-progress-push window was accepted"
        );

        let expected = vec![brief(&a, 100), brief(&b, 100)];
        assert_eq!(prunable(&conn, 5 * DAY, now).unwrap(), expected);
        assert_eq!(
            total_bytes(&conn).unwrap(),
            35,
            "the mark (a dry run) deleted something"
        );

        delete_pruned(&mut conn, &expected).unwrap();
        for h in [&a, &b] {
            assert!(!exists(&conn, h).unwrap(), "{h} survived the prune");
        }
        for h in [&s, &n, &p, &q, &c] {
            assert!(exists(&conn, h).unwrap(), "{h} was pruned");
        }
        assert_eq!(total_bytes(&conn).unwrap(), 25);
    }

    #[test]
    fn prune_deletes_referrers_before_their_references() {
        // Batched deletes leave the cache closed after each commit only if no
        // batch removes a dependency while its referrer survives.
        let mut conn = db();
        let [a, b, c, d] = ['a', 'b', 'c', 'd'].map(|x| x.to_string().repeat(32));
        let dep = |h: &str| format!("{h}-dep");
        // c ← b ← a, c ← d, and b refers to itself.
        insert_object(&mut conn, &object(&c), 100).unwrap();
        insert_object(
            &mut conn,
            &object(&b).referencing(&[&dep(&b), &dep(&c)]),
            100,
        )
        .unwrap();
        insert_object(&mut conn, &object(&a).referencing(&[&dep(&b)]), 100).unwrap();
        insert_object(&mut conn, &object(&d).referencing(&[&dep(&c)]), 100).unwrap();
        let doomed = [&c, &b, &a, &d].map(|h| brief(h, 100));
        let order: Vec<&str> = referrers_first(&conn, &doomed)
            .unwrap()
            .into_iter()
            .map(|i| doomed[i].store_path_hash.as_str())
            .collect();
        let at = |h: &str| order.iter().position(|x| *x == h).unwrap();
        assert_eq!(order.len(), 4);
        assert!(
            at(&a) < at(&b) && at(&b) < at(&c) && at(&d) < at(&c),
            "{order:?}"
        );
    }

    #[test]
    fn migrate_seeds_pushed_at_from_created_at() {
        let conn = db();
        conn.execute_batch("ALTER TABLE objects DROP COLUMN pushed_at")
            .unwrap();
        conn.execute(
            "INSERT INTO objects (store_path_hash, store_path, name, nar_hash, nar_size,
                 file_hash, file_size, sigs, created_at, last_accessed_at)
             VALUES ('a', '/nix/store/a-x', 'x', 'h', 1, 'f', 1, '[]', 42, 42)",
            [],
        )
        .unwrap();
        migrate(&conn).unwrap();
        let pushed: i64 = conn
            .query_row("SELECT pushed_at FROM objects", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pushed, 42);
    }

    #[test]
    fn corrupt_sigs_are_an_error_not_an_unsigned_object() {
        let mut conn = db();
        let a = "a".repeat(32);
        insert_object(&mut conn, &object(&a), 100).unwrap();
        conn.execute("UPDATE objects SET sigs = 'not json'", [])
            .unwrap();
        assert!(get_object(&conn, &a).is_err());
    }

    #[test]
    fn last_accessed_bumps_are_debounced() {
        let mut conn = db();
        let (a, b) = ("a".repeat(32), "b".repeat(32));
        insert_object(&mut conn, &object(&a), 1000).unwrap();
        insert_object(&mut conn, &object(&b), 1000).unwrap();

        // Within the debounce window: the row stays put.
        bump_last_accessed(&mut conn, [&a], 1001, 86400).unwrap();
        assert_eq!(last_accessed(&conn, &a), 1000);

        // Past it: every row in the batch moves, as the pull path reads it.
        bump_last_accessed(&mut conn, [&a, &b], 1000 + 86401, 86400).unwrap();
        assert_eq!(last_accessed(&conn, &a), 1000 + 86401);
        assert_eq!(last_accessed(&conn, &b), 1000 + 86401);
        assert_eq!(
            get_object_and_last_accessed(&conn, &a).unwrap().unwrap().1,
            1000 + 86401
        );
    }

    fn last_accessed(conn: &Connection, hash: &str) -> i64 {
        get_object_and_last_accessed(conn, hash).unwrap().unwrap().1
    }

    #[test]
    fn brief_listing_carries_what_fsck_needs() {
        let mut conn = db();
        let (a, b) = ("a".repeat(32), "b".repeat(32));
        insert_object(&mut conn, &object(&a), 100).unwrap();
        insert_object(&mut conn, &object(&b), 200).unwrap();

        let rows = objects_after(&conn, None).unwrap();
        assert_eq!(rows, vec![brief(&a, 100), brief(&b, 200)]);
    }

    /// The sweep pages the rows by key: a page is what follows its cursor,
    /// and the cursor a page returns resumes after its last row.
    #[test]
    fn brief_listing_pages_by_key() {
        let mut conn = db();
        let hashes = ["a", "b", "c"].map(|c| c.repeat(32));
        for hash in &hashes {
            insert_object(&mut conn, &object(hash), 100).unwrap();
        }

        let first = objects_after(&conn, None).unwrap();
        assert_eq!(first.len(), 3);
        assert!(
            objects_after(&conn, Some(&first[2].store_path_hash))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            objects_after(&conn, Some(&first[0].store_path_hash)).unwrap(),
            vec![brief(&hashes[1], 100), brief(&hashes[2], 100)]
        );
    }

    /// The listing of a row the `object` fixture inserted at `created_at`.
    fn brief(hash: &str, created_at: i64) -> ObjectBrief {
        ObjectBrief {
            store_path_hash: hash.to_string(),
            name: "thing".into(),
            created_at,
            file_size: 5,
        }
    }

    #[test]
    fn closing_leaves_the_wal_sidecars_for_the_puller() {
        let dir = scratch_dir();
        let path = dir.join("garret.sqlite");
        let path = path.to_str().unwrap();

        let conn = open(path, true).unwrap();
        migrate(&conn).unwrap();
        drop(conn);
        // The Puller cannot create them, so the last close must not
        // remove them.
        for suffix in ["-wal", "-shm"] {
            assert!(
                std::path::Path::new(&format!("{path}{suffix}")).exists(),
                "{suffix} was removed on close"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn open_when_ready_waits_for_the_pusher_to_create_the_schema() {
        let dir = scratch_dir();
        let path = dir.join("garret.sqlite");
        let path = path.to_str().unwrap().to_owned();

        let waiter = tokio::spawn({
            let path = path.clone();
            async move { open_when_ready(&path, std::time::Duration::from_secs(30)).await }
        });
        // Not ready while the file is absent, nor while it exists unmigrated;
        // each sleep spans at least one retry.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        assert!(!waiter.is_finished());
        let created = open(&path, true).unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        assert!(!waiter.is_finished(), "an empty database is not ready");

        migrate(&created).unwrap();
        let conn = tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
            .await
            .expect("open_when_ready should return once the schema exists")
            .unwrap()
            .unwrap();
        assert!(!exists(&conn, "nope").unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn open_when_ready_gives_up_on_a_database_that_never_appears() {
        let err = open_when_ready(
            "/nonexistent-dir/garret.sqlite",
            std::time::Duration::from_secs(60),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("was not created"), "{err:#}");
    }

    #[tokio::test]
    async fn open_when_ready_fails_at_once_on_a_file_that_is_not_a_database() {
        let dir = scratch_dir();
        let path = dir.join("garret.sqlite");
        let path = path.to_str().unwrap().to_owned();
        std::fs::write(&path, b"not a sqlite database, just bytes").unwrap();
        let opened = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            open_when_ready(&path, std::time::Duration::from_secs(300)),
        )
        .await
        .expect("a corrupt database must not be waited on");
        assert!(opened.is_err());
    }
}
