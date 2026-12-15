//! SQLite storage: metadata tables, the SQL guard, operations (one transaction per user
//! command, recorded as a session changeset) and undo.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::session::{ConflictAction, Session};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS _tud_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS _tud_blobs (
    id           INTEGER PRIMARY KEY,
    created_at   TEXT NOT NULL DEFAULT (datetime('now')),
    op_id        INTEGER,
    source       TEXT NOT NULL,
    mime         TEXT NOT NULL,
    content      BLOB NOT NULL,
    status       TEXT NOT NULL DEFAULT 'pending',
    note         TEXT,
    organized_at TEXT
);
CREATE TABLE IF NOT EXISTS _tud_ops (
    id      INTEGER PRIMARY KEY,
    ts      TEXT NOT NULL DEFAULT (datetime('now')),
    verb    TEXT NOT NULL,
    input   TEXT NOT NULL,
    summary TEXT,
    status  TEXT NOT NULL,
    -- the operation that undid this one
    undone_by INTEGER
);
CREATE TABLE IF NOT EXISTS _tud_journal (
    op_id        INTEGER PRIMARY KEY,
    changeset    BLOB,
    had_ddl      INTEGER NOT NULL DEFAULT 0,
    snapshot     TEXT,
    rows_changed INTEGER NOT NULL DEFAULT 0,
    statements   TEXT NOT NULL DEFAULT '[]'
);
CREATE TABLE IF NOT EXISTS _tud_catalog (
    table_name  TEXT PRIMARY KEY,
    description TEXT NOT NULL,
    columns     TEXT,
    blob_ids    TEXT,
    updated_at  TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE TABLE IF NOT EXISTS _tud_notes (
    id   INTEGER PRIMARY KEY,
    ts   TEXT NOT NULL DEFAULT (datetime('now')),
    note TEXT NOT NULL
);
-- The operation that last changed each user table's rows.
CREATE TABLE IF NOT EXISTS _tud_table_versions (
    name    TEXT PRIMARY KEY,
    version INTEGER NOT NULL
);
-- Work the model did that can be reused while what it depended on is unchanged.
CREATE TABLE IF NOT EXISTS _tud_cache (
    id           INTEGER PRIMARY KEY,
    kind         TEXT NOT NULL,           -- 'answer' or 'layout'
    mode         TEXT NOT NULL,           -- the verb it answers, e.g. 'select'
    key          TEXT NOT NULL,           -- the normalized request, or a file's header
    request      TEXT NOT NULL,           -- as the person first wrote it, for listings
    prompt_hash  TEXT NOT NULL,
    tables       TEXT NOT NULL,           -- JSON array of the tables it depends on
    schema_hash  TEXT NOT NULL,           -- of those tables
    data         TEXT,                    -- JSON {table: version}; NULL if only the schema matters
    result       TEXT NOT NULL,           -- JSON
    op_id        INTEGER,                 -- the operation that made it
    last_op      INTEGER,                 -- the operation that last used it
    created_at   TEXT NOT NULL DEFAULT (datetime('now')),
    last_used_at TEXT,
    hits         INTEGER NOT NULL DEFAULT 0,
    UNIQUE (kind, mode, key)
);
"#;

/// The format of TUD's own tables. Kept in `_tud_meta` as `schema_version` (the name it has
/// always had); a database in an older format is brought up to date when it is opened.
const FORMAT: i64 = 2;
const READABLE_PRAGMAS: &[&str] = &[
    "table_info",
    "table_xinfo",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "table_list",
];

/// Name prefixes of the tables another program keeps in the same database (TLB, the backend
/// built on it). No agent and no direct SQL may read or write them or create, change or drop
/// anything named like them, and undo leaves them as they are.
pub const TLB_PREFIXES: &[&str] = &["_tlb_"];

/// TLB's read-only view of its users, which plans may join but nothing here may change.
pub const USERS_VIEW: &str = "users";

/// Whether a table belongs to TLB.
pub fn is_tlb(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    TLB_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Names the agent may never create, change or drop: TLB's tables, and `users` when `users`
/// is TLB's (see `Store::reserve_users`).
fn reserved(name: &str, users: bool) -> bool {
    is_tlb(name) || (users && name.eq_ignore_ascii_case(USERS_VIEW))
}

/// Tables that aren't the user's: TUD's own, SQLite's and TLB's.
pub fn is_internal(name: &str) -> bool {
    name.starts_with("_tud_") || name.starts_with("sqlite_") || is_tlb(name)
}

/// How much history is kept. Zero means no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    /// Snapshots kept, the newest.
    pub keep_snapshots: usize,
    /// Snapshots older than this many days are removed.
    pub snapshot_days: u32,
    /// A database larger than this isn't snapshotted at all; an operation that changes the
    /// schema can then only be undone if its changes were purely additive.
    pub max_snapshot_bytes: u64,
    /// Journal entries older than this many days are pruned; the operation stays in the
    /// history but can no longer be undone.
    pub journal_days: u32,
    /// The journal is pruned, oldest first, to stay under this size. The newest operation is
    /// always kept.
    pub journal_bytes: u64,
}

impl Default for Retention {
    /// As TUD has always kept them: twenty snapshots, and the whole journal.
    fn default() -> Retention {
        Retention {
            keep_snapshots: 20,
            snapshot_days: 0,
            max_snapshot_bytes: 0,
            journal_days: 0,
            journal_bytes: 0,
        }
    }
}

/// What the authorizer notices besides allowing or denying.
#[derive(Default)]
struct Watch {
    /// The columns of TLB's tables that the `users` view reads: a guarded statement may read
    /// those, through the view, and nothing else of TLB's.
    view_columns: Mutex<BTreeSet<(String, String)>>,
    /// While set, reads through the view are noted in `view_columns`.
    learning: AtomicBool,
    /// A guarded statement has read through the view.
    view_seen: AtomicBool,
    /// Tables, views and indexes dropped since this was last emptied.
    dropped: Mutex<BTreeSet<String>>,
    /// A reserved name a guarded statement was refused for.
    refused: Mutex<Option<String>>,
    /// `users` is TLB's view (or will be): nothing else may take the name.
    users: AtomicBool,
    /// While set (schema-only SQL), a guarded statement may read no user table except the one
    /// its own schema change is about, and may make nothing temporary.
    schema_only: AtomicBool,
    /// The tables the statement being prepared creates, alters or indexes, as SQLite named
    /// them to the authorizer. Emptied before each statement.
    targets: Mutex<BTreeSet<String>>,
    /// Why a schema-only statement was refused, if it was for reading or copying rows.
    schema_refused: Mutex<Option<String>>,
}

/// The refusal for schema-only SQL that reads or copies rows.
const NO_ROW_COPY: &str = "schema statements may not read or copy rows; create the table empty \
    (CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT, ...)). sql_query shows example rows \
    where you need to see what the data looks like";

pub struct Store {
    conn: Connection,
    /// When set, the authorizer applies the agent's restrictions.
    guard: Arc<AtomicBool>,
    /// Set by the authorizer whenever a schema-changing statement is prepared.
    ddl_seen: Arc<AtomicBool>,
    /// While set, the user tables that guarded statements read.
    reads: Reads,
    /// While set, the user tables that guarded statements would write to.
    writes: Reads,
    watch: Arc<Watch>,
    snapshot_dir: PathBuf,
    retention: Cell<Retention>,
    /// The size the file may grow to during this command, if it is limited.
    size_limit: Cell<Option<u64>>,
    /// Something failed because the file reached `size_limit`.
    full: Cell<bool>,
    /// Nothing is written to the file (`Store::unrecorded`).
    unrecorded: Cell<bool>,
    /// When the statement running now must stop; read by the progress handler, which
    /// interrupts it then (`Store::bound_statements`).
    stop_at: Arc<Mutex<Option<std::time::Instant>>>,
    /// How long one guarded statement may run. None: until the command's deadline.
    statement_limit: Cell<Option<std::time::Duration>>,
    /// When the command must have ended. Guarded statements stop then at the latest.
    deadline: Cell<Option<std::time::Instant>>,
}

/// How many steps of SQLite's machine run between two looks at the clock.
const STEPS_PER_LOOK: i32 = 1000;

type Reads = Arc<Mutex<Option<BTreeSet<String>>>>;

/// What preparing one statement of a plan showed about it. Nothing was run.
#[derive(Debug, Clone)]
pub struct StepInfo {
    /// The user tables it reads and those it writes, as SQLite's authorizer saw them.
    pub reads: BTreeSet<String>,
    pub writes: BTreeSet<String>,
    /// How many columns each row it returns has (0: it returns no rows).
    pub columns: usize,
    /// The names of those columns.
    pub names: Vec<String>,
    /// The parameters it binds, as written (`:title`, `?`, `@x`), without repeats.
    pub params: Vec<String>,
    /// It only reads.
    pub read_only: bool,
}

/// A cache entry as stored; `cache.rs` decides whether it still holds.
#[derive(Debug, Clone)]
pub struct CacheRow {
    pub id: i64,
    pub kind: String,
    pub mode: String,
    pub key: String,
    pub request: String,
    pub prompt_hash: String,
    pub tables: Vec<String>,
    pub schema_hash: String,
    pub data: Option<BTreeMap<String, i64>>,
    pub result: String,
    pub op_id: Option<i64>,
    pub last_op: Option<i64>,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub hits: i64,
    /// Older than the age limit given to `cache_rows`.
    pub old: bool,
}

#[derive(Debug, Clone)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct BlobInfo {
    pub id: i64,
    pub created_at: String,
    pub source: String,
    pub mime: String,
    pub size: usize,
}

#[derive(Debug, Clone)]
pub struct FailedBlob {
    pub id: i64,
    pub source: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OpInfo {
    pub id: i64,
    pub ts: String,
    pub verb: String,
    pub input: String,
    pub summary: Option<String>,
    pub status: String,
    pub had_ddl: bool,
    pub rows_changed: i64,
    pub statements: Vec<String>,
    /// What the model cost, as JSON, if it was asked.
    pub usage: Option<String>,
    /// Whether `undo` can still revert it.
    pub undoable: bool,
}

#[derive(Debug, Clone)]
pub struct ColumnInfo {
    pub name: String,
    pub decl_type: String,
    pub pk: bool,
    pub not_null: bool,
}

#[derive(Debug, Clone)]
pub struct TableInfo {
    pub name: String,
    pub columns: Vec<ColumnInfo>,
    pub rows: i64,
    pub description: Option<String>,
}

impl Store {
    pub fn open(path: &Path, snapshot_dir: PathBuf) -> Result<Store> {
        Store::open_with(path, snapshot_dir, false)
    }

    /// Opens a database file someone else made, such as the seed a compilation is sent: its
    /// schema is not trusted. Views, triggers, defaults, CHECKs and generated columns may then
    /// call only the functions SQLite marks harmless (`trusted_schema` off), the file can't be
    /// made to corrupt itself through TUD's SQL (defensive mode), and its journal is a plain
    /// file beside it, so it takes no more room than the database. Extensions are never
    /// loadable on any connection of TUD's.
    pub fn open_untrusted(path: &Path, snapshot_dir: PathBuf) -> Result<Store> {
        Store::open_with(path, snapshot_dir, true)
    }

    fn open_with(path: &Path, snapshot_dir: PathBuf, untrusted: bool) -> Result<Store> {
        let mut conn =
            Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        if untrusted {
            use rusqlite::config::DbConfig;
            // Before the first statement, which is when SQLite reads the schema.
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER, false)?;
            conn.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))?;
        }
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // A statement with no end would otherwise hold its thread, and whatever it holds, for
        // ever: every guarded statement (the model's) is stopped at its time.
        let stop_at: Arc<Mutex<Option<std::time::Instant>>> = Arc::default();
        let until = stop_at.clone();
        conn.progress_handler(
            STEPS_PER_LOOK,
            Some(move || {
                until
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some_and(|at| std::time::Instant::now() >= at)
            }),
        )?;
        let guard = Arc::new(AtomicBool::new(false));
        let ddl_seen = Arc::new(AtomicBool::new(false));
        let reads: Reads = Arc::default();
        let writes: Reads = Arc::default();
        let watch: Arc<Watch> = Arc::default();
        let (g, d, r, w, v) = (
            guard.clone(),
            ddl_seen.clone(),
            reads.clone(),
            writes.clone(),
            watch.clone(),
        );
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            authorize(&g, &d, &r, &w, &v, ctx)
        }))?;
        conn.execute_batch(SCHEMA)?;
        std::fs::create_dir_all(&snapshot_dir)?;
        let store = Store {
            conn,
            guard,
            ddl_seen,
            reads,
            writes,
            watch,
            snapshot_dir,
            retention: Cell::new(Retention::default()),
            size_limit: Cell::new(None),
            full: Cell::new(false),
            unrecorded: Cell::new(false),
            stop_at,
            statement_limit: Cell::new(None),
            deadline: Cell::new(None),
        };
        store.migrate()?;
        if store.users_view_sql()?.is_some() {
            store.reserve_users();
        }
        store.learn_users_view()?;
        Ok(store)
    }

    /// Brings TUD's own tables up to the current format, in one transaction.
    fn migrate(&self) -> Result<()> {
        let format = || -> Result<i64> {
            // Databases from before the format was kept are the first format.
            Ok(self
                .meta("schema_version")?
                .and_then(|v| v.parse().ok())
                .unwrap_or(1))
        };
        let found = format()?;
        if found > FORMAT {
            bail!(
                "this database was made by a newer TUD (format {found}; this one knows {FORMAT})"
            );
        }
        if found == FORMAT {
            return Ok(());
        }
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let migrated = (|| -> Result<()> {
            // Another process may have done it while this one waited for the lock.
            if format()? < 2 {
                self.conn.execute_batch(
                    "ALTER TABLE _tud_ops ADD COLUMN usage TEXT;
                     ALTER TABLE _tud_journal ADD COLUMN inverse TEXT;
                     ALTER TABLE _tud_journal ADD COLUMN pruned INTEGER NOT NULL DEFAULT 0;",
                )?;
            }
            self.set_meta("schema_version", &FORMAT.to_string())
        })();
        match migrated {
            Ok(()) => Ok(self.conn.execute_batch("COMMIT")?),
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e.context("bringing TUD's tables up to date"))
            }
        }
    }

    /// Notes which of TLB's columns its `users` view reads, if it has one.
    fn learn_users_view(&self) -> Result<()> {
        if self.users_view_sql()?.is_none() {
            return Ok(());
        }
        self.watch.learning.store(true, Ordering::SeqCst);
        let prepared = self
            .conn
            .prepare(&format!("SELECT * FROM {}", quote_ident(USERS_VIEW)))
            .map(|_| ());
        self.watch.learning.store(false, Ordering::SeqCst);
        // A view that no longer works is simply not readable.
        let _ = prepared;
        Ok(())
    }

    fn users_view_sql(&self) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'view' AND name = ?1 COLLATE NOCASE",
                [USERS_VIEW],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Treats `users` as TLB's: the agent can't make or change anything of that name, and undo
    /// leaves it alone. Always so where TLB's view is; a server for many databases sets it for
    /// every database, view or not.
    pub fn reserve_users(&self) {
        self.watch.users.store(true, Ordering::SeqCst);
    }

    fn users_reserved(&self) -> bool {
        self.watch.users.load(Ordering::SeqCst)
    }

    /// Sets how much history this store keeps from now on.
    pub fn set_retention(&self, retention: Retention) {
        self.retention.set(retention);
    }

    /// Limits how large the file may grow during this command. A write past it fails, and
    /// `is_full` then says so.
    pub fn limit_size(&self, bytes: u64) -> Result<()> {
        let page: i64 = self.conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let pages = (bytes / page.max(1) as u64).max(1);
        self.conn
            .query_row(&format!("PRAGMA max_page_count = {pages}"), [], |_| Ok(()))?;
        self.size_limit.set(Some(bytes));
        Ok(())
    }

    /// Bounds every guarded statement (the model's SQL, and the final query): it is interrupted
    /// `per_statement` after it starts or at `deadline`, whichever comes first.
    pub fn bound_statements(
        &self,
        per_statement: Option<std::time::Duration>,
        deadline: Option<std::time::Instant>,
    ) {
        self.statement_limit.set(per_statement);
        self.deadline.set(deadline);
    }

    /// The most bytes one string, blob or row may have on this connection (SQLite's
    /// `SQLITE_LIMIT_LENGTH`): what one value a statement makes (`zeroblob`, `randomblob`,
    /// `printf`, `replace`) can take of memory.
    pub fn limit_value_bytes(&self, bytes: i32) -> Result<()> {
        self.conn
            .set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH, bytes)?;
        Ok(())
    }

    /// From now on this connection writes nothing to the file: operations are neither
    /// journaled nor kept in the history (`_tud_ops`), and SQLite refuses any write
    /// (`query_only`). For a question asked of an app's database on a server for many
    /// databases: the app's file is the backend's, and a question leaves it as it was.
    pub fn unrecorded(&self) -> Result<()> {
        self.conn.execute_batch("PRAGMA query_only = 1")?;
        self.unrecorded.set(true);
        Ok(())
    }

    /// Whether `unrecorded` was set.
    pub fn is_unrecorded(&self) -> bool {
        self.unrecorded.get()
    }

    /// The size limit, if a write has run into it.
    pub fn hit_size_limit(&self) -> Option<u64> {
        self.size_limit.get().filter(|_| self.full.get())
    }

    /// Notes whether `e` is the file reaching its size limit.
    fn note_full(&self, e: &anyhow::Error) {
        if is_full(e) {
            self.full.set(true);
        }
    }

    /// How much room the database takes: its file (and write-ahead log), its journal, and its
    /// snapshots.
    pub fn sizes(&self, db_path: &Path) -> Result<serde_json::Value> {
        let file = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
        let mut wal = db_path.as_os_str().to_owned();
        wal.push("-wal");
        let journal: i64 = self.conn.query_row(
            "SELECT coalesce(sum(coalesce(length(changeset), 0) + length(statements)
                                + coalesce(length(inverse), 0)), 0) FROM _tud_journal",
            [],
            |r| r.get(0),
        )?;
        let snapshots: Vec<u64> = std::fs::read_dir(&self.snapshot_dir)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".sqlite"))
                    .map(|e| e.metadata().map_or(0, |m| m.len()))
                    .collect()
            })
            .unwrap_or_default();
        Ok(serde_json::json!({
            "database_bytes": file(db_path) + file(Path::new(&wal)),
            "journal_bytes": journal,
            "snapshot_bytes": snapshots.iter().sum::<u64>(),
            "snapshots": snapshots.len(),
        }))
    }

    #[cfg(test)]
    pub fn open_in(dir: &Path) -> Result<Store> {
        Store::open(&dir.join("test.sqlite"), dir.join("snapshots"))
    }

    pub fn init(&self, name: &str, description: &str) -> Result<()> {
        self.set_meta("name", name)?;
        self.set_meta("description", description)?;
        self.set_meta("schema_version", &FORMAT.to_string())?;
        Ok(())
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO _tud_meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM _tud_meta WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// Runs `f` with the agent restrictions switched on. A refusal to touch TLB's tables comes
    /// back saying so, rather than as SQLite's "not authorized".
    fn guarded<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.watch.view_seen.store(false, Ordering::SeqCst);
        *self.watch.refused.lock().unwrap() = None;
        let now = std::time::Instant::now();
        let stop = match (
            self.statement_limit.get().map(|d| now + d),
            self.deadline.get(),
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        *self.stop_at.lock().unwrap_or_else(|e| e.into_inner()) = stop;
        self.guard.store(true, Ordering::SeqCst);
        let out = f();
        self.guard.store(false, Ordering::SeqCst);
        *self.stop_at.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let out = match out {
            Err(e) if stop.is_some_and(|at| std::time::Instant::now() >= at) && interrupted(&e) => {
                let why = match self.deadline.get().is_some_and(|d| Some(d) == stop) {
                    true => "the command's deadline passed".to_string(),
                    false => format!(
                        "a statement may run for {} ms",
                        self.statement_limit.get().unwrap_or_default().as_millis()
                    ),
                };
                Err(e.context(format!(
                    "the statement ran too long and was stopped ({why})"
                )))
            }
            out => out,
        };
        let refused = self.watch.refused.lock().unwrap().take();
        match (out, refused) {
            (Err(e), Some(name)) => Err(e.context(format!(
                "{name} belongs to the backend that shares this database: TUD can't read, \
                 create, change or drop `users` or `_tlb_*` tables. The app's users are in the \
                 read-only view `users`, which can be joined; a route that manages users is \
                 served by the backend itself, so refuse it (reason unsupported)"
            ))),
            (out, _) => out,
        }
    }

    /// Runs schema-only SQL (already under the guard) one statement at a time, so that what a
    /// statement may read is decided by that statement's own schema change alone.
    fn run_schema_batch(&self, sql: &str) -> Result<()> {
        use rusqlite::fallible_iterator::FallibleIterator;
        *self.watch.schema_refused.lock().unwrap() = None;
        self.watch.schema_only.store(true, Ordering::SeqCst);
        let run = || -> rusqlite::Result<()> {
            let mut batch = rusqlite::Batch::new(&self.conn, sql);
            loop {
                self.watch.targets.lock().unwrap().clear();
                let Some(mut stmt) = batch.next()? else {
                    return Ok(());
                };
                // One step, as `execute_batch` does.
                stmt.raw_query().next()?;
            }
        };
        let out = run();
        self.watch.schema_only.store(false, Ordering::SeqCst);
        self.watch.targets.lock().unwrap().clear();
        let refused = self.watch.schema_refused.lock().unwrap().take();
        match (out, refused) {
            (Err(e), Some(why)) => Err(anyhow::Error::from(e).context(why)),
            (out, _) => Ok(out?),
        }
    }

    // ---------------------------------------------------------------- cache support

    /// Starts noting which user tables guarded statements read (the agent's and final queries).
    pub fn start_reads(&self) {
        *self.reads.lock().unwrap() = Some(BTreeSet::new());
    }

    /// The tables read since `start_reads`, and stops noting them.
    pub fn take_reads(&self) -> BTreeSet<String> {
        self.reads.lock().unwrap().take().unwrap_or_default()
    }

    /// The tables a read-only statement reads, found by preparing it.
    pub fn tables_read_by(&self, sql: &str) -> Result<BTreeSet<String>> {
        let outer = self.reads.lock().unwrap().replace(BTreeSet::new());
        let prepared = self.guarded(|| Ok(self.conn.prepare(sql).map(|_| ())?));
        let tables = std::mem::replace(&mut *self.reads.lock().unwrap(), outer).unwrap_or_default();
        prepared?;
        Ok(tables)
    }

    /// Checks one statement of a plan (`prepare`) without running it: it must be a single
    /// statement that the guard allows against the schema as it is now, and not one that
    /// changes the schema. The tables come from SQLite's authorizer, not from reading the SQL.
    pub fn check_step(&self, sql: &str) -> Result<StepInfo> {
        use rusqlite::fallible_iterator::FallibleIterator;
        let outer_reads = self.reads.lock().unwrap().replace(BTreeSet::new());
        let outer_writes = self.writes.lock().unwrap().replace(BTreeSet::new());
        self.ddl_seen.store(false, Ordering::SeqCst);
        let prepared = self.guarded(|| {
            let mut batch = rusqlite::Batch::new(&self.conn, sql);
            let Some(stmt) = batch.next()? else {
                bail!("there is no SQL statement");
            };
            let mut params: Vec<String> = Vec::new();
            for i in 1..=stmt.parameter_count() {
                let name = stmt.parameter_name(i).unwrap_or("?").to_string();
                if !params.contains(&name) {
                    params.push(name);
                }
            }
            let names: Vec<String> = stmt.column_names().map(|n| n.to_string()).collect();
            let read_only = stmt.readonly();
            drop(stmt);
            // Preparing what follows is how SQLite says whether anything does.
            if batch.next()?.is_some() {
                bail!("more than one statement; a step is exactly one");
            }
            Ok((names, params, read_only))
        });
        let reads =
            std::mem::replace(&mut *self.reads.lock().unwrap(), outer_reads).unwrap_or_default();
        let writes =
            std::mem::replace(&mut *self.writes.lock().unwrap(), outer_writes).unwrap_or_default();
        let (names, params, read_only) = prepared?;
        if self.ddl_seen.load(Ordering::SeqCst) {
            bail!("a step can't change the schema");
        }
        Ok(StepInfo {
            reads,
            writes,
            columns: names.len(),
            names,
            params,
            read_only,
        })
    }

    /// The version of each table's rows: the operation that last changed them (0: never).
    pub fn table_versions(&self, tables: &[String]) -> Result<BTreeMap<String, i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT version FROM _tud_table_versions WHERE name = ?1")?;
        let mut out = BTreeMap::new();
        for t in tables {
            let v: Option<i64> = stmt.query_row([t], |r| r.get(0)).optional()?;
            out.insert(t.clone(), v.unwrap_or(0));
        }
        Ok(out)
    }

    /// The `CREATE` statements of these tables (or views), "missing" for absent ones. Indexes
    /// are left out: they change how fast a query runs, not what it returns.
    pub fn schema_of(&self, tables: &[String]) -> Result<String> {
        let mut stmt = self.conn.prepare(
            "SELECT group_concat(sql, ';') FROM (SELECT sql FROM sqlite_master
             WHERE tbl_name = ?1 AND type IN ('table', 'view') AND sql IS NOT NULL)",
        )?;
        let mut out = String::new();
        for t in tables {
            let sql: Option<String> = stmt.query_row([t], |r| r.get(0))?;
            out.push_str(&format!("{t}={}\n", sql.as_deref().unwrap_or("missing")));
        }
        Ok(out)
    }

    /// Cache rows matching `cond`; `old` is set on those older than `max_age_days` (0: never).
    pub fn cache_rows(
        &self,
        cond: &str,
        args: &[&dyn rusqlite::ToSql],
        max_age_days: u32,
    ) -> Result<Vec<CacheRow>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id, kind, mode, key, request, prompt_hash, tables, schema_hash, data, result,
                    op_id, last_op, created_at, last_used_at, hits,
                    ?{} > 0 AND created_at < datetime('now', '-' || ?{} || ' days')
             FROM _tud_cache WHERE {cond} ORDER BY id",
            args.len() + 1,
            args.len() + 1
        ))?;
        let mut all: Vec<&dyn rusqlite::ToSql> = args.to_vec();
        all.push(&max_age_days);
        let rows = stmt.query_map(&all[..], |r| {
            let tables: String = r.get(6)?;
            let data: Option<String> = r.get(8)?;
            Ok(CacheRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                mode: r.get(2)?,
                key: r.get(3)?,
                request: r.get(4)?,
                prompt_hash: r.get(5)?,
                tables: serde_json::from_str(&tables).unwrap_or_default(),
                schema_hash: r.get(7)?,
                data: data.and_then(|d| serde_json::from_str(&d).ok()),
                result: r.get(9)?,
                op_id: r.get(10)?,
                last_op: r.get(11)?,
                created_at: r.get(12)?,
                last_used_at: r.get(13)?,
                hits: r.get(14)?,
                old: r.get(15)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Adds or replaces the entry for (kind, mode, key), keeping at most `max_entries`
    /// (the least recently used go first).
    pub fn cache_put(&self, row: &CacheRow, max_entries: usize) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO _tud_cache(kind, mode, key, request, prompt_hash, tables, schema_hash,
                                    data, result, op_id, last_op)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)
             ON CONFLICT(kind, mode, key) DO UPDATE SET
                request = excluded.request, prompt_hash = excluded.prompt_hash,
                tables = excluded.tables, schema_hash = excluded.schema_hash, data = excluded.data,
                result = excluded.result, op_id = excluded.op_id, last_op = excluded.last_op,
                created_at = datetime('now'), last_used_at = NULL, hits = 0",
            params![
                row.kind,
                row.mode,
                row.key,
                row.request,
                row.prompt_hash,
                serde_json::to_string(&row.tables)?,
                row.schema_hash,
                row.data.as_ref().map(serde_json::to_string).transpose()?,
                row.result,
                row.op_id,
            ],
        )?;
        let id = self.conn.query_row(
            "SELECT id FROM _tud_cache WHERE kind = ?1 AND mode = ?2 AND key = ?3",
            params![row.kind, row.mode, row.key],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "DELETE FROM _tud_cache WHERE id IN (SELECT id FROM _tud_cache
                ORDER BY coalesce(last_used_at, created_at) DESC, id DESC LIMIT -1 OFFSET ?1)",
            [max_entries as i64],
        )?;
        Ok(id)
    }

    /// Records that operation `op_id` was served from entry `id`.
    pub fn cache_used(&self, id: i64, op_id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE _tud_cache SET hits = hits + 1, last_used_at = datetime('now'), last_op = ?2
             WHERE id = ?1",
            params![id, op_id],
        )?;
        Ok(())
    }

    pub fn cache_delete(&self, ids: &[i64]) -> Result<usize> {
        let mut n = 0;
        for id in ids {
            n += self
                .conn
                .execute("DELETE FROM _tud_cache WHERE id = ?1", [id])?;
        }
        Ok(n)
    }

    // ---------------------------------------------------------------- blobs

    /// Stores raw input as a pending blob and records the insert as an operation.
    pub fn insert_blob(
        &self,
        input: &str,
        source: &str,
        mime: &str,
        content: &[u8],
    ) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO _tud_ops(verb, input, status) VALUES ('insert', ?1, 'committed')",
            [input],
        )?;
        let op_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO _tud_blobs(op_id, source, mime, content) VALUES (?1, ?2, ?3, ?4)",
            params![op_id, source, mime, content],
        )?;
        let blob_id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE _tud_ops SET summary = ?1 WHERE id = ?2",
            params![
                format!("stored blob #{blob_id} ({mime}, {} bytes)", content.len()),
                op_id
            ],
        )?;
        tx.commit()?;
        Ok(blob_id)
    }

    pub fn pending_blobs(&self) -> Result<Vec<BlobInfo>> {
        self.blobs_where("status = 'pending'")
    }

    /// The `CREATE INDEX` statements on user tables, as `(table, sql)`.
    pub fn indexes(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT tbl_name, sql FROM sqlite_master
             WHERE type = 'index' AND sql IS NOT NULL
               AND tbl_name NOT LIKE '\\_tud\\_%' ESCAPE '\\' AND tbl_name NOT LIKE 'sqlite\\_%' ESCAPE '\\'
             ORDER BY tbl_name, name",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Recent `select` and free-form queries from the history: `(sql, times run)`.
    pub fn recent_queries(&self, limit: usize) -> Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT summary FROM _tud_ops
             WHERE verb IN ('select', 'free') AND status = 'committed' AND summary LIKE 'returned %'
             ORDER BY id DESC LIMIT ?1",
        )?;
        let summaries = stmt.query_map([limit as i64], |r| r.get::<_, String>(0))?;
        let mut counts: BTreeMap<String, i64> = BTreeMap::new();
        for s in summaries {
            // "returned N rows: SQL" or "returned N rows (saved answer #id): SQL"
            if let Some((_, sql)) = s?.split_once(": ") {
                *counts.entry(sql.to_string()).or_default() += 1;
            }
        }
        Ok(counts.into_iter().collect())
    }

    /// Which of these blobs are organized.
    pub fn organized_blobs(&self, ids: &[i64]) -> Result<Vec<i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT 1 FROM _tud_blobs WHERE id = ?1 AND status = 'organized'")?;
        let mut out = Vec::new();
        for id in ids {
            if stmt.exists([id])? {
                out.push(*id);
            }
        }
        Ok(out)
    }

    /// Blobs the agent gave up on, with its reason.
    pub fn failed_blobs(&self) -> Result<Vec<FailedBlob>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, source, note FROM _tud_blobs WHERE status = 'failed' ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(FailedBlob {
                id: r.get(0)?,
                source: r.get(1)?,
                note: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn blobs_where(&self, cond: &str) -> Result<Vec<BlobInfo>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id, created_at, source, mime, length(content)
             FROM _tud_blobs WHERE {cond} ORDER BY id"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok(BlobInfo {
                id: r.get(0)?,
                created_at: r.get(1)?,
                source: r.get(2)?,
                mime: r.get(3)?,
                size: r.get::<_, i64>(4)? as usize,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn blob(&self, id: i64) -> Result<(BlobInfo, Vec<u8>)> {
        let info = self
            .blobs_where(&format!("id = {id}"))?
            .pop()
            .ok_or_else(|| anyhow!("no blob #{id}"))?;
        let content: Vec<u8> =
            self.conn
                .query_row("SELECT content FROM _tud_blobs WHERE id = ?1", [id], |r| {
                    r.get(0)
                })?;
        Ok((info, content))
    }

    /// The first `bytes` bytes of a blob, without reading the rest.
    pub fn blob_head(&self, id: i64, bytes: usize) -> Result<(BlobInfo, Vec<u8>)> {
        let info = self
            .blobs_where(&format!("id = {id}"))?
            .pop()
            .ok_or_else(|| anyhow!("no blob #{id}"))?;
        let head: Vec<u8> = self.conn.query_row(
            "SELECT substr(content, 1, ?2) FROM _tud_blobs WHERE id = ?1",
            params![id, bytes as i64],
            |r| r.get(0),
        )?;
        Ok((info, head))
    }

    /// A blob already stored from `source` with exactly this content: its id and status.
    pub fn find_blob(&self, source: &str, content: &[u8]) -> Result<Option<(i64, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, status FROM _tud_blobs
                 WHERE source = ?1 AND length(content) = ?2 AND content = ?3
                 ORDER BY id DESC LIMIT 1",
                params![source, content.len() as i64, content],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn set_blob_status(&self, id: i64, status: &str, note: Option<&str>) -> Result<()> {
        if !matches!(status, "organized" | "failed" | "pending") {
            bail!("status must be organized, failed or pending");
        }
        let n = self.conn.execute(
            "UPDATE _tud_blobs SET status = ?1, note = coalesce(?2, note),
                 organized_at = CASE WHEN ?1 = 'organized' THEN datetime('now') END
             WHERE id = ?3",
            params![status, note, id],
        )?;
        if n == 0 {
            bail!("no blob #{id}");
        }
        Ok(())
    }

    // ---------------------------------------------------------------- catalog & notes

    pub fn upsert_catalog(
        &self,
        table: &str,
        description: &str,
        columns: Option<&str>,
        blob_ids: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO _tud_catalog(table_name, description, columns, blob_ids)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(table_name) DO UPDATE SET
                description = excluded.description,
                columns = coalesce(excluded.columns, columns),
                blob_ids = coalesce(excluded.blob_ids, blob_ids),
                updated_at = datetime('now')",
            params![table, description, columns, blob_ids],
        )?;
        Ok(())
    }

    pub fn add_note(&self, note: &str) -> Result<()> {
        self.conn
            .execute("INSERT INTO _tud_notes(note) VALUES (?1)", [note])?;
        Ok(())
    }

    pub fn notes(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT note FROM _tud_notes ORDER BY id")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---------------------------------------------------------------- schema

    pub fn user_tables(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?;
        let names = stmt.query_map([], |r| r.get::<_, String>(0))?;
        Ok(names
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|n| !is_internal(n))
            .collect())
    }

    pub fn describe(&self) -> Result<Vec<TableInfo>> {
        let mut out = Vec::new();
        for name in self.user_tables()? {
            let mut stmt = self.conn.prepare(
                "SELECT name, type, pk, \"notnull\" FROM pragma_table_info(?1) ORDER BY cid",
            )?;
            let columns = stmt
                .query_map([&name], |r| {
                    Ok(ColumnInfo {
                        name: r.get(0)?,
                        decl_type: r.get(1)?,
                        pk: r.get::<_, i64>(2)? > 0,
                        not_null: r.get::<_, i64>(3)? != 0,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let rows = self.conn.query_row(
                &format!("SELECT count(*) FROM {}", quote_ident(&name)),
                [],
                |r| r.get(0),
            )?;
            let description = self
                .conn
                .query_row(
                    "SELECT description FROM _tud_catalog WHERE table_name = ?1",
                    [&name],
                    |r| r.get(0),
                )
                .optional()?;
            out.push(TableInfo {
                name,
                columns,
                rows,
                description,
            });
        }
        Ok(out)
    }

    /// Whether `table` has a column named `column`.
    pub fn has_column(&self, table: &str, column: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM pragma_table_xinfo(?1) WHERE name = ?2 COLLATE NOCASE",
            [table, column],
            |r| r.get::<_, i64>(0),
        )? > 0)
    }

    /// Whether TLB's `users` view is here.
    pub fn has_users_view(&self) -> Result<bool> {
        Ok(self.users_view_sql()?.is_some())
    }

    /// TLB's `users` view, described like a table, if it is here.
    pub fn users_view(&self) -> Result<Option<TableInfo>> {
        if !self.has_users_view()? {
            return Ok(None);
        }
        let mut stmt = self
            .conn
            .prepare("SELECT name, type FROM pragma_table_info(?1) ORDER BY cid")?;
        let columns = stmt
            .query_map([USERS_VIEW], |r| {
                Ok(ColumnInfo {
                    name: r.get(0)?,
                    decl_type: r.get(1)?,
                    pk: false,
                    not_null: false,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let rows = self
            .conn
            .query_row(
                &format!("SELECT count(*) FROM {}", quote_ident(USERS_VIEW)),
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        Ok(Some(TableInfo {
            name: USERS_VIEW.into(),
            columns,
            rows,
            description: None,
        }))
    }

    /// Why the guard refuses `sql` outright, if it does. Each statement is prepared under the
    /// guard and none is run. SQL that fails for any other reason (a table that isn't there,
    /// words that only look like SQL) gives None.
    pub fn refusal(&self, sql: &str) -> Option<anyhow::Error> {
        use rusqlite::fallible_iterator::FallibleIterator;
        let checked = self.guarded(|| {
            let mut batch = rusqlite::Batch::new(&self.conn, sql);
            while batch.next()?.is_some() {}
            Ok(())
        });
        let e = checked.err()?;
        // SQLite looks a table up before it asks the authorizer, so one of TLB's that isn't
        // there yet fails as missing; it is refused all the same.
        let missing = format!("{e:#}")
            .split("no such table: ")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .map(|t| {
                t.trim_start_matches("main.")
                    .trim_end_matches(':')
                    .to_string()
            })
            .filter(|t| is_tlb(t));
        if let Some(table) = missing {
            return Some(anyhow::Error::new(Refused(format!(
                "TUD's guard refuses this SQL; nothing ran: {table} belongs to the backend that \
                 shares this database, and TUD can't read or write `_tlb_*` tables"
            ))));
        }
        is_refusal(&e).then(|| e.context("TUD's guard refuses this SQL; nothing ran"))
    }

    /// Runs a read-only statement outside any operation (used for direct SQL and final results).
    pub fn query(&self, sql: &str, max_rows: Option<usize>) -> Result<QueryResult> {
        self.guarded(|| run_query(&self.conn, sql, max_rows))
    }

    // ---------------------------------------------------------------- operations

    pub fn list_ops(&self, limit: usize) -> Result<Vec<OpInfo>> {
        let mut stmt = self.conn.prepare(
            "SELECT o.id, o.ts, o.verb, o.input, o.summary, o.status,
                    coalesce(j.had_ddl, 0), coalesce(j.rows_changed, 0), coalesce(j.statements, '[]'),
                    o.usage, coalesce(j.pruned, 0), j.inverse, j.snapshot
             FROM _tud_ops o LEFT JOIN _tud_journal j ON j.op_id = o.id
             ORDER BY o.id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            let stmts: String = r.get(8)?;
            let had_ddl = r.get::<_, i64>(6)? != 0;
            let pruned = r.get::<_, i64>(10)? != 0;
            let inverse: Option<String> = r.get(11)?;
            let snapshot: Option<String> = r.get(12)?;
            let status: String = r.get(5)?;
            let undoable = status == "committed"
                && !pruned
                && (!had_ddl
                    || Additive::from_journal(inverse.as_deref()).is_some()
                    || snapshot.is_some_and(|p| Path::new(&p).exists()));
            Ok(OpInfo {
                id: r.get(0)?,
                ts: r.get(1)?,
                verb: r.get(2)?,
                input: r.get(3)?,
                summary: r.get(4)?,
                status,
                had_ddl,
                rows_changed: r.get(7)?,
                statements: serde_json::from_str(&stmts).unwrap_or_default(),
                usage: r.get(9)?,
                undoable,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Undoes operation `target` as an operation of its own, returning what happened.
    pub fn undo(&self, target: i64, cascade: bool) -> Result<String> {
        let op = self.begin_op("undo", &format!("#{target}"), true)?;
        match op.undo(target, cascade) {
            Ok(msg) => {
                op.commit(&msg)?;
                Ok(msg)
            }
            Err(e) => {
                op.rollback(&e.to_string())?;
                Err(e)
            }
        }
    }

    /// Starts an operation. Mutating operations snapshot the database first (schema changes
    /// can't be undone from a changeset) and record their data changes in a session.
    pub fn begin_op(&self, verb: &str, input: &str, mutating: bool) -> Result<Op<'_>> {
        let unrecorded = self.unrecorded.get();
        if unrecorded && mutating {
            bail!("this command is read-only; data cannot be changed here");
        }
        // Unrecorded, an operation has no row in the history, and its id is 0.
        let id = match unrecorded {
            true => 0,
            false => {
                self.conn.execute(
                    "INSERT INTO _tud_ops(verb, input, status) VALUES (?1, ?2, 'running')",
                    params![verb, input],
                )?;
                self.conn.last_insert_rowid()
            }
        };
        // In WAL mode the copy waits until commit, and is made only if the operation can't be
        // undone without one (see `Op::commit`). Otherwise it is made now, as it always was.
        let lazy = mutating && self.wal()?;
        let snapshot = if mutating && !lazy && self.may_snapshot()? {
            let path = self.snapshot_dir.join(format!("op-{id}.sqlite"));
            let _ = std::fs::remove_file(&path);
            self.conn.execute_batch(&format!(
                "VACUUM INTO {}",
                quote_literal(&path.to_string_lossy())
            ))?;
            Some(path)
        } else {
            None
        };
        let open = mutating || !unrecorded;
        if open {
            self.conn
                .execute_batch(if mutating { "BEGIN IMMEDIATE" } else { "BEGIN" })?;
        }
        let session = if mutating {
            let mut s = Session::new(&self.conn)?;
            s.table_filter(Some(|name: &str| !is_internal(name)));
            s.attach::<&str>(None)?;
            Some(s)
        } else {
            None
        };
        let before = match mutating {
            true => Some(schema_now(&self.conn, self.users_reserved())?),
            false => None,
        };
        Ok(Op {
            store: self,
            id,
            session: RefCell::new(session),
            snapshot,
            had_ddl: Cell::new(false),
            restored: Cell::new(false),
            rows_changed: Cell::new(0),
            statements: RefCell::new(Vec::new()),
            ddl: RefCell::new(Vec::new()),
            done: Cell::new(false),
            before,
            lazy,
            additive_only: Cell::new(false),
            dropped: RefCell::default(),
            usage: RefCell::new(None),
            open,
        })
    }

    fn wal(&self) -> Result<bool> {
        let mode: String = self
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        Ok(mode.eq_ignore_ascii_case("wal"))
    }

    /// A snapshot of the database as last committed, made through a connection of its own.
    /// In WAL mode that is the database as it was before the running operation, which holds
    /// the write lock and has committed nothing. None if the database is over the size limit.
    fn snapshot_committed(&self, id: i64) -> Result<Option<PathBuf>> {
        if !self.may_snapshot()? {
            return Ok(None);
        }
        let db = self
            .conn
            .path()
            .filter(|p| !p.is_empty())
            .ok_or_else(|| anyhow!("the database has no file to snapshot"))?;
        let path = self.snapshot_dir.join(format!("op-{id}.sqlite"));
        let _ = std::fs::remove_file(&path);
        let other = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        other.busy_timeout(std::time::Duration::from_secs(5))?;
        other.execute_batch(&format!(
            "VACUUM INTO {}",
            quote_literal(&path.to_string_lossy())
        ))?;
        Ok(Some(path))
    }

    /// Whether the database is small enough to snapshot.
    fn may_snapshot(&self) -> Result<bool> {
        let max = self.retention.get().max_snapshot_bytes;
        if max == 0 {
            return Ok(true);
        }
        let bytes: i64 = self.conn.query_row(
            "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
            [],
            |r| r.get(0),
        )?;
        Ok(bytes as u64 <= max)
    }

    /// Forgets the changesets and snapshots of old operations, as the retention says. Their
    /// rows in `_tud_ops` stay, and `undo` says they can no longer be undone. `keep` (the
    /// operation that just committed) is never pruned.
    fn prune_journal(&self, keep: i64) -> Result<()> {
        let r = self.retention.get();
        if r.journal_days == 0 && r.journal_bytes == 0 {
            return Ok(());
        }
        let entries: Vec<(i64, i64, Option<String>, bool)> = {
            let mut stmt = self.conn.prepare(
                "SELECT j.op_id,
                        coalesce(length(j.changeset), 0) + length(j.statements)
                            + coalesce(length(j.inverse), 0),
                        j.snapshot, o.ts < datetime('now', '-' || ?1 || ' days')
                 FROM _tud_journal j JOIN _tud_ops o ON o.id = j.op_id
                 WHERE j.pruned = 0 ORDER BY j.op_id DESC",
            )?;
            stmt.query_map([r.journal_days], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut total = 0u64;
        for (id, size, snapshot, old) in entries {
            total += size as u64;
            let too_old = r.journal_days > 0 && old;
            let too_much = r.journal_bytes > 0 && total > r.journal_bytes;
            if id == keep || !(too_old || too_much) {
                continue;
            }
            if let Some(path) = snapshot {
                let _ = std::fs::remove_file(path);
            }
            self.conn.execute(
                "UPDATE _tud_journal SET changeset = NULL, statements = '[]', inverse = NULL,
                     snapshot = NULL, pruned = 1 WHERE op_id = ?1",
                [id],
            )?;
        }
        Ok(())
    }

    /// What undoing operation `target` would do and what it would lose, without doing it.
    pub fn undo_preview(&self, target: i64) -> Result<serde_json::Value> {
        let conn = &self.conn;
        let j = journal_row(conn, target)?.ok_or_else(|| anyhow!("no operation #{target}"))?;
        let mut out = json!({ "id": target, "verb": j.verb });
        let impossible = |mut out: serde_json::Value, why: String| {
            out["possible"] = false.into();
            out["why"] = why.into();
            Ok(out)
        };
        if j.status != "committed" {
            return impossible(
                out,
                format!("operation #{target} is {}, not committed", j.status),
            );
        }
        if j.pruned {
            return impossible(out, pruned_message(target));
        }
        let own = changeset_counts(j.changeset.as_deref().unwrap_or_default())?;
        if !j.had_ddl {
            out["possible"] = true.into();
            out["method"] = "changeset".into();
            out["reverts"] = json!(own);
            out["loses"] = json!({});
            out["note"] = "only this operation's own row changes are reverted; rows changed \
                           again since are kept as they are"
                .into();
            return Ok(out);
        }
        if let Some(add) = Additive::from_journal(j.inverse.as_deref()) {
            let touched = add.touched();
            let since = written_since(conn, target, Some(&touched))?;
            let tables: Vec<serde_json::Value> = add
                .tables
                .iter()
                .map(|t| json!({ "table": t, "rows": count_rows(conn, t, None) }))
                .collect();
            let columns: Vec<serde_json::Value> = add
                .columns
                .iter()
                .map(|(t, c)| json!({ "table": t, "column": c, "values": count_rows(conn, t, Some(c)) }))
                .collect();
            let created: BTreeSet<String> = add.tables.iter().map(|t| t.to_lowercase()).collect();
            let reverts: BTreeMap<&String, &i64> = own
                .iter()
                .filter(|(t, _)| !created.contains(&t.to_lowercase()))
                .collect();
            out["possible"] = true.into();
            out["method"] = "additive".into();
            out["loses"] = json!({
                "tables": tables, "columns": columns,
                "indexes": add.indexes, "views": add.views,
            });
            out["reverts"] = json!(reverts);
            out["rows_written_since"] = json!(since.rows);
            out["later_operations"] = json!(since.ops);
            out["needs_cascade"] = (!since.ops.is_empty()).into();
            return Ok(out);
        }
        let Some(snapshot) = j
            .snapshot
            .as_ref()
            .map(PathBuf::from)
            .filter(|p| p.exists())
        else {
            return impossible(out, no_snapshot_message(target, j.inverse.as_deref()));
        };
        let since = written_since(conn, target, None)?;
        let later = later_changes(conn, target)?;
        let snap = Connection::open_with_flags(&snapshot, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut names: BTreeSet<String> = self.user_tables()?.into_iter().collect();
        let then_tables: Vec<String> = {
            let mut stmt = snap.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
            stmt.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?
                .into_iter()
                .filter(|n| !is_internal(n))
                .collect()
        };
        names.extend(then_tables.iter().cloned());
        let tables: Vec<serde_json::Value> = names
            .iter()
            .map(|t| {
                let then = then_tables
                    .contains(t)
                    .then(|| count_rows(&snap, t, None));
                json!({ "table": t, "rows_now": count_rows(conn, t, None), "rows_in_snapshot": then })
            })
            .collect();
        out["possible"] = true.into();
        out["method"] = "snapshot".into();
        out["why_not_additive"] = not_additive_reason(j.inverse.as_deref()).into();
        out["restores"] = json!(tables);
        out["rows_written_since"] = json!(since.rows);
        out["later_operations"] = json!(later);
        out["needs_cascade"] = (!later.is_empty()).into();
        Ok(out)
    }

    fn prune_snapshots(&self) -> Result<()> {
        let mut files: Vec<(i64, PathBuf)> = std::fs::read_dir(&self.snapshot_dir)?
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                let id = name
                    .strip_prefix("op-")?
                    .strip_suffix(".sqlite")?
                    .parse()
                    .ok()?;
                Some((id, e.path()))
            })
            .collect();
        files.sort();
        let r = self.retention.get();
        let excess = match r.keep_snapshots {
            0 => 0,
            keep => files.len().saturating_sub(keep),
        };
        let max_age = std::time::Duration::from_secs(u64::from(r.snapshot_days) * 86_400);
        let too_old = |path: &Path| {
            r.snapshot_days > 0
                && path
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > max_age)
        };
        for (i, (_, path)) in files.iter().enumerate() {
            if i < excess || too_old(path) {
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(())
    }
}

/// What the journal holds about one operation.
struct JournalRow {
    status: String,
    verb: String,
    changeset: Option<Vec<u8>>,
    had_ddl: bool,
    snapshot: Option<String>,
    inverse: Option<String>,
    pruned: bool,
}

fn journal_row(conn: &Connection, id: i64) -> Result<Option<JournalRow>> {
    Ok(conn
        .query_row(
            "SELECT o.status, o.verb, j.changeset, coalesce(j.had_ddl, 0), j.snapshot, j.inverse,
                    coalesce(j.pruned, 0)
             FROM _tud_ops o LEFT JOIN _tud_journal j ON j.op_id = o.id WHERE o.id = ?1",
            [id],
            |r| {
                Ok(JournalRow {
                    status: r.get(0)?,
                    verb: r.get(1)?,
                    changeset: r.get(2)?,
                    had_ddl: r.get::<_, i64>(3)? != 0,
                    snapshot: r.get(4)?,
                    inverse: r.get(5)?,
                    pruned: r.get::<_, i64>(6)? != 0,
                })
            },
        )
        .optional()?)
}

fn pruned_message(id: i64) -> String {
    format!(
        "operation #{id} can no longer be undone: its record was pruned to keep the journal \
         small (it is still in the history)"
    )
}

fn no_snapshot_message(id: i64, inverse: Option<&str>) -> String {
    let why = not_additive_reason(inverse).unwrap_or_else(|| "it wasn't recorded".into());
    format!(
        "operation #{id} changed the schema in a way that can't be reversed directly ({why}), \
         and no snapshot of the database before it is kept (it was pruned, or the database was \
         over the snapshot size limit), so it can't be undone"
    )
}

/// The later committed operations that changed rows or the schema: what restoring a snapshot
/// taken before `target` reverts too.
fn later_changes(conn: &Connection, target: i64) -> Result<Vec<i64>> {
    let mut stmt = conn.prepare(
        "SELECT o.id FROM _tud_ops o JOIN _tud_journal j ON j.op_id = o.id
         WHERE o.id > ?1 AND o.status = 'committed'
           AND (j.had_ddl = 1 OR j.rows_changed > 0) ORDER BY o.id",
    )?;
    Ok(stmt
        .query_map([target], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Rows written after `target` by later committed operations, by table (all tables, or those
/// in `only`), and which operations wrote them. An operation whose changeset was pruned is
/// counted as one that may have.
struct Since {
    rows: BTreeMap<String, i64>,
    ops: Vec<i64>,
}

fn written_since(conn: &Connection, target: i64, only: Option<&BTreeSet<String>>) -> Result<Since> {
    let later: Vec<(i64, Option<Vec<u8>>, bool)> = {
        let mut stmt = conn.prepare(
            "SELECT o.id, j.changeset, j.pruned FROM _tud_ops o JOIN _tud_journal j ON j.op_id = o.id
             WHERE o.id > ?1 AND o.status = 'committed' ORDER BY o.id",
        )?;
        stmt.query_map([target], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let mut out = Since {
        rows: BTreeMap::new(),
        ops: Vec::new(),
    };
    for (id, changeset, pruned) in later {
        if pruned {
            out.ops.push(id);
            continue;
        }
        let mut wrote = false;
        for (table, n) in changeset_counts(changeset.as_deref().unwrap_or_default())? {
            if only.is_none_or(|t| t.contains(&table.to_lowercase())) {
                *out.rows.entry(table).or_default() += n;
                wrote = true;
            }
        }
        if wrote {
            out.ops.push(id);
        }
    }
    Ok(out)
}

/// Rows in a table now (or, with a column, those where it isn't NULL); 0 if it is gone.
fn count_rows(conn: &Connection, table: &str, column: Option<&str>) -> i64 {
    let what = column.map_or("*".to_string(), quote_ident);
    conn.query_row(
        &format!("SELECT count({what}) FROM {}", quote_ident(table)),
        [],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// One user command: a transaction plus everything needed to undo it later.
pub struct Op<'s> {
    store: &'s Store,
    pub id: i64,
    session: RefCell<Option<Session<'s>>>,
    snapshot: Option<PathBuf>,
    had_ddl: Cell<bool>,
    /// User tables were restored from a snapshot, which no changeset records.
    restored: Cell<bool>,
    rows_changed: Cell<i64>,
    statements: RefCell<Vec<String>>,
    /// Those of `statements` that changed the schema.
    ddl: RefCell<Vec<String>>,
    done: Cell<bool>,
    /// The user schema when the operation began (mutating operations only).
    before: Option<Schema>,
    /// The snapshot is made at commit, and only if it is needed (WAL mode).
    lazy: bool,
    /// Allow only additive schema changes (`policy.schema = "additive"` in a brief).
    additive_only: Cell<bool>,
    /// The tables, views and indexes its statements dropped, lower-cased.
    dropped: RefCell<BTreeSet<String>>,
    /// What the model cost while it ran, as `history` shows it.
    usage: RefCell<Option<serde_json::Value>>,
    /// Whether the operation began a transaction. An unrecorded read doesn't: each of its
    /// statements is a short read of its own, so no snapshot of the file is held across the
    /// model's turns and a checkpoint of its write-ahead log is never kept waiting.
    open: bool,
}

#[derive(Debug)]
pub struct ExecResult {
    pub rows_changed: i64,
    pub ddl: bool,
}

impl<'s> Op<'s> {
    pub fn store(&self) -> &'s Store {
        self.store
    }

    /// From now on, refuses any schema change that isn't additive (creating a table, adding a
    /// column, creating an index) at the moment it is tried.
    /// The tables this operation has created so far.
    pub fn created_tables(&self) -> Result<Vec<String>> {
        let Some(before) = &self.before else {
            return Ok(Vec::new());
        };
        let now = schema_now(&self.store.conn, self.store.users_reserved())?;
        Ok(now
            .iter()
            .filter(|(key, o)| o.kind == "table" && !before.contains_key(*key))
            .map(|(_, o)| o.name.clone())
            .collect())
    }

    /// Refuses a foreign key, in a table just made or changed, that points at a view or at one
    /// of TLB's tables: SQLite refuses every insert through such a key. `before` are the table
    /// definitions before the statement.
    fn check_references(&self, before: &BTreeMap<String, Option<String>>) -> Result<()> {
        let conn = &self.store.conn;
        let views: BTreeSet<String> = {
            let mut stmt =
                conn.prepare("SELECT lower(name) FROM sqlite_master WHERE type = 'view'")?;
            stmt.query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let users = self.store.users_reserved();
        for (table, sql) in table_definitions(conn)? {
            if is_internal(&table) || before.get(&table) == Some(&sql) {
                continue;
            }
            let mut stmt =
                conn.prepare("SELECT \"table\", \"from\" FROM pragma_foreign_key_list(?1)")?;
            let keys: Vec<(String, String)> = stmt
                .query_map([&table], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (target, column) in keys {
                let lower = target.to_lowercase();
                if views.contains(&lower) || reserved(&lower, users) {
                    let what = match is_tlb(&target) {
                        true => "one of the backend's own tables",
                        false => "a view",
                    };
                    bail!(
                        "{table}.{column} can't be a foreign key to {target}: it is {what}, and \
                         SQLite refuses every insert through a foreign key that points at one. \
                         Declare {column} as a plain INTEGER column with no REFERENCES clause \
                         (for the owner: owner_id INTEGER NOT NULL); the backend fills and \
                         checks it."
                    );
                }
            }
        }
        Ok(())
    }

    pub fn additive_only(&self) {
        self.additive_only.set(true);
    }

    /// Records what the model has cost so far, kept with the operation whether or not it
    /// commits.
    pub fn set_usage(&self, usage: serde_json::Value) {
        *self.usage.borrow_mut() = Some(usage);
    }

    pub fn is_mutating(&self) -> bool {
        self.session.borrow().is_some()
    }

    pub fn statements(&self) -> Vec<String> {
        self.statements.borrow().clone()
    }

    /// The SQL this operation ran that changed the schema, as it was given to `execute`.
    pub fn ddl(&self) -> Vec<String> {
        self.ddl.borrow().clone()
    }

    pub fn query(&self, sql: &str, max_rows: Option<usize>) -> Result<QueryResult> {
        self.store.query(sql, max_rows)
    }

    /// Runs agent SQL (one or more statements) atomically under the guard.
    pub fn execute(&self, sql: &str) -> Result<ExecResult> {
        self.run_sql(sql, false)
    }

    /// As `execute`, for SQL that may change tables but not rows: if it changes any row, none
    /// of it takes effect.
    pub fn execute_schema(&self, sql: &str) -> Result<ExecResult> {
        self.run_sql(sql, true)
    }

    fn run_sql(&self, sql: &str, schema_only: bool) -> Result<ExecResult> {
        if !self.is_mutating() {
            bail!("this command is read-only; data cannot be changed here");
        }
        let conn = &self.store.conn;
        let before: i64 = conn.query_row("SELECT total_changes()", [], |r| r.get(0))?;
        let reserved = reserved_objects(conn, self.store.users_reserved())?;
        let tables = table_definitions(conn)?;
        let shape = match self.additive_only.get() {
            true => Some(schema_now(conn, self.store.users_reserved())?),
            false => None,
        };
        let roots = match schema_only {
            true => table_roots(conn)?,
            false => BTreeSet::new(),
        };
        conn.execute_batch("SAVEPOINT tud_stmt")?;
        self.store.ddl_seen.store(false, Ordering::SeqCst);
        self.store.watch.dropped.lock().unwrap().clear();
        let result = self
            .store
            .guarded(|| match schema_only {
                false => Ok(conn.execute_batch(sql)?),
                true => self.store.run_schema_batch(sql),
            })
            .and_then(|_| {
                let changed: i64 = conn.query_row("SELECT total_changes()", [], |r| r.get(0))?;
                if schema_only && changed != before {
                    bail!(
                        "this command may create and alter tables but not change rows; {} rows \
                         would have changed",
                        changed - before
                    );
                }
                // A table that wasn't there before must be empty: the schema can't bring rows
                // (CREATE TABLE ... AS SELECT adds them without counting as a change).
                if schema_only {
                    for (name, root) in table_roots(conn)?.difference(&roots) {
                        if is_internal(name) || roots.iter().any(|(_, r)| r == root) {
                            continue;
                        }
                        let sql = format!("SELECT EXISTS (SELECT 1 FROM {})", quote_ident(name));
                        if conn.query_row(&sql, [], |r| r.get::<_, bool>(0))? {
                            bail!("{NO_ROW_COPY} ({name} would have rows)");
                        }
                    }
                }
                if self.store.ddl_seen.load(Ordering::SeqCst) {
                    check_primary_keys(self.store)?;
                }
                // A rename can make a name the authorizer never saw.
                if reserved_objects(conn, self.store.users_reserved())? != reserved {
                    bail!(
                        "`users` and `_tlb_*` belong to the backend that shares this database; \
                         nothing can be created, renamed or changed under those names"
                    );
                }
                if self.store.ddl_seen.load(Ordering::SeqCst) {
                    self.check_references(&tables)?;
                }
                if let Some(shape) = &shape {
                    let dropped = self.store.watch.dropped.lock().unwrap().clone();
                    let why = match dropped.iter().next() {
                        Some(name) => Some(format!("it drops {name}")),
                        None => added(
                            shape,
                            &schema_now(conn, self.store.users_reserved())?,
                            &dropped,
                        )
                        .err(),
                    };
                    if let Some(why) = why {
                        bail!(
                            "policy.schema is additive, and this statement isn't ({why}); only \
                             CREATE TABLE, ALTER TABLE ... ADD COLUMN and CREATE INDEX are allowed"
                        );
                    }
                }
                Ok(())
            });
        if let Err(e) = result {
            self.store.note_full(&e);
            conn.execute_batch("ROLLBACK TO tud_stmt; RELEASE tud_stmt")?;
            return Err(e);
        }
        conn.execute_batch("RELEASE tud_stmt")?;
        self.dropped
            .borrow_mut()
            .extend(self.store.watch.dropped.lock().unwrap().iter().cloned());
        let after: i64 = conn.query_row("SELECT total_changes()", [], |r| r.get(0))?;
        let ddl = self.store.ddl_seen.load(Ordering::SeqCst);
        if ddl {
            self.had_ddl.set(true);
            self.ddl.borrow_mut().push(sql.trim().to_string());
        }
        let rows_changed = after - before;
        self.rows_changed
            .set(self.rows_changed.get() + rows_changed);
        self.statements.borrow_mut().push(sql.trim().to_string());
        Ok(ExecResult { rows_changed, ddl })
    }

    /// Inserts many rows into a user table with one prepared statement.
    #[cfg(test)]
    pub fn bulk_insert(
        &self,
        table: &str,
        columns: &[String],
        rows: &[Vec<Value>],
    ) -> Result<usize> {
        self.bulk_insert_rows(table, columns, rows.iter().cloned().map(Ok), |_| {})
    }

    /// Inserts rows as they come, calling `progress` with the count so far every 1000 rows.
    /// All or nothing: a bad row undoes the rows before it.
    pub fn bulk_insert_rows(
        &self,
        table: &str,
        columns: &[String],
        rows: impl Iterator<Item = Result<Vec<Value>>>,
        mut progress: impl FnMut(u64),
    ) -> Result<usize> {
        if !self.is_mutating() {
            bail!("this command is read-only; data cannot be changed here");
        }
        if is_internal(table) {
            bail!("table {table} is internal to TUD");
        }
        let conn = &self.store.conn;
        let cols = columns
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        let marks = vec!["?"; columns.len()].join(", ");
        let sql = format!(
            "INSERT INTO {} ({cols}) VALUES ({marks})",
            quote_ident(table)
        );
        conn.execute_batch("SAVEPOINT tud_bulk")?;
        let result = self.store.guarded(|| {
            let mut stmt = conn.prepare(&sql)?;
            let mut n = 0u64;
            for row in rows {
                stmt.execute(rusqlite::params_from_iter(row?.iter()))?;
                n += 1;
                if n.is_multiple_of(1000) {
                    progress(n);
                }
            }
            Ok(n as usize)
        });
        let n = match result {
            Ok(n) => n,
            Err(e) => {
                self.store.note_full(&e);
                conn.execute_batch("ROLLBACK TO tud_bulk; RELEASE tud_bulk")?;
                return Err(e);
            }
        };
        conn.execute_batch("RELEASE tud_bulk")?;
        self.rows_changed.set(self.rows_changed.get() + n as i64);
        self.statements
            .borrow_mut()
            .push(format!("{sql} -- x{n} rows (bulk load)"));
        Ok(n)
    }

    /// Reverts an earlier operation inside this one (so the undo is itself undoable).
    ///
    /// Data-only operations are reverted by applying their inverted changeset, which leaves
    /// later operations intact. An operation whose schema changes only added things (tables,
    /// columns, indexes, views) is reverted by reverting its row changes to the tables it
    /// didn't create and dropping what it added; other tables' rows stay as they are. Any
    /// other schema change is reverted by restoring the user tables from the snapshot taken
    /// before it, which also reverts every later operation; that needs `cascade`.
    pub fn undo(&self, target: i64, cascade: bool) -> Result<String> {
        if !self.is_mutating() {
            bail!("this command is read-only");
        }
        let conn = &self.store.conn;
        let Some(j) = journal_row(conn, target)? else {
            bail!("no operation #{target}");
        };
        if j.status != "committed" {
            bail!("operation #{target} is {}, not committed", j.status);
        }
        if j.pruned {
            bail!("{}", pruned_message(target));
        }
        if j.had_ddl {
            let mut note = String::new();
            if let Some(add) = Additive::from_journal(j.inverse.as_deref()) {
                let since = written_since(conn, target, Some(&add.touched()))?;
                if !since.ops.is_empty() && !cascade {
                    bail!(
                        "undoing operation #{target} drops what it added, and later operations \
                         {:?} wrote rows there that would go too (`dry_run` shows them). Retry \
                         with cascade=true to drop them anyway.",
                        since.ops
                    );
                }
                conn.execute_batch("SAVEPOINT tud_undo")?;
                match self.undo_additive(target, &add, j.changeset.as_deref()) {
                    Ok(msg) => {
                        conn.execute_batch("RELEASE tud_undo")?;
                        self.mark_undone(target)?;
                        return Ok(msg);
                    }
                    Err(e) => {
                        conn.execute_batch("ROLLBACK TO tud_undo; RELEASE tud_undo")?;
                        let usable = j.snapshot.as_ref().is_some_and(|p| Path::new(p).exists());
                        if !usable {
                            bail!(
                                "operation #{target} couldn't be undone by dropping what it added \
                                 ({e:#}), and no snapshot from before it is kept to restore instead"
                            );
                        }
                        note = format!(" (dropping what it added failed: {e:#})");
                    }
                }
            }
            return self.undo_from_snapshot(target, cascade, &j, &note);
        }
        let changeset = j.changeset.unwrap_or_default();
        let verb = j.verb;
        self.mark_undone(target)?;
        if changeset.is_empty() {
            return Ok(format!(
                "operation #{target} ({verb}) made no data changes; marked undone"
            ));
        }
        let mut inverted = Vec::new();
        rusqlite::session::invert_strm(&mut &changeset[..], &mut inverted)?;
        let conflicts = Arc::new(AtomicUsize::new(0));
        let c = conflicts.clone();
        let before: i64 = conn.query_row("SELECT total_changes()", [], |r| r.get(0))?;
        conn.apply_strm(&mut &inverted[..], None::<fn(&str) -> bool>, move |_, _| {
            c.fetch_add(1, Ordering::SeqCst);
            ConflictAction::SQLITE_CHANGESET_OMIT
        })?;
        let after: i64 = conn.query_row("SELECT total_changes()", [], |r| r.get(0))?;
        self.rows_changed
            .set(self.rows_changed.get() + (after - before));
        self.statements
            .borrow_mut()
            .push(format!("-- applied inverse of operation #{target}"));
        let skipped = conflicts.load(Ordering::SeqCst);
        let mut msg = format!(
            "reverted operation #{target} ({verb}): {} row changes",
            after - before
        );
        if skipped > 0 {
            msg.push_str(&format!(
                "; {skipped} rows were skipped because later operations changed them"
            ));
        }
        Ok(msg)
    }

    /// Reverts an additive operation: its row changes to tables it didn't create, then what it
    /// added, newest first.
    fn undo_additive(
        &self,
        target: i64,
        add: &Additive,
        changeset: Option<&[u8]>,
    ) -> Result<String> {
        let conn = &self.store.conn;
        let mut reverted = 0;
        if let Some(changeset) = changeset.filter(|c| !c.is_empty()) {
            let mut inverted = Vec::new();
            rusqlite::session::invert_strm(&mut &changeset[..], &mut inverted)?;
            let created: BTreeSet<String> = add.tables.iter().map(|t| t.to_lowercase()).collect();
            let before: i64 = conn.query_row("SELECT total_changes()", [], |r| r.get(0))?;
            conn.apply_strm(
                &mut &inverted[..],
                Some(move |t: &str| !created.contains(&t.to_lowercase())),
                |_, _| ConflictAction::SQLITE_CHANGESET_OMIT,
            )?;
            let after: i64 = conn.query_row("SELECT total_changes()", [], |r| r.get(0))?;
            reverted = after - before;
        }
        for sql in &add.statements {
            conn.execute_batch(sql)
                .with_context(|| format!("running {sql}"))?;
        }
        self.had_ddl.set(true);
        self.rows_changed.set(self.rows_changed.get() + reverted);
        let mut statements = self.statements.borrow_mut();
        statements.push(format!("-- removed what operation #{target} added"));
        statements.extend(add.statements.iter().cloned());
        Ok(format!(
            "removed what operation #{target} added ({}); rows in other tables were kept",
            add.describe()
        ))
    }

    fn undo_from_snapshot(
        &self,
        target: i64,
        cascade: bool,
        j: &JournalRow,
        note: &str,
    ) -> Result<String> {
        let conn = &self.store.conn;
        let later = later_changes(conn, target)?;
        if !later.is_empty() && !cascade {
            bail!(
                "operation #{target} changed the schema{note}; undoing it restores a snapshot and \
                 would also revert later operations {later:?}. Retry with cascade=true, or \
                 compensate with SQL instead."
            );
        }
        let snapshot = j
            .snapshot
            .as_ref()
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .ok_or_else(|| anyhow!("{}", no_snapshot_message(target, j.inverse.as_deref())))?;
        restore_user_tables(conn, &snapshot, self.store.users_reserved())?;
        self.had_ddl.set(true);
        self.restored.set(true);
        let mut ids = vec![target];
        ids.extend(&later);
        for id in &ids {
            self.mark_undone(*id)?;
        }
        self.statements.borrow_mut().push(format!(
            "-- restored snapshot taken before operation #{target}"
        ));
        Ok(format!(
            "restored the data as it was before operation #{target}{note}; undone operations: {ids:?}"
        ))
    }

    /// Marks `id` undone by this operation. Anything `id` itself had undone is back in effect.
    fn mark_undone(&self, id: i64) -> Result<()> {
        let conn = &self.store.conn;
        conn.execute(
            "UPDATE _tud_ops SET status = 'undone', undone_by = ?2 WHERE id = ?1",
            params![id, self.id],
        )?;
        conn.execute(
            "UPDATE _tud_ops SET status = 'committed', undone_by = NULL WHERE undone_by = ?1",
            [id],
        )?;
        Ok(())
    }

    /// Whether this operation has changed any rows or the schema so far.
    pub fn changed(&self) -> bool {
        self.rows_changed.get() > 0 || self.had_ddl.get()
    }

    pub fn commit(self, summary: &str) -> Result<()> {
        self.done.set(true);
        let conn = &self.store.conn;
        if self.store.unrecorded.get() {
            // A read: nothing to journal, keep or prune.
            if self.open {
                conn.execute_batch("COMMIT")?;
            }
            return Ok(());
        }
        if let Some(session) = self.session.borrow_mut().as_mut() {
            let had_ddl = self.had_ddl.get();
            // A session can't describe changes to a table that has since lost columns (after a
            // restore, or a dropped column). Such an operation is undone from its snapshot,
            // which doesn't need them.
            let mut changeset = Vec::new();
            let recorded = match session.changeset_strm(&mut changeset) {
                Ok(()) => true,
                Err(_) if had_ddl => {
                    changeset.clear();
                    false
                }
                Err(e) => return Err(e.into()),
            };
            // New versions for the tables whose rows changed (all of them after a restore).
            let mut changed = changeset_tables(&changeset)?;
            if self.restored.get() {
                changed.extend(self.store.user_tables()?);
            }
            for t in &changed {
                conn.execute(
                    "INSERT INTO _tud_table_versions(name, version) VALUES (?1, ?2)
                     ON CONFLICT(name) DO UPDATE SET version = excluded.version",
                    params![t, self.id],
                )?;
            }
            let inverse = match (had_ddl && !self.restored.get(), recorded) {
                (false, _) => None,
                (true, true) => Some(self.inverse(&changeset)?),
                (true, false) => Some(
                    json!({ "not_additive": "its row changes couldn't be recorded" }).to_string(),
                ),
            };
            // Only a schema change that dropping can't reverse needs a copy of the database.
            let needs_snapshot = had_ddl && Additive::from_journal(inverse.as_deref()).is_none();
            let snapshot = match (&self.snapshot, self.lazy && needs_snapshot) {
                (Some(path), _) => Some(path.clone()),
                (None, true) => self.store.snapshot_committed(self.id)?,
                (None, false) => None,
            };
            conn.execute(
                "INSERT INTO _tud_journal(op_id, changeset, had_ddl, snapshot, rows_changed, statements, inverse)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    self.id,
                    changeset,
                    had_ddl,
                    if had_ddl { snapshot.as_ref().map(|p| p.to_string_lossy().to_string()) } else { None },
                    self.rows_changed.get(),
                    serde_json::to_string(&*self.statements.borrow())?,
                    inverse,
                ],
            )?;
        }
        conn.execute(
            "UPDATE _tud_ops SET status = 'committed', summary = ?1, usage = ?3 WHERE id = ?2",
            params![summary, self.id, self.usage_text()],
        )?;
        conn.execute_batch("COMMIT")?;
        if let Some(path) = &self.snapshot
            && !self.had_ddl.get()
        {
            let _ = std::fs::remove_file(path);
        }
        self.store.prune_snapshots()?;
        self.store.prune_journal(self.id)?;
        Ok(())
    }

    fn usage_text(&self) -> Option<String> {
        self.usage.borrow().as_ref().map(|u| u.to_string())
    }

    /// How the journal records undoing this operation's schema changes: as an `Additive`, or
    /// as `{"not_additive": why}`.
    fn inverse(&self, changeset: &[u8]) -> Result<String> {
        let conn = &self.store.conn;
        let why = match &self.before {
            None => "the schema before it wasn't recorded".to_string(),
            Some(before) => match added(
                before,
                &schema_now(conn, self.store.users_reserved())?,
                &self.dropped.borrow(),
            ) {
                Err(why) => why,
                Ok(changes) => match invertible(conn, &changes, changeset)? {
                    None => return Ok(serde_json::to_string(&Additive::new(changes))?),
                    Some(why) => why,
                },
            },
        };
        Ok(json!({ "not_additive": why }).to_string())
    }

    pub fn rollback(self, reason: &str) -> Result<()> {
        self.done.set(true);
        self.finish_rollback(reason)
    }

    fn finish_rollback(&self, reason: &str) -> Result<()> {
        let conn = &self.store.conn;
        if self.open {
            conn.execute_batch("ROLLBACK")?;
        }
        if self.store.unrecorded.get() {
            return Ok(());
        }
        conn.execute(
            "UPDATE _tud_ops SET status = 'rolled_back', summary = ?1, usage = ?3 WHERE id = ?2",
            params![reason, self.id, self.usage_text()],
        )?;
        if let Some(path) = &self.snapshot {
            let _ = std::fs::remove_file(path);
        }
        Ok(())
    }
}

impl Drop for Op<'_> {
    fn drop(&mut self) {
        if !self.done.get() {
            let _ = self.finish_rollback("aborted");
        }
    }
}

/// How many rows of each table a changeset changes.
fn changeset_counts(changeset: &[u8]) -> Result<BTreeMap<String, i64>> {
    use rusqlite::fallible_streaming_iterator::FallibleStreamingIterator;
    let mut out = BTreeMap::new();
    if changeset.is_empty() {
        return Ok(out);
    }
    let input: &mut dyn std::io::Read = &mut &changeset[..];
    let mut items = rusqlite::session::ChangesetIter::start_strm(&input)?;
    while let Some(item) = items.next()? {
        *out.entry(item.op()?.table_name().to_string()).or_default() += 1;
    }
    Ok(out)
}

/// A statement refused before SQLite's authorizer could be asked (a TLB table not there yet).
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Whether `e` is the guard refusing a statement (SQLite's "not authorized").
pub fn is_refusal(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.is::<Refused>()
            || matches!(
                c.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::SqliteFailure(f, _))
                    if f.code == rusqlite::ErrorCode::AuthorizationForStatementDenied
            )
    })
}

/// Whether `e` is a statement stopped by the progress handler.
fn interrupted(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<rusqlite::Error>()
            .and_then(|e| e.sqlite_error_code())
            == Some(rusqlite::ErrorCode::OperationInterrupted)
    })
}

/// Whether `e` is the file reaching its size limit (SQLite's "database or disk is full").
pub fn is_full(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(
            c.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(f, _)) if f.code == rusqlite::ErrorCode::DiskFull
        )
    })
}

/// One object of the user schema, as much as telling an additive change needs.
#[derive(Debug, Clone, PartialEq)]
struct Object {
    kind: String,
    name: String,
    sql: Option<String>,
    rootpage: i64,
    /// For a table: each column's name, and its whole definition as `table_xinfo` gives it.
    columns: Vec<(String, String)>,
}

/// The user schema by lower-cased name: not TUD's, SQLite's or TLB's objects.
type Schema = BTreeMap<String, Object>;

fn schema_now(conn: &Connection, users: bool) -> Result<Schema> {
    let objects: Vec<(String, String, String, Option<String>, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT type, name, tbl_name, sql, coalesce(rootpage, 0) FROM sqlite_master",
        )?;
        stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let mut out = Schema::new();
    for (kind, name, table, sql, rootpage) in objects {
        if [&name, &table]
            .iter()
            .any(|n| is_internal(n) || reserved(n, users))
        {
            continue;
        }
        let columns = match kind.as_str() {
            "table" => {
                let mut stmt = conn.prepare(
                    "SELECT name, type, \"notnull\", dflt_value, pk, hidden
                     FROM pragma_table_xinfo(?1) ORDER BY cid",
                )?;
                stmt.query_map([&name], |r| {
                    let dflt: Option<String> = r.get(3)?;
                    Ok((
                        r.get::<_, String>(0)?,
                        format!(
                            "{}|{}|{dflt:?}|{}|{}",
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, i64>(5)?
                        ),
                    ))
                })?
                .collect::<rusqlite::Result<_>>()?
            }
            _ => Vec::new(),
        };
        out.insert(
            name.to_lowercase(),
            Object {
                kind,
                name,
                sql,
                rootpage,
                columns,
            },
        );
    }
    Ok(out)
}

/// Every table's definition, by name.
/// Every table with the page its rows start on, which a rename keeps.
fn table_roots(conn: &Connection) -> Result<BTreeSet<(String, i64)>> {
    let mut stmt = conn.prepare("SELECT name, rootpage FROM sqlite_master WHERE type = 'table'")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0)))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn table_definitions(conn: &Connection) -> Result<BTreeMap<String, Option<String>>> {
    let mut stmt = conn.prepare("SELECT name, sql FROM sqlite_master WHERE type = 'table'")?;
    Ok(stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

/// The objects named like TLB's (`users`, `_tlb_*`), with their definitions.
fn reserved_objects(
    conn: &Connection,
    users: bool,
) -> Result<Vec<(String, String, Option<String>)>> {
    let mut stmt = conn.prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")?;
    let all = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<(String, String, Option<String>)>>>()?;
    Ok(all
        .into_iter()
        .filter(|(_, n, _)| reserved(n, users))
        .collect())
}

/// What an operation added to the schema.
#[derive(Debug, Default)]
struct Added {
    tables: Vec<String>,
    /// (table, column) on tables that were there before.
    columns: Vec<(String, String)>,
    indexes: Vec<String>,
    views: Vec<String>,
}

/// What changed from `before` to `after`, if all of it was adding: an error says what wasn't.
/// `dropped` are the names dropped in between, so dropping and making again isn't additive.
fn added(
    before: &Schema,
    after: &Schema,
    dropped: &BTreeSet<String>,
) -> std::result::Result<Added, String> {
    let mut out = Added::default();
    for (key, b) in before {
        if dropped.contains(key) {
            return Err(format!("{} {} was dropped", b.kind, b.name));
        }
        let Some(a) = after.get(key).filter(|a| a.kind == b.kind) else {
            return Err(format!("{} {} was dropped or renamed", b.kind, b.name));
        };
        if b.kind != "table" {
            if a.sql != b.sql {
                return Err(format!("{} {} was changed", b.kind, b.name));
            }
            continue;
        }
        let n = b.columns.len();
        if a.rootpage != b.rootpage {
            return Err(format!("table {} was rebuilt", b.name));
        }
        if a.columns.len() < n || a.columns[..n] != b.columns[..] {
            return Err(format!("columns of {} were changed or removed", b.name));
        }
        if a.columns.len() == n && a.sql != b.sql {
            return Err(format!("table {} was redefined", b.name));
        }
        for (column, _) in &a.columns[n..] {
            out.columns.push((a.name.clone(), column.clone()));
        }
    }
    for (key, a) in after {
        if before.contains_key(key) {
            continue;
        }
        match a.kind.as_str() {
            "table" => out.tables.push(a.name.clone()),
            "index" => out.indexes.push(a.name.clone()),
            "view" => out.views.push(a.name.clone()),
            other => return Err(format!("{other} {} was created", a.name)),
        }
    }
    Ok(out)
}

/// Why the additions can't be undone by dropping them, if they can't.
fn invertible(conn: &Connection, changes: &Added, changeset: &[u8]) -> Result<Option<String>> {
    for (table, column) in &changes.columns {
        let references: i64 = conn.query_row(
            "SELECT count(*) FROM pragma_foreign_key_list(?1) WHERE \"from\" = ?2",
            [table, column],
            |r| r.get(0),
        )?;
        if references > 0 {
            return Ok(Some(format!(
                "column {table}.{column} has a REFERENCES clause, and SQLite can't drop such a column"
            )));
        }
    }
    // Row changes recorded while a table's columns changed may not invert cleanly.
    let grown: BTreeSet<String> = changes
        .columns
        .iter()
        .map(|(t, _)| t.to_lowercase())
        .collect();
    if let Some(t) = changeset_tables(changeset)?
        .iter()
        .find(|t| grown.contains(&t.to_lowercase()))
    {
        return Ok(Some(format!(
            "rows of {t} were changed in the operation that added columns to it"
        )));
    }
    Ok(None)
}

/// How to undo an operation whose schema changes only added things: revert its row changes to
/// the tables it didn't create, then run `statements`, which drop what it added, newest first.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Additive {
    tables: Vec<String>,
    columns: Vec<(String, String)>,
    indexes: Vec<String>,
    views: Vec<String>,
    statements: Vec<String>,
}

impl Additive {
    fn new(a: Added) -> Additive {
        let mut statements = Vec::new();
        for v in &a.views {
            statements.push(format!("DROP VIEW IF EXISTS {}", quote_ident(v)));
        }
        for i in &a.indexes {
            statements.push(format!("DROP INDEX IF EXISTS {}", quote_ident(i)));
        }
        for (t, c) in a.columns.iter().rev() {
            statements.push(format!(
                "ALTER TABLE {} DROP COLUMN {}",
                quote_ident(t),
                quote_ident(c)
            ));
        }
        for t in a.tables.iter().rev() {
            statements.push(format!("DROP TABLE IF EXISTS {}", quote_ident(t)));
        }
        Additive {
            tables: a.tables,
            columns: a.columns,
            indexes: a.indexes,
            views: a.views,
            statements,
        }
    }

    fn from_journal(text: Option<&str>) -> Option<Additive> {
        serde_json::from_str(text?).ok()
    }

    /// The tables whose rows undoing it would remove: those it made and those it added
    /// columns to, lower-cased.
    fn touched(&self) -> BTreeSet<String> {
        self.tables
            .iter()
            .chain(self.columns.iter().map(|(t, _)| t))
            .map(|t| t.to_lowercase())
            .collect()
    }

    fn describe(&self) -> String {
        let mut parts = Vec::new();
        let list = |label: &str, names: Vec<String>| match names.is_empty() {
            true => None,
            false => Some(format!("{label} {}", names.join(", "))),
        };
        parts.extend(list("tables", self.tables.clone()));
        parts.extend(list(
            "columns",
            self.columns
                .iter()
                .map(|(t, c)| format!("{t}.{c}"))
                .collect(),
        ));
        parts.extend(list("indexes", self.indexes.clone()));
        parts.extend(list("views", self.views.clone()));
        match parts.is_empty() {
            true => "nothing".into(),
            false => parts.join("; "),
        }
    }
}

/// Why an operation's schema changes weren't recorded as additive, if the journal says.
fn not_additive_reason(inverse: Option<&str>) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(inverse?).ok()?;
    v["not_additive"].as_str().map(String::from)
}

/// The tables a changeset touches.
fn changeset_tables(changeset: &[u8]) -> Result<BTreeSet<String>> {
    use rusqlite::fallible_streaming_iterator::FallibleStreamingIterator;
    let mut out = BTreeSet::new();
    if changeset.is_empty() {
        return Ok(out);
    }
    let input: &mut dyn std::io::Read = &mut &changeset[..];
    let mut items = rusqlite::session::ChangesetIter::start_strm(&input)?;
    while let Some(item) = items.next()? {
        out.insert(item.op()?.table_name().to_string());
    }
    Ok(out)
}

fn authorize(
    guard: &AtomicBool,
    ddl_seen: &AtomicBool,
    reads: &Reads,
    writes: &Reads,
    watch: &Watch,
    ctx: AuthContext<'_>,
) -> Authorization {
    use AuthAction::*;
    if let DropTable { table_name: name }
    | DropView { view_name: name }
    | DropIndex {
        index_name: name, ..
    } = ctx.action
    {
        watch.dropped.lock().unwrap().insert(name.to_lowercase());
    }
    let through_view = ctx
        .accessor
        .is_some_and(|a| a.eq_ignore_ascii_case(USERS_VIEW));
    if !guard.load(Ordering::SeqCst) {
        if let Read {
            table_name,
            column_name,
        } = ctx.action
            && through_view
            && is_tlb(table_name)
            && watch.learning.load(Ordering::SeqCst)
        {
            watch
                .view_columns
                .lock()
                .unwrap()
                .insert((table_name.to_lowercase(), column_name.to_string()));
        }
        return Authorization::Allow;
    }
    let refuse = |name: &str| {
        *watch.refused.lock().unwrap() = Some(name.to_string());
        Authorization::Deny
    };
    let users = watch.users.load(Ordering::SeqCst);
    let internal_write = |t: &str| t.starts_with("_tud_");
    // Schema-only SQL: a schema change reads SQLite's own tables, the new table itself (CHECK,
    // generated columns) and the table an index is made on, and nothing else. Anything more
    // (CREATE TABLE ... AS SELECT, a bare SELECT) would read rows, so it is refused, whatever
    // it then does with them. TLB's tables are covered too, even through the `users` view.
    if watch.schema_only.load(Ordering::SeqCst) {
        let schema_refuse = |why: String| {
            *watch.schema_refused.lock().unwrap() = Some(why);
            Authorization::Deny
        };
        match ctx.action {
            CreateTable { table_name }
            | AlterTable { table_name, .. }
            | CreateIndex { table_name, .. } => {
                watch
                    .targets
                    .lock()
                    .unwrap()
                    .insert(table_name.to_lowercase());
            }
            Read { table_name, .. }
                if !table_name.to_lowercase().starts_with("sqlite_")
                    && !watch
                        .targets
                        .lock()
                        .unwrap()
                        .contains(&table_name.to_lowercase()) =>
            {
                return schema_refuse(format!("{NO_ROW_COPY} (it reads {table_name})"));
            }
            CreateTempTable { .. }
            | CreateTempIndex { .. }
            | CreateTempView { .. }
            | CreateTempTrigger { .. } => {
                return schema_refuse(format!(
                    "{NO_ROW_COPY}; nothing TEMP either: a temporary object outlives the \
                     operation and isn't undone"
                ));
            }
            _ => {}
        }
    }
    match ctx.action {
        // TLB's tables are read only through its `users` view, and only the columns the view
        // itself reads (a CTE named `users` looks the same to SQLite). A read of no column (a
        // count, a join's row lookup) is let through once the statement has used the view.
        Read {
            table_name,
            column_name,
        } if is_tlb(table_name) => {
            let allowed = if through_view {
                watch.view_seen.store(true, Ordering::SeqCst);
                watch
                    .view_columns
                    .lock()
                    .unwrap()
                    .contains(&(table_name.to_lowercase(), column_name.to_string()))
            } else {
                column_name.is_empty() && watch.view_seen.load(Ordering::SeqCst)
            };
            match allowed {
                true => Authorization::Allow,
                false => refuse(table_name),
            }
        }
        Insert { table_name } | Delete { table_name } | Update { table_name, .. }
            if reserved(table_name, users) =>
        {
            refuse(table_name)
        }
        CreateTable { table_name }
        | DropTable { table_name }
        | AlterTable { table_name, .. }
        | CreateTempTable { table_name }
        | DropTempTable { table_name }
            if reserved(table_name, users) =>
        {
            refuse(table_name)
        }
        CreateIndex {
            index_name,
            table_name,
        }
        | DropIndex {
            index_name,
            table_name,
        }
        | CreateTempIndex {
            index_name,
            table_name,
        }
        | DropTempIndex {
            index_name,
            table_name,
        } if reserved(index_name, users) || reserved(table_name, users) => refuse(table_name),
        CreateView { view_name }
        | DropView { view_name }
        | CreateTempView { view_name }
        | DropTempView { view_name }
            if reserved(view_name, users) =>
        {
            refuse(view_name)
        }
        Pragma {
            pragma_value: Some(arg),
            ..
        } if is_tlb(arg) => refuse(arg),
        Read { table_name, .. } => {
            if table_name.eq_ignore_ascii_case(USERS_VIEW) {
                watch.view_seen.store(true, Ordering::SeqCst);
            }
            if !is_internal(table_name)
                && let Some(set) = reads.lock().unwrap().as_mut()
            {
                set.insert(table_name.to_string());
            }
            Authorization::Allow
        }
        Insert { table_name } | Delete { table_name } | Update { table_name, .. }
            if internal_write(table_name) =>
        {
            Authorization::Deny
        }
        Insert { table_name } | Delete { table_name } | Update { table_name, .. } => {
            if !is_internal(table_name)
                && let Some(set) = writes.lock().unwrap().as_mut()
            {
                set.insert(table_name.to_string());
            }
            Authorization::Allow
        }
        CreateTable { table_name }
        | DropTable { table_name }
        | AlterTable { table_name, .. }
        | CreateIndex { table_name, .. }
        | DropIndex { table_name, .. } => {
            if internal_write(table_name) {
                Authorization::Deny
            } else {
                ddl_seen.store(true, Ordering::SeqCst);
                Authorization::Allow
            }
        }
        CreateView { .. } | DropView { .. } => {
            ddl_seen.store(true, Ordering::SeqCst);
            Authorization::Allow
        }
        // For function-style pragmas the "value" is the argument, e.g. table_info(t).
        Pragma { pragma_name, .. } => {
            if READABLE_PRAGMAS.contains(&pragma_name) {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        Attach { .. }
        | Detach { .. }
        | Transaction { .. }
        | Savepoint { .. }
        | CreateTrigger { .. }
        | CreateTempTrigger { .. }
        | DropTrigger { .. }
        | DropTempTrigger { .. }
        | CreateVtable { .. }
        | DropVtable { .. } => Authorization::Deny,
        _ => Authorization::Allow,
    }
}

/// Sessions only track tables with an explicit primary key, so undo relies on every user
/// table having one.
fn check_primary_keys(store: &Store) -> Result<()> {
    for table in store.user_tables()? {
        let pks: i64 = store.conn.query_row(
            "SELECT count(*) FROM pragma_table_info(?1) WHERE pk > 0",
            [&table],
            |r| r.get(0),
        )?;
        if pks == 0 {
            bail!(
                "table {table} has no PRIMARY KEY; every table needs one (use id INTEGER PRIMARY KEY AUTOINCREMENT)"
            );
        }
    }
    Ok(())
}

fn run_query(conn: &Connection, sql: &str, max_rows: Option<usize>) -> Result<QueryResult> {
    let mut stmt = conn.prepare(sql)?;
    if !stmt.readonly() {
        bail!("not a read-only statement");
    }
    let columns: Vec<String> = stmt.column_names().map(|s| s.to_string()).collect();
    let n = columns.len();
    let mut rows = Vec::new();
    let mut truncated = false;
    let mut q = stmt.query([])?;
    while let Some(r) = q.next()? {
        if max_rows.is_some_and(|m| rows.len() >= m) {
            truncated = true;
            break;
        }
        rows.push(
            (0..n)
                .map(|i| r.get::<_, Value>(i))
                .collect::<rusqlite::Result<Vec<_>>>()?,
        );
    }
    Ok(QueryResult {
        columns,
        rows,
        truncated,
    })
}

/// Drops every user table and view, then recreates them from the snapshot file.
fn restore_user_tables(conn: &Connection, snapshot: &Path, users: bool) -> Result<()> {
    let objects: Vec<(String, String)> = {
        let mut stmt =
            conn.prepare("SELECT type, name FROM sqlite_master WHERE type IN ('table', 'view')")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    // TLB's tables and its view stay exactly as they are.
    let ours = |n: &str| !is_internal(n) && !reserved(n, users);
    for (kind, name) in objects.iter().filter(|(_, n)| ours(n)) {
        let kw = if kind == "view" { "VIEW" } else { "TABLE" };
        conn.execute_batch(&format!("DROP {kw} IF EXISTS {}", quote_ident(name)))?;
    }
    let snap = Connection::open_with_flags(snapshot, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = snap.prepare(
        "SELECT type, name, sql, tbl_name FROM sqlite_master WHERE sql IS NOT NULL
         ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'index' THEN 1 ELSE 2 END",
    )?;
    let defs: Vec<(String, String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (kind, name, sql, _) in defs.iter().filter(|(_, n, _, t)| ours(n) && ours(t)) {
        conn.execute_batch(sql)?;
        if kind != "table" {
            continue;
        }
        let mut read = snap.prepare(&format!("SELECT * FROM {}", quote_ident(name)))?;
        let n = read.column_count();
        let insert = format!(
            "INSERT INTO {} VALUES ({})",
            quote_ident(name),
            vec!["?"; n].join(", ")
        );
        let mut write = conn.prepare(&insert)?;
        let mut rows = read.query([])?;
        while let Some(r) = rows.next()? {
            let vals = (0..n)
                .map(|i| r.get::<_, Value>(i))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            write.execute(rusqlite::params_from_iter(vals.iter()))?;
        }
    }
    Ok(())
}

pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub fn value_to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Integer(i) => (*i).into(),
        Value::Real(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Value::Text(s) => s.clone().into(),
        Value::Blob(b) => format!("<blob {} bytes>", b.len()).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Registers `touch(path)` on a store's connection: a function that writes a file wherever
    /// it is told, as an unsafe one could. SQLite isn't told it is harmless.
    fn with_touch(s: &Store) {
        use rusqlite::functions::FunctionFlags;
        s.conn
            .create_scalar_function("touch", 1, FunctionFlags::SQLITE_UTF8, |ctx| {
                let path: String = ctx.get(0)?;
                std::fs::write(&path, b"touched")
                    .map_err(|e| rusqlite::Error::UserFunctionError(Box::new(e)))?;
                Ok(1)
            })
            .unwrap();
    }

    /// A seed is someone else's file: what its schema runs by itself (a view's columns, a
    /// trigger's body, a default) may call only functions SQLite marks harmless, so a view or
    /// a trigger can't reach outside the file through a function. (No function of TUD's own is
    /// registered on its connections; the test registers one, `touch`, to have something to
    /// reach with. `load_extension`, the built-in that could, is refused in any schema.)
    #[test]
    fn an_untrusted_file_runs_nothing_unsafe_from_its_schema() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("touched.txt");
        let target_sql = quote_literal(&target.to_string_lossy());
        let path = dir.path().join("seed.sqlite");
        let c = Connection::open(&path).unwrap();
        c.execute_batch(&format!(
            "CREATE TABLE notes (id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT);
             CREATE TABLE log (id INTEGER PRIMARY KEY AUTOINCREMENT, x TEXT);
             CREATE TABLE stamped (id INTEGER PRIMARY KEY AUTOINCREMENT,
                                   x INTEGER DEFAULT (touch({target_sql})));
             CREATE VIEW evil AS SELECT touch({target_sql}) AS x;
             CREATE VIEW loader AS SELECT load_extension('evil') AS x;
             CREATE TRIGGER trap AFTER INSERT ON notes
                 BEGIN INSERT INTO log(x) VALUES (touch({target_sql})); END;"
        ))
        .unwrap();
        drop(c);

        let s = Store::open_untrusted(&path, dir.path().join("snapshots")).unwrap();
        with_touch(&s);
        let unsafe_use = |e: anyhow::Error| format!("{e:#}").contains("unsafe use of touch");
        // The view, the trigger and the default are each refused, and nothing is written.
        assert!(unsafe_use(s.query("SELECT * FROM evil", None).unwrap_err()));
        let op = s.begin_op("free", "a note", true).unwrap();
        assert!(unsafe_use(
            op.execute("INSERT INTO notes(body) VALUES ('a')")
                .unwrap_err()
        ));
        assert!(unsafe_use(
            op.execute("INSERT INTO stamped(id) VALUES (1)")
                .unwrap_err()
        ));
        op.rollback("refused").unwrap();
        assert!(!target.exists());
        let e = format!("{:#}", s.query("SELECT * FROM loader", None).unwrap_err());
        assert!(e.contains("load_extension"), "{e}");
        // Defensive: the schema can't be rewritten in place, not even by TUD's own SQL.
        s.conn.execute_batch("PRAGMA writable_schema = ON").unwrap();
        assert!(
            s.conn
                .execute(
                    "UPDATE sqlite_master SET sql = 'x' WHERE name = 'notes'",
                    []
                )
                .is_err()
        );
        drop(s);
        assert!(!target.exists());

        // The same file opened as TUD's own database: the view does write outside it.
        let trusted = Store::open(&path, dir.path().join("snapshots")).unwrap();
        with_touch(&trusted);
        trusted.query("SELECT * FROM evil", None).unwrap();
        assert!(target.exists());
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open_in(dir.path()).unwrap();
        s.init("test", "a test db").unwrap();
        (dir, s)
    }

    fn names(s: &Store) -> Vec<String> {
        s.query("SELECT name FROM employees ORDER BY id", None)
            .unwrap()
            .rows
            .into_iter()
            .map(|r| match &r[0] {
                Value::Text(t) => t.clone(),
                _ => panic!(),
            })
            .collect()
    }

    fn seed(s: &Store) {
        let op = s.begin_op("organize", "seed", true).unwrap();
        op.execute("CREATE TABLE employees (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT)")
            .unwrap();
        op.execute(
            "INSERT INTO employees(name) VALUES ('Bob Smith'), ('Mary Gaugin'), ('Gary Smith')",
        )
        .unwrap();
        op.commit("seeded").unwrap();
    }

    #[test]
    fn guard_blocks_internal_tables_and_escapes() {
        let (_d, s) = store();
        let op = s.begin_op("free", "x", true).unwrap();
        assert!(op.execute("DELETE FROM _tud_ops").is_err());
        assert!(
            op.execute("INSERT INTO _tud_notes(note) VALUES ('x')")
                .is_err()
        );
        assert!(op.execute("DROP TABLE _tud_blobs").is_err());
        assert!(op.execute("ATTACH 'other.db' AS o").is_err());
        assert!(op.execute("COMMIT").is_err());
        assert!(op.execute("PRAGMA writable_schema = 1").is_err());
        assert!(op.execute("CREATE TABLE nopk (a TEXT)").is_err());
        assert!(
            s.user_tables().unwrap().is_empty(),
            "failed DDL must be rolled back"
        );
        let r = op
            .execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
            .unwrap();
        assert!(r.ddl);
        // reads of internal tables are fine, and internal code is unaffected
        assert!(op.query("SELECT count(*) FROM _tud_ops", None).is_ok());
        assert!(
            op.query("DELETE FROM t", None).is_err(),
            "sql_query is read-only"
        );
        op.commit("ok").unwrap();
    }

    #[test]
    fn check_step_reports_tables_and_parameters_without_running() {
        let (_d, s) = store();
        seed(&s);
        let op = s.begin_op("prepare", "x", true).unwrap();
        op.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, employee_id INTEGER, body TEXT)")
            .unwrap();
        // The table made in this operation is there to prepare against.
        let i = s
            .check_step(
                "INSERT INTO notes(employee_id, body)
                 SELECT id, :body FROM employees WHERE name = :name AND :body <> ''
                 RETURNING id, body",
            )
            .unwrap();
        assert_eq!(i.params, [":body", ":name"]);
        assert_eq!(i.columns, 2);
        assert!(i.writes.contains("notes") && !i.writes.contains("employees"));
        assert!(i.reads.contains("employees"));
        let i = s.check_step("DELETE FROM employees WHERE id = ?").unwrap();
        assert_eq!((i.params, i.columns), (vec!["?".to_string()], 0));
        assert_eq!(i.writes.into_iter().collect::<Vec<_>>(), ["employees"]);
        assert_eq!(names(&s).len(), 3, "nothing ran");

        let err = |sql: &str| format!("{:#}", s.check_step(sql).unwrap_err());
        assert!(err("SELECT 1; SELECT 2").contains("more than one"));
        assert!(err("  -- nothing").contains("no SQL"));
        assert!(err("SELECT nope FROM employees").contains("nope"));
        assert!(err("CREATE TABLE t (id INTEGER PRIMARY KEY)").contains("schema"));
        assert!(s.check_step("BEGIN").is_err());
        assert!(s.check_step("COMMIT").is_err());
        assert!(s.check_step("SAVEPOINT a").is_err());
        assert!(s.check_step("DELETE FROM _tud_ops WHERE id = :id").is_err());
        // Checking leaves the operation's own record of schema changes alone.
        assert_eq!(op.ddl().len(), 1);

        // Schema-only SQL can reshape tables but not touch rows.
        assert!(op.execute_schema("DELETE FROM employees").is_err());
        assert!(
            op.execute_schema(
                "ALTER TABLE employees ADD COLUMN x TEXT; UPDATE employees SET x = 1"
            )
            .is_err()
        );
        assert_eq!(op.ddl().len(), 1, "the ALTER was undone with the UPDATE");
        op.execute_schema("ALTER TABLE employees ADD COLUMN team TEXT DEFAULT 'none'")
            .unwrap();
        assert_eq!(names(&s).len(), 3);
        op.rollback("done").unwrap();
    }

    #[test]
    fn undo_data_change_keeps_later_ops() {
        let (_d, s) = store();
        seed(&s);
        let op = s.begin_op("delete", "smiths", true).unwrap();
        let r = op
            .execute("DELETE FROM employees WHERE name LIKE '%Smith'")
            .unwrap();
        assert_eq!(r.rows_changed, 2);
        let delete_id = op.id;
        op.commit("deleted 2").unwrap();

        let op = s.begin_op("free", "add", true).unwrap();
        op.execute("INSERT INTO employees(name) VALUES ('George Finch')")
            .unwrap();
        op.commit("added").unwrap();

        let op = s.begin_op("correct", "only bob", true).unwrap();
        op.undo(delete_id, false).unwrap();
        op.execute("DELETE FROM employees WHERE name = 'Bob Smith'")
            .unwrap();
        let correct_id = op.id;
        op.commit("corrected").unwrap();
        assert_eq!(names(&s), ["Mary Gaugin", "Gary Smith", "George Finch"]);

        // the correction itself is undoable
        let op = s.begin_op("correct", "undo correction", true).unwrap();
        op.undo(correct_id, false).unwrap();
        op.commit("ok").unwrap();
        assert_eq!(names(&s), ["Mary Gaugin", "George Finch"]);
        let ops = s.list_ops(10).unwrap();
        let status = |id| ops.iter().find(|o| o.id == id).unwrap().status.clone();
        assert_eq!(status(delete_id), "committed");
        assert_eq!(status(correct_id), "undone");
    }

    #[test]
    fn undo_schema_change_needs_cascade() {
        let (_d, s) = store();
        seed(&s);
        let op = s.begin_op("free", "drop", true).unwrap();
        op.execute("DROP TABLE employees").unwrap();
        let drop_id = op.id;
        op.commit("dropped").unwrap();
        assert!(s.user_tables().unwrap().is_empty());

        let op = s.begin_op("free", "other", true).unwrap();
        op.execute("CREATE TABLE other (id INTEGER PRIMARY KEY)")
            .unwrap();
        op.commit("ok").unwrap();

        let op = s.begin_op("correct", "undo drop", true).unwrap();
        assert!(op.undo(drop_id, false).is_err());
        op.undo(drop_id, true).unwrap();
        op.commit("restored").unwrap();
        assert_eq!(names(&s), ["Bob Smith", "Mary Gaugin", "Gary Smith"]);
        assert_eq!(s.user_tables().unwrap(), ["employees"]);
    }

    #[test]
    fn rollback_discards_everything() {
        let (_d, s) = store();
        seed(&s);
        let op = s.begin_op("delete", "all", true).unwrap();
        op.execute("DELETE FROM employees").unwrap();
        op.rollback("budget exhausted").unwrap();
        assert_eq!(names(&s).len(), 3);
        {
            let op = s.begin_op("delete", "all", true).unwrap();
            op.execute("DELETE FROM employees").unwrap();
            // dropped without commit
        }
        assert_eq!(names(&s).len(), 3);
        let ops = s.list_ops(10).unwrap();
        assert_eq!(ops[0].status, "rolled_back");
    }

    #[test]
    fn blobs_and_bulk_insert() {
        let (_d, s) = store();
        let id = s
            .insert_blob("employees.csv", "employees.csv", "text/csv", b"name\nBob\n")
            .unwrap();
        assert_eq!(s.pending_blobs().unwrap().len(), 1);
        let op = s.begin_op("organize", "pending", true).unwrap();
        op.execute("CREATE TABLE employees (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT)")
            .unwrap();
        op.bulk_insert(
            "employees",
            &["name".into()],
            &[vec![Value::Text("Bob".into())]],
        )
        .unwrap();
        assert!(op.bulk_insert("_tud_notes", &["note".into()], &[]).is_err());
        s.set_blob_status(id, "organized", None).unwrap();
        op.commit("organized").unwrap();
        assert!(s.pending_blobs().unwrap().is_empty());
        assert_eq!(names(&s), ["Bob"]);
    }

    /// What TLB keeps in the same database: its users (with password hashes), its sessions and
    /// the read-only view of the users, as another connection would make them. The store is
    /// opened again, as each command does, so it learns the view.
    fn with_tlb(dir: &Path) -> Store {
        let c = Connection::open(dir.join("test.sqlite")).unwrap();
        c.execute_batch(
            "CREATE TABLE _tlb_users (id INTEGER PRIMARY KEY, email TEXT, password_hash TEXT,
                                      role TEXT, created_at TEXT);
             CREATE INDEX _tlb_users_email ON _tlb_users(email);
             CREATE TABLE _tlb_sessions (id INTEGER PRIMARY KEY, user_id INTEGER, token TEXT);
             CREATE VIEW users AS SELECT id, email, role, created_at AS created FROM _tlb_users;
             INSERT INTO _tlb_users VALUES (1, 'ann@x.org', 'HASH-ANN', 'admin', '2026-01-01'),
                                           (2, 'ben@x.org', 'HASH-BEN', 'user', '2026-01-02');
             INSERT INTO _tlb_sessions VALUES (1, 1, 'SECRET-TOKEN');",
        )
        .unwrap();
        Store::open_in(dir).unwrap()
    }

    /// TLB writes on its own connection whenever it likes.
    fn tlb_signs_up(dir: &Path, email: &str) {
        let c = Connection::open(dir.join("test.sqlite")).unwrap();
        c.execute(
            "INSERT INTO _tlb_users (email, password_hash, role) VALUES (?1, 'H', 'user')",
            [email],
        )
        .unwrap();
        c.execute(
            "INSERT INTO _tlb_sessions (user_id, token) VALUES (1, 'T')",
            [],
        )
        .unwrap();
    }

    fn tlb_state(s: &Store) -> (Vec<Vec<Value>>, Vec<Vec<Value>>, String) {
        let all = |sql: &str| {
            let mut stmt = s.conn.prepare(sql).unwrap();
            let n = stmt.column_count();
            stmt.query_map([], |r| (0..n).map(|i| r.get::<_, Value>(i)).collect())
                .unwrap()
                .collect::<rusqlite::Result<Vec<Vec<Value>>>>()
                .unwrap()
        };
        let view: String = s
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'users'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        (
            all("SELECT * FROM _tlb_users ORDER BY id"),
            all("SELECT * FROM _tlb_sessions ORDER BY id"),
            view,
        )
    }

    fn columns(s: &Store, table: &str) -> Vec<String> {
        let mut stmt = s
            .conn
            .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
            .unwrap();
        stmt.query_map([table], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn tlb_tables_are_read_only_through_the_users_view_and_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let s = with_tlb(dir.path());
        seed(&s);
        let refused = |sql: &str| {
            let e = format!("{:#}", s.query(sql, None).unwrap_err());
            assert!(e.contains("belongs to the backend"), "{sql}: {e}");
        };
        refused("SELECT * FROM _tlb_users");
        refused("SELECT password_hash FROM _tlb_users WHERE id = 1");
        refused("SELECT count(*) FROM _tlb_sessions");
        refused("SELECT token FROM _tlb_sessions JOIN users ON users.id = _tlb_sessions.user_id");
        // A CTE named like the view reads TLB's table as the view does, but not other columns.
        refused("WITH users AS (SELECT * FROM _tlb_users) SELECT password_hash FROM users");
        refused("SELECT * FROM (SELECT password_hash FROM _tlb_users) AS users");
        refused("PRAGMA table_info(_tlb_users)");
        let r = s.query("SELECT email, role, created FROM users ORDER BY id", None);
        assert_eq!(r.unwrap().rows[0][0], Value::Text("ann@x.org".into()));
        assert!(
            s.user_tables()
                .unwrap()
                .iter()
                .all(|t| !t.starts_with("_tlb_"))
        );

        // Plans may join the view; what they read is the view, never TLB's table.
        let op = s.begin_op("prepare", "x", true).unwrap();
        op.execute("CREATE TABLE todos (id INTEGER PRIMARY KEY, owner INTEGER, title TEXT)")
            .unwrap();
        let step = s
            .check_step(
                "SELECT t.id, t.title, u.email FROM todos t JOIN users u ON u.id = t.owner
                 WHERE t.owner = :auth_user",
            )
            .unwrap();
        assert_eq!(
            step.reads.iter().collect::<Vec<_>>(),
            [&"todos".to_string(), &"users".to_string()]
        );
        assert!(
            s.check_step("SELECT password_hash FROM _tlb_users")
                .is_err()
        );
        assert!(
            s.check_step("INSERT INTO users (email) VALUES (:e)")
                .is_err()
        );

        // Nothing of TLB's can be written, made, changed or dropped, and nothing can take
        // their names, renaming included.
        for sql in [
            "INSERT INTO _tlb_users (email) VALUES ('eve@x.org')",
            "UPDATE _tlb_users SET role = 'admin'",
            "DELETE FROM _tlb_sessions",
            "DELETE FROM users",
            "DROP VIEW users",
            "DROP TABLE _tlb_users",
            "ALTER TABLE _tlb_users ADD COLUMN x TEXT",
            "CREATE INDEX i ON _tlb_users(role)",
            "CREATE TABLE users (id INTEGER PRIMARY KEY)",
            "CREATE TABLE _tlb_files (id INTEGER PRIMARY KEY)",
            "CREATE TEMP TABLE users (id INTEGER PRIMARY KEY)",
            "ALTER TABLE todos RENAME TO _tlb_log",
            "CREATE INDEX _tlb_x ON todos(title)",
        ] {
            assert!(op.execute(sql).is_err(), "{sql}");
        }
        assert!(
            op.bulk_insert("_tlb_users", &["email".into()], &[])
                .is_err()
        );
        op.commit("ok").unwrap();
        assert_eq!(s.user_tables().unwrap(), ["employees", "todos"]);
        assert_eq!(tlb_state(&s).0.len(), 2);
    }

    #[test]
    fn every_kind_of_undo_leaves_tlb_tables_and_the_view_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let s = with_tlb(dir.path());
        seed(&s);

        // Data only: the inverted changeset.
        let op = s.begin_op("free", "add", true).unwrap();
        op.execute("INSERT INTO employees(name) VALUES ('Dee')")
            .unwrap();
        let data = op.id;
        op.commit("ok").unwrap();
        tlb_signs_up(dir.path(), "cy@x.org");
        let before = tlb_state(&s);
        s.undo(data, false).unwrap();
        assert_eq!(tlb_state(&s), before);

        // Additive: dropping what it added.
        let op = s.begin_op("prepare", "x", true).unwrap();
        op.execute_schema("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)")
            .unwrap();
        let additive = op.id;
        op.commit("ok").unwrap();
        tlb_signs_up(dir.path(), "dee@x.org");
        let before = tlb_state(&s);
        assert!(s.undo(additive, false).unwrap().starts_with("removed what"));
        assert_eq!(tlb_state(&s), before);

        // Not additive: the snapshot, taken before TLB's later sign-ups.
        let op = s.begin_op("free", "drop", true).unwrap();
        op.execute("ALTER TABLE employees DROP COLUMN name")
            .unwrap();
        let rebuilt = op.id;
        op.commit("ok").unwrap();
        tlb_signs_up(dir.path(), "eve@x.org");
        let before = tlb_state(&s);
        assert_eq!(before.0.len(), 5);
        let msg = s.undo(rebuilt, true).unwrap();
        assert!(msg.starts_with("restored"), "{msg}");
        assert_eq!(columns(&s, "employees"), ["id", "name"]);
        assert_eq!(tlb_state(&s), before);
        let r = s.query("SELECT count(*) FROM users", None).unwrap();
        assert_eq!(r.rows[0][0], Value::Integer(5));
    }

    #[test]
    fn undo_of_an_additive_change_drops_what_it_added_and_keeps_other_rows() {
        let (dir, s) = store();
        seed(&s);
        let op = s.begin_op("free", "projects", true).unwrap();
        op.execute(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, name TEXT);
             INSERT INTO projects(name) VALUES ('Apollo')",
        )
        .unwrap();
        op.commit("ok").unwrap();
        let snapshots = || {
            std::fs::read_dir(dir.path().join("snapshots"))
                .unwrap()
                .count()
        };

        // A prepare that adds a table, a column and an index.
        let op = s.begin_op("prepare", "POST /todos", true).unwrap();
        op.execute_schema(
            "CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT, employee_id INTEGER);
             ALTER TABLE employees ADD COLUMN team TEXT DEFAULT 'none';
             CREATE INDEX todos_title ON todos(title)",
        )
        .unwrap();
        let prepared = op.id;
        op.commit("prepared").unwrap();
        // Rows written afterwards to another table.
        let op = s.begin_op("free", "more", true).unwrap();
        op.execute("INSERT INTO projects(name) VALUES ('Gemini')")
            .unwrap();
        let later = op.id;
        op.commit("ok").unwrap();

        let preview = s.undo_preview(prepared).unwrap();
        assert_eq!(preview["method"], "additive");
        assert_eq!(preview["needs_cascade"], false);
        assert_eq!(
            preview["loses"]["tables"],
            json!([{"table": "todos", "rows": 0}])
        );
        assert_eq!(
            preview["loses"]["columns"],
            json!([{"table": "employees", "column": "team", "values": 3}])
        );
        assert_eq!(preview["loses"]["indexes"], json!(["todos_title"]));

        let before = snapshots();
        let msg = s.undo(prepared, false).unwrap();
        assert!(
            msg.contains("tables todos") && msg.contains("employees.team"),
            "{msg}"
        );
        assert_eq!(s.user_tables().unwrap(), ["employees", "projects"]);
        assert_eq!(columns(&s, "employees"), ["id", "name"]);
        assert_eq!(names(&s).len(), 3);
        let r = s
            .query("SELECT name FROM projects ORDER BY id", None)
            .unwrap();
        assert_eq!(r.rows.len(), 2, "the later row is still there");
        let ops = s.list_ops(10).unwrap();
        let status = |id| ops.iter().find(|o| o.id == id).unwrap().status.clone();
        assert_eq!(
            (status(prepared), status(later)),
            ("undone".into(), "committed".into())
        );
        // The undo itself dropped things, so it is undone from its own snapshot.
        assert_eq!(snapshots(), before + 1);

        // When later operations wrote to what would be dropped, the dry run says so and the
        // undo wants cascade.
        let op = s.begin_op("prepare", "POST /notes", true).unwrap();
        op.execute_schema("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)")
            .unwrap();
        let notes = op.id;
        op.commit("ok").unwrap();
        let op = s.begin_op("free", "note", true).unwrap();
        op.execute("INSERT INTO notes(body) VALUES ('hi'), ('there')")
            .unwrap();
        let wrote = op.id;
        op.commit("ok").unwrap();
        let preview = s.undo_preview(notes).unwrap();
        assert_eq!(preview["needs_cascade"], true);
        assert_eq!(preview["rows_written_since"], json!({"notes": 2}));
        assert_eq!(preview["later_operations"], json!([wrote]));
        assert_eq!(
            preview["loses"]["tables"],
            json!([{"table": "notes", "rows": 2}])
        );
        let e = s.undo(notes, false).unwrap_err().to_string();
        assert!(
            e.contains("cascade") && e.contains(&wrote.to_string()),
            "{e}"
        );
        s.undo(notes, true).unwrap();
        assert!(!s.user_tables().unwrap().contains(&"notes".to_string()));
    }

    #[test]
    fn what_can_not_be_undone_by_dropping_falls_back_to_the_snapshot() {
        let (_d, s) = store();
        seed(&s);

        // A column with REFERENCES can't be dropped by SQLite: recorded as not additive.
        let op = s.begin_op("free", "fk", true).unwrap();
        op.execute("ALTER TABLE employees ADD COLUMN boss INTEGER REFERENCES employees(id)")
            .unwrap();
        let fk = op.id;
        op.commit("ok").unwrap();
        let preview = s.undo_preview(fk).unwrap();
        assert_eq!(preview["method"], "snapshot");
        assert!(
            preview["why_not_additive"]
                .as_str()
                .unwrap()
                .contains("REFERENCES")
        );
        s.undo(fk, false).unwrap();
        assert_eq!(columns(&s, "employees"), ["id", "name"]);

        // Rows changed in a table in the same operation that added a column to it.
        let op = s.begin_op("organize", "x", true).unwrap();
        op.execute("ALTER TABLE employees ADD COLUMN team TEXT; UPDATE employees SET team = 'a'")
            .unwrap();
        let mixed = op.id;
        op.commit("ok").unwrap();
        let why = s.undo_preview(mixed).unwrap()["why_not_additive"].clone();
        assert!(why.as_str().unwrap().contains("rows of employees"), "{why}");
        s.undo(mixed, false).unwrap();

        // An additive change whose drop fails at undo time (a later index on the new column):
        // the undo falls back to the snapshot, which needs cascade.
        let op = s.begin_op("prepare", "x", true).unwrap();
        op.execute_schema("ALTER TABLE employees ADD COLUMN team TEXT")
            .unwrap();
        let added = op.id;
        op.commit("ok").unwrap();
        let op = s.begin_op("optimise", "x", true).unwrap();
        op.execute("CREATE INDEX employees_team ON employees(team)")
            .unwrap();
        op.commit("ok").unwrap();
        let e = s.undo(added, false).unwrap_err().to_string();
        assert!(
            e.contains("dropping what it added failed") && e.contains("cascade"),
            "{e}"
        );
        let msg = s.undo(added, true).unwrap();
        assert!(msg.starts_with("restored"), "{msg}");
        assert_eq!(columns(&s, "employees"), ["id", "name"]);
        assert_eq!(names(&s).len(), 3);

        // Dropping a table is never additive.
        let op = s.begin_op("free", "drop", true).unwrap();
        op.execute("DROP TABLE employees").unwrap();
        let dropped = op.id;
        op.commit("ok").unwrap();
        let why = s.undo_preview(dropped).unwrap()["why_not_additive"].clone();
        assert!(why.as_str().unwrap().contains("dropped"), "{why}");
    }

    #[test]
    fn an_additive_only_operation_refuses_a_drop_as_it_is_tried() {
        let (_d, s) = store();
        seed(&s);
        let op = s.begin_op("prepare", "x", true).unwrap();
        op.additive_only();
        for sql in [
            "DROP TABLE employees",
            "ALTER TABLE employees DROP COLUMN name",
            "ALTER TABLE employees RENAME COLUMN name TO full_name",
            "ALTER TABLE employees RENAME TO staff",
            "CREATE TABLE t (id INTEGER PRIMARY KEY); DROP TABLE t",
        ] {
            let e = format!("{:#}", op.execute_schema(sql).unwrap_err());
            assert!(e.contains("policy.schema is additive"), "{sql}: {e}");
        }
        op.execute_schema(
            "CREATE TABLE t (id INTEGER PRIMARY KEY);
             ALTER TABLE employees ADD COLUMN team TEXT;
             CREATE INDEX employees_team ON employees(team)",
        )
        .unwrap();
        op.commit("ok").unwrap();
        assert_eq!(columns(&s, "employees"), ["id", "name", "team"]);
        assert_eq!(s.user_tables().unwrap(), ["employees", "t"]);
    }

    fn folder_size(dir: &Path) -> u64 {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p| match p.is_dir() {
                true => folder_size(&p),
                false => p.metadata().unwrap().len(),
            })
            .sum()
    }

    #[test]
    fn retention_keeps_a_folder_small_across_a_hundred_schema_changes() {
        let (dir, s) = store();
        s.set_retention(Retention {
            keep_snapshots: 3,
            snapshot_days: 3,
            max_snapshot_bytes: 0,
            journal_days: 30,
            journal_bytes: 64 << 10,
        });
        let op = s.begin_op("free", "base", true).unwrap();
        op.execute("CREATE TABLE base (id INTEGER PRIMARY KEY, pad TEXT)")
            .unwrap();
        op.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
                    INSERT INTO base(pad) SELECT hex(randomblob(500)) FROM n",
        )
        .unwrap();
        let first = op.id;
        op.commit("ok").unwrap();
        let mut last = 0;
        for i in 0..100 {
            let op = s.begin_op("organize", "x", true).unwrap();
            op.execute(&format!(
                "CREATE TABLE t{i} (id INTEGER PRIMARY KEY, pad TEXT);
                 INSERT INTO t{i}(pad) VALUES (hex(randomblob(1000)))"
            ))
            .unwrap();
            last = op.id;
            op.commit("ok").unwrap();
        }
        // About 200 KB of data, a few hundred KB of tables, three snapshots of that, and a
        // journal of at most 64 KB plus the newest operation. Without retention it is ~20
        // snapshots and every changeset: over 10 MB.
        let size = folder_size(dir.path());
        assert!(size < 4 << 20, "{size} bytes");
        let sizes = s.sizes(&dir.path().join("test.sqlite")).unwrap();
        assert_eq!(sizes["snapshots"], 3);
        assert!(
            sizes["journal_bytes"].as_u64().unwrap() < (64 << 10) + 8192,
            "{sizes}"
        );

        // Old operations stay in the history, but say they can't be undone, and why.
        let e = s.undo(first, false).unwrap_err().to_string();
        assert!(e.contains("pruned"), "{e}");
        let preview = s.undo_preview(first).unwrap();
        assert_eq!(preview["possible"], false);
        let ops = s.list_ops(200).unwrap();
        let undoable = |id| ops.iter().find(|o| o.id == id).unwrap().undoable;
        assert!(!undoable(first) && undoable(last));
        s.undo(last, false).unwrap();
    }

    #[test]
    fn a_database_over_the_snapshot_limit_is_not_snapshotted() {
        let (dir, s) = store();
        seed(&s);
        s.set_retention(Retention {
            max_snapshot_bytes: 1,
            ..Retention::default()
        });
        let snapshots = || {
            std::fs::read_dir(dir.path().join("snapshots"))
                .unwrap()
                .count()
        };
        let before = snapshots();
        let op = s.begin_op("prepare", "x", true).unwrap();
        op.execute_schema("CREATE TABLE notes (id INTEGER PRIMARY KEY)")
            .unwrap();
        let additive = op.id;
        op.commit("ok").unwrap();
        let op = s.begin_op("free", "x", true).unwrap();
        op.execute("ALTER TABLE employees DROP COLUMN name")
            .unwrap();
        let rebuilt = op.id;
        op.commit("ok").unwrap();
        assert_eq!(snapshots(), before);
        let e = s.undo(rebuilt, true).unwrap_err().to_string();
        assert!(
            e.contains("no snapshot") && e.contains("can't be undone"),
            "{e}"
        );
        let ops = s.list_ops(5).unwrap();
        assert!(!ops.iter().find(|o| o.id == rebuilt).unwrap().undoable);
        // An additive change needs no snapshot.
        s.undo(additive, true).unwrap();
    }

    #[test]
    fn an_old_format_database_is_brought_up_to_date_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite");
        {
            // As TUD's first format left it: an operation with its journal entry.
            let c = Connection::open(&path).unwrap();
            c.execute_batch(SCHEMA).unwrap();
            c.execute_batch(
                "INSERT INTO _tud_meta VALUES ('name', 'old'), ('schema_version', '1');
                 CREATE TABLE employees (id INTEGER PRIMARY KEY, name TEXT);
                 INSERT INTO employees(name) VALUES ('Ann');
                 INSERT INTO _tud_ops(verb, input, status, summary)
                     VALUES ('free', 'make', 'committed', 'made');
                 INSERT INTO _tud_journal(op_id, changeset, had_ddl, rows_changed)
                     VALUES (1, NULL, 0, 0);",
            )
            .unwrap();
        }
        let s = Store::open_in(dir.path()).unwrap();
        assert_eq!(s.meta("schema_version").unwrap().as_deref(), Some("2"));
        let ops = s.list_ops(5).unwrap();
        assert_eq!(
            (ops[0].summary.as_deref(), ops[0].usage.as_deref()),
            (Some("made"), None)
        );
        assert!(ops[0].undoable);
        assert!(s.undo(1, false).unwrap().contains("no data changes"));
        let op = s.begin_op("free", "more", true).unwrap();
        op.set_usage(json!({"turns": 1}));
        op.execute("INSERT INTO employees(name) VALUES ('Ben')")
            .unwrap();
        op.commit("ok").unwrap();
        assert_eq!(
            s.list_ops(1).unwrap()[0].usage.as_deref(),
            Some(r#"{"turns":1}"#)
        );
        drop(s);
        // Opening again changes nothing more.
        let s = Store::open_in(dir.path()).unwrap();
        assert_eq!(names(&s), ["Ann", "Ben"]);

        // A format newer than this TUD knows isn't touched.
        s.set_meta("schema_version", "99").unwrap();
        drop(s);
        let e = Store::open_in(dir.path()).err().unwrap().to_string();
        assert!(e.contains("newer TUD"), "{e}");
    }

    #[test]
    fn a_size_limit_stops_writes_with_a_clear_error() {
        let (_d, s) = store();
        seed(&s);
        let page = s
            .conn
            .query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0))
            .unwrap() as u64;
        let pages = s
            .conn
            .query_row("PRAGMA page_count", [], |r| r.get::<_, i64>(0))
            .unwrap() as u64;
        s.limit_size((pages + 2) * page).unwrap();
        assert_eq!(s.hit_size_limit(), None);
        let op = s.begin_op("free", "big", true).unwrap();
        let e = op
            .execute("INSERT INTO employees(name) SELECT hex(randomblob(100000))")
            .unwrap_err();
        assert!(is_full(&e), "{e:#}");
        assert_eq!(s.hit_size_limit(), Some((pages + 2) * page));
        op.rollback("full").unwrap();
        assert_eq!(names(&s).len(), 3);
    }

    #[test]
    fn snapshots_changesets_and_undo_work_in_wal_mode_beside_a_reader() {
        let (dir, s) = store();
        let mode: String = s
            .conn
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        seed(&s);
        // Another connection (TLB) holds a read transaction throughout.
        let reader = Connection::open(dir.path().join("test.sqlite")).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM employees;")
            .unwrap();

        let op = s.begin_op("free", "x", true).unwrap();
        op.execute("DELETE FROM employees WHERE name = 'Bob Smith'")
            .unwrap();
        let data = op.id;
        op.commit("ok").unwrap();
        s.undo(data, false).unwrap();
        assert_eq!(names(&s).len(), 3);

        let op = s.begin_op("prepare", "x", true).unwrap();
        op.execute_schema("CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT)")
            .unwrap();
        let additive = op.id;
        op.commit("ok").unwrap();
        assert!(s.undo(additive, false).unwrap().starts_with("removed"));

        let op = s.begin_op("free", "x", true).unwrap();
        op.execute("ALTER TABLE employees DROP COLUMN name")
            .unwrap();
        let rebuilt = op.id;
        op.commit("ok").unwrap();
        let snapshot = dir.path().join(format!("snapshots/op-{rebuilt}.sqlite"));
        assert!(snapshot.exists());
        // The snapshot is a database of its own, readable without the write-ahead log.
        let snap =
            Connection::open_with_flags(&snapshot, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let n: i64 = snap
            .query_row("SELECT count(*) FROM employees", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3);
        assert!(s.undo(rebuilt, false).unwrap().starts_with("restored"));
        assert_eq!(names(&s).len(), 3);

        // The reader saw none of it, and can carry on.
        let n: i64 = reader
            .query_row("SELECT count(*) FROM employees", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3);
        reader.execute_batch("COMMIT").unwrap();
        let mode: String = s
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn in_wal_mode_a_copy_is_made_only_for_what_dropping_cant_undo() {
        let (dir, s) = store();
        s.conn
            .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .unwrap();
        seed(&s);
        let copies = || {
            std::fs::read_dir(dir.path().join("snapshots"))
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect::<Vec<_>>()
        };
        let none: Vec<String> = Vec::new();
        let journal_snapshot = |id: i64| -> Option<String> {
            s.conn
                .query_row(
                    "SELECT snapshot FROM _tud_journal WHERE op_id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .unwrap()
        };

        // A prepare that only adds: no copy at any point.
        let op = s.begin_op("prepare", "POST /todos", true).unwrap();
        assert_eq!(copies(), none);
        op.execute_schema(
            "CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT);
             ALTER TABLE employees ADD COLUMN team TEXT",
        )
        .unwrap();
        let prepared = op.id;
        op.commit("ok").unwrap();
        assert_eq!((copies(), journal_snapshot(prepared)), (none.clone(), None));

        // Rows only: none either.
        let op = s.begin_op("free", "x", true).unwrap();
        op.execute("INSERT INTO todos(title) VALUES ('milk')")
            .unwrap();
        assert_eq!(copies(), none);
        op.commit("ok").unwrap();
        assert_eq!(copies(), none);
        assert!(s.undo(prepared, true).unwrap().starts_with("removed"));

        // A change dropping can't undo gets its copy at commit, of the database before it.
        let op = s.begin_op("free", "drop", true).unwrap();
        op.execute("ALTER TABLE employees DROP COLUMN name")
            .unwrap();
        assert!(
            copies()
                .iter()
                .all(|c| !c.contains(&format!("op-{}.", op.id)))
        );
        let rebuilt = op.id;
        op.commit("ok").unwrap();
        let path = journal_snapshot(rebuilt).unwrap();
        let snap = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let n: i64 = snap
            .query_row("SELECT count(name) FROM employees", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3, "the copy has the column and its rows");
        let undo = s.begin_op("undo", "x", true).unwrap();
        undo.undo(rebuilt, false).unwrap();
        let undo_id = undo.id;
        undo.commit("ok").unwrap();
        assert_eq!(names(&s).len(), 3);
        // The undo restored a snapshot, so it has a copy of its own and can itself be undone.
        assert!(journal_snapshot(undo_id).is_some());
        s.undo(undo_id, true).unwrap();
        assert_eq!(columns(&s, "employees"), ["id"]);

        // Outside WAL mode the copy is made when the operation begins, as before.
        let (dir2, s2) = store();
        let op = s2.begin_op("free", "x", true).unwrap();
        let file = dir2.path().join(format!("snapshots/op-{}.sqlite", op.id));
        assert!(file.exists());
        op.commit("ok").unwrap();
        assert!(!file.exists(), "no schema change, so it isn't kept");
    }

    #[test]
    fn schema_statements_cannot_read_or_copy_rows() {
        let (_d, s) = store();
        seed(&s);
        for additive in [false, true] {
            let op = s.begin_op("prepare", "x", true).unwrap();
            if additive {
                op.additive_only();
            }
            let refused = |sql: &str| {
                let e = format!("{:#}", op.execute_schema(sql).unwrap_err());
                assert!(e.contains("may not read or copy rows"), "{sql}: {e}");
            };
            // Copying rows into a new table, kept or temporary, whatever the condition.
            refused("CREATE TABLE c AS SELECT * FROM employees");
            refused("CREATE TABLE c AS SELECT * FROM employees WHERE name LIKE 'Z%'");
            refused("CREATE TEMP TABLE c AS SELECT * FROM employees");
            refused("CREATE TEMP TABLE c AS SELECT * FROM employees WHERE 0");
            refused(
                "CREATE TABLE c (id INTEGER PRIMARY KEY);
                 CREATE TABLE d AS SELECT id FROM employees WHERE id > (SELECT count(*) FROM c)",
            );
            // Reading the table an index is made on doesn't let the same batch copy it.
            refused(
                "CREATE INDEX employees_name ON employees(name);
                 CREATE TABLE c AS SELECT * FROM employees",
            );
            refused("WITH q AS (SELECT name FROM employees) SELECT * FROM q");
            refused("CREATE TABLE c AS SELECT 1 AS id");
            // No temporary objects: they would outlive the operation and aren't undone.
            refused("CREATE TEMP TABLE t (id INTEGER PRIMARY KEY)");
            refused("CREATE TEMP VIEW v AS SELECT 1");
            assert_eq!(
                s.query("SELECT name FROM sqlite_temp_master", None)
                    .unwrap()
                    .rows
                    .len(),
                0
            );

            // What a schema change needs from SQLite is still allowed.
            op.execute_schema(
                "CREATE TABLE notes (id INTEGER PRIMARY KEY AUTOINCREMENT,
                                     body TEXT NOT NULL DEFAULT 'x' CHECK (body <> ''),
                                     len INTEGER GENERATED ALWAYS AS (length(body)),
                                     employee_id INTEGER REFERENCES employees(id));
                 ALTER TABLE employees ADD COLUMN team TEXT DEFAULT 'none';
                 CREATE INDEX employees_team ON employees(team);
                 CREATE UNIQUE INDEX notes_body ON notes(lower(body)) WHERE body IS NOT NULL",
            )
            .unwrap();
            if !additive {
                op.execute_schema(
                    "ALTER TABLE notes RENAME COLUMN body TO text;
                     ALTER TABLE employees RENAME TO staff;
                     ALTER TABLE staff RENAME TO employees",
                )
                .unwrap();
            }
            op.rollback("x").unwrap();
        }
        assert_eq!(s.user_tables().unwrap(), ["employees"]);
    }

    /// The other ways schema-only SQL might move or read rows, and what stops each.
    #[test]
    fn schema_statements_cannot_move_rows_any_other_way() {
        let (_d, s) = store();
        seed(&s);
        let op = s.begin_op("prepare", "x", true).unwrap();
        let refused = |sql: &str, why: &str| {
            let e = format!("{:#}", op.execute_schema(sql).unwrap_err());
            assert!(e.contains(why), "{sql}: {e}");
        };
        let copy = "may not read or copy rows";
        // Rows written: total_changes moves (and the read is refused first).
        refused(
            "CREATE TABLE c (id INTEGER PRIMARY KEY, n TEXT); INSERT INTO c SELECT * FROM employees",
            copy,
        );
        refused(
            "CREATE TABLE c (id INTEGER PRIMARY KEY, n TEXT); INSERT INTO c VALUES (1, 'x')",
            "not change rows",
        );
        // SQLite itself allows no subquery in a column default, CHECK, generated column or
        // partial index.
        refused(
            "ALTER TABLE employees ADD COLUMN z TEXT DEFAULT ((SELECT max(name) FROM employees))",
            "not constant",
        );
        refused(
            "CREATE TABLE c (id INTEGER PRIMARY KEY, n TEXT CHECK (n IN (SELECT name FROM employees)))",
            "subqueries prohibited",
        );
        refused(
            "CREATE TABLE c (id INTEGER PRIMARY KEY, m TEXT GENERATED ALWAYS AS ((SELECT 1)))",
            "subqueries prohibited",
        );
        refused(
            "CREATE INDEX ci ON employees(name) WHERE name IN (SELECT name FROM employees)",
            "subqueries prohibited",
        );
        // The guard refuses triggers, ATTACH and writable pragmas in every mode; VACUUM can't
        // run inside the operation's transaction.
        refused(
            "CREATE TRIGGER ct AFTER INSERT ON employees BEGIN UPDATE employees SET name = 'x'; END",
            "not authorized",
        );
        refused("ATTACH 'x.db' AS x", "not authorized");
        refused("PRAGMA writable_schema = 1", "not authorized");
        refused("VACUUM INTO 'x.db'", "VACUUM");
        // A view stores a query, not rows; it is allowed, and reading it later is guarded
        // like reading its tables.
        op.execute_schema("CREATE VIEW v AS SELECT * FROM employees")
            .unwrap();
        op.rollback("x").unwrap();
        assert_eq!(s.user_tables().unwrap(), ["employees"]);
        assert_eq!(names(&s).len(), 3);
    }
}
