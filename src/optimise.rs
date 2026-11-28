//! `tud optimise`: finds indexes that would speed up the queries this database actually gets,
//! tests each one against those queries, and keeps only those that help.
//!
//! The queries come from the cache (weighted by how often each answer was reused) and from the
//! history of `select`s. The model suggests indexes from their plans and the row counts; TUD
//! then creates each index, compares plans and timings before and after, and drops it again.
//! New tables are only ever ideas: a derived table would go stale as the data changes.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::Value as Json;

use crate::cache;
use crate::store::{Op, Store};

/// How many of the most used queries are considered.
const TOP: usize = 25;
/// A timing gain only counts for queries at least this slow (faster ones are mostly noise).
const MEASURABLE: Duration = Duration::from_millis(2);

#[derive(Debug, Clone)]
pub struct Query {
    pub sql: String,
    /// How often it was run (or its cached answer reused).
    pub uses: i64,
    /// `EXPLAIN QUERY PLAN` details, one per step.
    pub plan: Vec<String>,
    pub time: Duration,
}

/// The queries worth optimising for, most used first, with their current plans and timings.
pub fn workload(store: &Store) -> Result<Vec<Query>> {
    let mut uses: Vec<(String, i64)> = Vec::new();
    let mut add = |sql: &str, n: i64| {
        let key = squash(sql);
        match uses.iter_mut().find(|(s, _)| squash(s) == key) {
            Some((_, u)) => *u += n,
            None => uses.push((sql.trim().trim_end_matches(';').to_string(), n)),
        }
    };
    for row in store.cache_rows("kind = 'answer'", &[], 0)? {
        let r: Json = serde_json::from_str(&row.result)?;
        if let Some(sql) = r["sql"].as_str() {
            add(sql, row.hits + 1);
        }
    }
    for (sql, n) in store.recent_queries(1000)? {
        add(&sql, n);
    }
    uses.sort_by_key(|a| std::cmp::Reverse(a.1));
    uses.truncate(TOP);
    let mut out = Vec::new();
    for (sql, uses) in uses {
        // A query that no longer runs (its tables changed) isn't worth optimising for.
        let Ok(plan) = plan(store, &sql) else {
            continue;
        };
        let time = time(|| store.query(&sql, None).map(|_| ()))?;
        out.push(Query {
            sql,
            uses,
            plan,
            time,
        });
    }
    Ok(out)
}

fn squash(sql: &str) -> String {
    sql.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(';')
        .to_lowercase()
}

/// SQLite's plan for a query, one line per step.
pub fn plan(store: &Store, sql: &str) -> Result<Vec<String>> {
    let r = store.query(&format!("EXPLAIN QUERY PLAN {sql}"), None)?;
    Ok(r.rows
        .iter()
        .filter_map(|row| match row.last() {
            Some(rusqlite::types::Value::Text(t)) => Some(t.clone()),
            _ => None,
        })
        .collect())
}

/// The best of three runs.
fn time(mut run: impl FnMut() -> Result<()>) -> Result<Duration> {
    let mut best = Duration::MAX;
    for _ in 0..3 {
        let start = Instant::now();
        run()?;
        best = best.min(start.elapsed());
    }
    Ok(best)
}

/// Plan steps that read a whole table or sort in a temporary b-tree.
pub fn slow_steps(plan: &[String]) -> Vec<String> {
    plan.iter()
        .filter(|s| is_full_scan(s) || s.contains("TEMP B-TREE"))
        .cloned()
        .collect()
}

fn is_full_scan(step: &str) -> bool {
    step.starts_with("SCAN ") && !step.contains("USING") && !step.contains("CONSTANT ROW")
}

/// The text the model gets: the schema is added by the agent; this adds the indexes and the
/// queries with their plans.
pub fn request(store: &Store, queries: &[Query]) -> Result<String> {
    let mut out = String::from("<indexes>\n");
    let indexes = store.indexes()?;
    if indexes.is_empty() {
        out.push_str("(none)\n");
    }
    for (_, sql) in indexes {
        out.push_str(&sql);
        out.push('\n');
    }
    out.push_str("</indexes>\n\n<queries>\n");
    if queries.is_empty() {
        out.push_str("(none yet; suggest only what the schema itself calls for)\n");
    }
    for (i, q) in queries.iter().enumerate() {
        out.push_str(&format!(
            "#{} run {} time(s), {:.1} ms\n{}\nplan: {}\n\n",
            i + 1,
            q.uses,
            q.time.as_secs_f64() * 1000.0,
            q.sql,
            q.plan.join("; ")
        ));
    }
    out.push_str("</queries>");
    Ok(out)
}

/// A suggested index, tested against the queries on its table.
#[derive(Debug, Clone)]
pub struct Tested {
    pub sql: String,
    pub name: String,
    pub table: String,
    pub reason: String,
    /// (query number, time before, time after, plan before, plan after) for each query that
    /// reads the table.
    pub effects: Vec<(usize, Duration, Duration, String, String)>,
    /// Why it isn't worth keeping, if it isn't.
    pub rejected: Option<String>,
}

/// `name` and `table` of a `CREATE INDEX [IF NOT EXISTS] name ON table (...)` statement.
pub fn parse_index(sql: &str) -> Result<(String, String)> {
    let unquote = |s: &str| {
        s.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'))
            .to_string()
    };
    let words: Vec<&str> = sql.split_whitespace().collect();
    let upper: Vec<String> = words.iter().map(|w| w.to_uppercase()).collect();
    if upper.first().map(String::as_str) != Some("CREATE") {
        bail!("not a CREATE INDEX statement");
    }
    if upper.get(1).map(String::as_str) == Some("UNIQUE") {
        bail!("a UNIQUE index would change which rows can be stored");
    }
    if upper.get(1).map(String::as_str) != Some("INDEX") {
        bail!("not a CREATE INDEX statement");
    }
    let mut i = 2;
    if upper
        .get(2..5)
        .is_some_and(|w| w == ["IF", "NOT", "EXISTS"])
    {
        i = 5;
    }
    let name = words.get(i).map(|w| unquote(w));
    let on = upper.iter().position(|w| w == "ON");
    let (Some(name), Some(on)) = (name, on) else {
        bail!("can't read the index name and table");
    };
    let rest = words[on + 1..].join(" ");
    let table = unquote(rest.split('(').next().unwrap_or("").trim());
    if table.is_empty() || crate::store::is_internal(&table) {
        bail!("an index must be on one of the database's own tables");
    }
    Ok((name, table))
}

/// Tries the suggested indexes inside `op` in order. Each is measured against the queries as
/// they run with the indexes accepted before it, so it has to beat those, not just the bare
/// table. Everything is dropped again at the end.
pub fn test(op: &Op, queries: &[Query], suggestions: &[(String, String)]) -> Result<Vec<Tested>> {
    let store = op.store();
    let existing: Vec<String> = store
        .indexes()?
        .into_iter()
        .map(|(_, sql)| cache::fingerprint(&squash(&sql)))
        .collect();
    // How each query runs now: at first as found, then with the accepted indexes.
    let mut current: Vec<(Duration, Vec<String>)> =
        queries.iter().map(|q| (q.time, q.plan.clone())).collect();
    let mut accepted: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for (sql, reason) in suggestions {
        let mut t = Tested {
            sql: sql.trim().trim_end_matches(';').to_string(),
            name: String::new(),
            table: String::new(),
            reason: reason.clone(),
            effects: Vec::new(),
            rejected: None,
        };
        match parse_index(sql) {
            Ok((name, table)) => {
                t.name = name;
                t.table = table;
            }
            Err(e) => {
                t.rejected = Some(format!("{e:#}"));
                out.push(t);
                continue;
            }
        }
        if existing.contains(&cache::fingerprint(&squash(&t.sql))) {
            t.rejected = Some("the database already has it".into());
            out.push(t);
            continue;
        }
        if let Err(e) = op.execute(&t.sql) {
            t.rejected = Some(format!("{e:#}"));
            out.push(t);
            continue;
        }
        let mut now = Vec::new();
        for (i, q) in queries.iter().enumerate() {
            if !store.tables_read_by(&q.sql)?.contains(&t.table) {
                continue;
            }
            let after = plan(store, &q.sql)?;
            let took = time(|| op.query(&q.sql, None).map(|_| ()))?;
            let (before, before_plan) = &current[i];
            t.effects.push((
                i + 1,
                *before,
                took,
                before_plan.join("; "),
                after.join("; "),
            ));
            now.push((i, took, after));
        }
        t.rejected = worth(&t);
        if t.rejected.is_none() {
            accepted.push(t.name.clone());
            for (i, took, after) in now {
                current[i] = (took, after);
            }
        } else {
            drop_index(op, &t.name)?;
        }
        out.push(t);
    }
    for name in accepted {
        drop_index(op, &name)?;
    }
    Ok(out)
}

fn drop_index(op: &Op, name: &str) -> Result<()> {
    op.execute(&format!("DROP INDEX {}", crate::store::quote_ident(name)))?;
    Ok(())
}

/// Why a tested index isn't worth keeping, or `None` if it is: it must change a plan that read
/// a whole table or sorted, or make a slow query clearly faster.
fn worth(t: &Tested) -> Option<String> {
    if t.effects.is_empty() {
        return Some("none of the queries read that table".into());
    }
    let helps = t
        .effects
        .iter()
        .any(|(_, before, after, plan_before, plan_after)| {
            let slow = |p: &str| {
                p.split("; ")
                    .filter(|s| is_full_scan(s) || s.contains("TEMP B-TREE"))
                    .count()
            };
            let fewer_slow_steps = slow(plan_after) < slow(plan_before);
            let faster = *before >= MEASURABLE && after.as_secs_f64() < before.as_secs_f64() * 0.7;
            let not_slower = after.as_secs_f64() <= before.as_secs_f64() * 1.2 + 0.001;
            (fewer_slow_steps && not_slower) || faster
        });
    if helps {
        None
    } else {
        Some("SQLite didn't use it to avoid a scan or sort, and no query got faster".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_statements_are_read_and_checked() {
        assert_eq!(
            parse_index("CREATE INDEX IF NOT EXISTS idx_o ON orders (customer, date)").unwrap(),
            ("idx_o".into(), "orders".into())
        );
        assert_eq!(
            parse_index("create index \"i\" on \"order items\"(x)").unwrap(),
            ("i".into(), "order items".into())
        );
        assert!(parse_index("CREATE UNIQUE INDEX u ON t(x)").is_err());
        assert!(parse_index("CREATE INDEX i ON _tud_blobs(source)").is_err());
        assert!(parse_index("DROP TABLE orders").is_err());
    }

    #[test]
    fn indexes_that_help_are_kept_and_others_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("t.sqlite"), dir.path().join("snap")).unwrap();
        let op = s.begin_op("organize", "", true).unwrap();
        op.execute(
            "CREATE TABLE orders (id INTEGER PRIMARY KEY AUTOINCREMENT, customer TEXT, amount REAL);
             CREATE TABLE tiny (id INTEGER PRIMARY KEY AUTOINCREMENT, x TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
             INSERT INTO orders(customer, amount) SELECT 'c' || (i % 500), i FROM n;",
        )
        .unwrap();
        op.commit("setup").unwrap();
        for _ in 0..3 {
            let o = s.begin_op("select", "x", false).unwrap();
            o.commit("returned 40 rows: SELECT * FROM orders WHERE customer = 'c7'")
                .unwrap();
        }
        let o = s.begin_op("select", "x", false).unwrap();
        o.commit("returned 1 rows: SELECT count(*) FROM orders")
            .unwrap();

        let queries = workload(&s).unwrap();
        assert_eq!(queries.len(), 2);
        assert_eq!(queries[0].uses, 3, "most used first");
        assert!(
            !slow_steps(&queries[0].plan).is_empty(),
            "{:?}",
            queries[0].plan
        );
        assert!(request(&s, &queries).unwrap().contains("run 3 time(s)"));

        let op = s.begin_op("optimise", "", true).unwrap();
        let tested = test(
            &op,
            &queries,
            &[
                (
                    "CREATE INDEX idx_orders_customer ON orders(customer)".into(),
                    "filter".into(),
                ),
                (
                    "CREATE INDEX idx_tiny_x ON tiny(x)".into(),
                    "why not".into(),
                ),
                // Any index lets count(*) skip the table, but the first one already does that.
                (
                    "CREATE INDEX idx_orders_amount ON orders(amount)".into(),
                    "count".into(),
                ),
                (
                    "CREATE UNIQUE INDEX u ON orders(customer)".into(),
                    "no".into(),
                ),
            ],
        )
        .unwrap();
        assert_eq!(tested[0].rejected, None, "{:?}", tested[0]);
        assert!(
            tested[0].effects[0]
                .4
                .contains("USING INDEX idx_orders_customer")
        );
        assert!(
            tested[1]
                .rejected
                .as_deref()
                .unwrap()
                .contains("none of the queries")
        );
        assert!(tested[2].rejected.is_some(), "{:?}", tested[2]);
        assert!(tested[3].rejected.as_deref().unwrap().contains("UNIQUE"));
        // Testing leaves nothing behind.
        assert!(s.indexes().unwrap().is_empty());
        op.rollback("test").unwrap();
    }
}
