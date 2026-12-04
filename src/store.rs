//! SQLite storage: metadata tables, the SQL guard, operations (one transaction per user
//! command, recorded as a session changeset) and undo.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::session::{ConflictAction, Session};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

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

const SCHEMA_VERSION: &str = "1";
const KEEP_SNAPSHOTS: usize = 20;
const READABLE_PRAGMAS: &[&str] = &[
    "table_info",
    "table_xinfo",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "table_list",
];

/// Tables the agent's SQL may never write to.
pub fn is_internal(name: &str) -> bool {
    name.starts_with("_tud_") || name.starts_with("sqlite_")
}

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
    snapshot_dir: PathBuf,
}

type Reads = Arc<std::sync::Mutex<Option<BTreeSet<String>>>>;

/// What preparing one statement of a plan showed about it. Nothing was run.
#[derive(Debug, Clone)]
pub struct StepInfo {
    /// The user tables it reads and those it writes, as SQLite's authorizer saw them.
    pub reads: BTreeSet<String>,
    pub writes: BTreeSet<String>,
    /// How many columns each row it returns has (0: it returns no rows).
    pub columns: usize,
    /// The parameters it binds, as written (`:title`, `?`, `@x`), without repeats.
    pub params: Vec<String>,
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
        let mut conn =
            Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let guard = Arc::new(AtomicBool::new(false));
        let ddl_seen = Arc::new(AtomicBool::new(false));
        let reads: Reads = Arc::default();
        let writes: Reads = Arc::default();
        let (g, d, r, w) = (
            guard.clone(),
            ddl_seen.clone(),
            reads.clone(),
            writes.clone(),
        );
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            authorize(&g, &d, &r, &w, ctx)
        }))?;
        conn.execute_batch(SCHEMA)?;
        std::fs::create_dir_all(&snapshot_dir)?;
        Ok(Store {
            conn,
            guard,
            ddl_seen,
            reads,
            writes,
            snapshot_dir,
        })
    }

    #[cfg(test)]
    pub fn open_in(dir: &Path) -> Result<Store> {
        Store::open(&dir.join("test.sqlite"), dir.join("snapshots"))
    }

    pub fn init(&self, name: &str, description: &str) -> Result<()> {
        self.set_meta("name", name)?;
        self.set_meta("description", description)?;
        self.set_meta("schema_version", SCHEMA_VERSION)?;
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

    /// Runs `f` with the agent restrictions switched on.
    fn guarded<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        self.guard.store(true, Ordering::SeqCst);
        let out = f();
        self.guard.store(false, Ordering::SeqCst);
        out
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
            let columns = stmt.column_count();
            drop(stmt);
            // Preparing what follows is how SQLite says whether anything does.
            if batch.next()?.is_some() {
                bail!("more than one statement; a step is exactly one");
            }
            Ok((columns, params))
        });
        let reads =
            std::mem::replace(&mut *self.reads.lock().unwrap(), outer_reads).unwrap_or_default();
        let writes =
            std::mem::replace(&mut *self.writes.lock().unwrap(), outer_writes).unwrap_or_default();
        let (columns, params) = prepared?;
        if self.ddl_seen.load(Ordering::SeqCst) {
            bail!("a step can't change the schema");
        }
        Ok(StepInfo {
            reads,
            writes,
            columns,
            params,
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

    /// Runs a read-only statement outside any operation (used for direct SQL and final results).
    pub fn query(&self, sql: &str, max_rows: Option<usize>) -> Result<QueryResult> {
        self.guarded(|| run_query(&self.conn, sql, max_rows))
    }

    // ---------------------------------------------------------------- operations

    pub fn list_ops(&self, limit: usize) -> Result<Vec<OpInfo>> {
        let mut stmt = self.conn.prepare(
            "SELECT o.id, o.ts, o.verb, o.input, o.summary, o.status,
                    coalesce(j.had_ddl, 0), coalesce(j.rows_changed, 0), coalesce(j.statements, '[]')
             FROM _tud_ops o LEFT JOIN _tud_journal j ON j.op_id = o.id
             ORDER BY o.id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            let stmts: String = r.get(8)?;
            Ok(OpInfo {
                id: r.get(0)?,
                ts: r.get(1)?,
                verb: r.get(2)?,
                input: r.get(3)?,
                summary: r.get(4)?,
                status: r.get(5)?,
                had_ddl: r.get::<_, i64>(6)? != 0,
                rows_changed: r.get(7)?,
                statements: serde_json::from_str(&stmts).unwrap_or_default(),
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
        self.conn.execute(
            "INSERT INTO _tud_ops(verb, input, status) VALUES (?1, ?2, 'running')",
            params![verb, input],
        )?;
        let id = self.conn.last_insert_rowid();
        let snapshot = if mutating {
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
        self.conn
            .execute_batch(if mutating { "BEGIN IMMEDIATE" } else { "BEGIN" })?;
        let session = if mutating {
            let mut s = Session::new(&self.conn)?;
            s.table_filter(Some(|name: &str| !is_internal(name)));
            s.attach::<&str>(None)?;
            Some(s)
        } else {
            None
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
        })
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
        let excess = files.len().saturating_sub(KEEP_SNAPSHOTS);
        for (_, path) in files.into_iter().take(excess) {
            let _ = std::fs::remove_file(path);
        }
        Ok(())
    }
}

/// status, verb, changeset, had_ddl, snapshot path
type JournalRow = (String, String, Option<Vec<u8>>, bool, Option<String>);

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
        conn.execute_batch("SAVEPOINT tud_stmt")?;
        self.store.ddl_seen.store(false, Ordering::SeqCst);
        let result = self
            .store
            .guarded(|| Ok(conn.execute_batch(sql)?))
            .and_then(|_| {
                if self.store.ddl_seen.load(Ordering::SeqCst) {
                    check_primary_keys(self.store)?;
                }
                let changed: i64 = conn.query_row("SELECT total_changes()", [], |r| r.get(0))?;
                if schema_only && changed != before {
                    bail!(
                        "this command may create and alter tables but not change rows; {} rows \
                         would have changed",
                        changed - before
                    );
                }
                Ok(())
            });
        if let Err(e) = result {
            conn.execute_batch("ROLLBACK TO tud_stmt; RELEASE tud_stmt")?;
            return Err(e);
        }
        conn.execute_batch("RELEASE tud_stmt")?;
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
    /// later operations intact. Operations that changed the schema are reverted by restoring
    /// the user tables from their snapshot, which also reverts every later operation; that
    /// needs `cascade`.
    pub fn undo(&self, target: i64, cascade: bool) -> Result<String> {
        if !self.is_mutating() {
            bail!("this command is read-only");
        }
        let conn = &self.store.conn;
        let row: Option<JournalRow> = conn
            .query_row(
                "SELECT o.status, o.verb, j.changeset, coalesce(j.had_ddl, 0), j.snapshot
                 FROM _tud_ops o LEFT JOIN _tud_journal j ON j.op_id = o.id WHERE o.id = ?1",
                [target],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get::<_, i64>(3)? != 0,
                        r.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((status, verb, changeset, had_ddl, snapshot)) = row else {
            bail!("no operation #{target}");
        };
        if status != "committed" {
            bail!("operation #{target} is {status}, not committed");
        }
        if had_ddl {
            let later: Vec<i64> = {
                let mut stmt = conn.prepare(
                    "SELECT o.id FROM _tud_ops o JOIN _tud_journal j ON j.op_id = o.id
                     WHERE o.id > ?1 AND o.status = 'committed'
                       AND (j.had_ddl = 1 OR j.rows_changed > 0) ORDER BY o.id",
                )?;
                stmt.query_map([target], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?
            };
            if !later.is_empty() && !cascade {
                bail!(
                    "operation #{target} changed the schema; undoing it restores a snapshot and \
                     would also revert later operations {later:?}. Retry with cascade=true, or \
                     compensate with SQL instead."
                );
            }
            let snapshot = snapshot
                .map(PathBuf::from)
                .filter(|p| p.exists())
                .ok_or_else(|| {
                    anyhow!("the snapshot for operation #{target} is no longer available")
                })?;
            restore_user_tables(conn, &snapshot)?;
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
            return Ok(format!(
                "restored the data as it was before operation #{target}; undone operations: {ids:?}"
            ));
        }
        let changeset = changeset.unwrap_or_default();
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
        if let Some(session) = self.session.borrow_mut().as_mut() {
            let mut changeset = Vec::new();
            session.changeset_strm(&mut changeset)?;
            let had_ddl = self.had_ddl.get();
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
            conn.execute(
                "INSERT INTO _tud_journal(op_id, changeset, had_ddl, snapshot, rows_changed, statements)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    self.id,
                    changeset,
                    had_ddl,
                    if had_ddl { self.snapshot.as_ref().map(|p| p.to_string_lossy().to_string()) } else { None },
                    self.rows_changed.get(),
                    serde_json::to_string(&*self.statements.borrow())?,
                ],
            )?;
        }
        conn.execute(
            "UPDATE _tud_ops SET status = 'committed', summary = ?1 WHERE id = ?2",
            params![summary, self.id],
        )?;
        conn.execute_batch("COMMIT")?;
        if let Some(path) = &self.snapshot
            && !self.had_ddl.get()
        {
            let _ = std::fs::remove_file(path);
        }
        self.store.prune_snapshots()?;
        Ok(())
    }

    pub fn rollback(self, reason: &str) -> Result<()> {
        self.done.set(true);
        self.finish_rollback(reason)
    }

    fn finish_rollback(&self, reason: &str) -> Result<()> {
        let conn = &self.store.conn;
        conn.execute_batch("ROLLBACK")?;
        conn.execute(
            "UPDATE _tud_ops SET status = 'rolled_back', summary = ?1 WHERE id = ?2",
            params![reason, self.id],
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
    ctx: AuthContext<'_>,
) -> Authorization {
    use AuthAction::*;
    if !guard.load(Ordering::SeqCst) {
        return Authorization::Allow;
    }
    let internal_write = |t: &str| t.starts_with("_tud_");
    match ctx.action {
        Read { table_name, .. } => {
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
fn restore_user_tables(conn: &Connection, snapshot: &Path) -> Result<()> {
    let objects: Vec<(String, String)> = {
        let mut stmt =
            conn.prepare("SELECT type, name FROM sqlite_master WHERE type IN ('table', 'view')")?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    for (kind, name) in objects.iter().filter(|(_, n)| !is_internal(n)) {
        let kw = if kind == "view" { "VIEW" } else { "TABLE" };
        conn.execute_batch(&format!("DROP {kw} IF EXISTS {}", quote_ident(name)))?;
    }
    let snap = Connection::open_with_flags(snapshot, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = snap.prepare(
        "SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL
         ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'index' THEN 1 ELSE 2 END",
    )?;
    let defs: Vec<(String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (kind, name, sql) in defs.iter().filter(|(_, n, _)| !is_internal(n)) {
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
}
