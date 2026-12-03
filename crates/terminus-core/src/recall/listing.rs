//! The listings a front end prints, each one statement carrying the scope.
//!
//! Every function here takes a resolved [`Scoped`] and gets `push_filter`'s
//! clauses in its `WHERE`, so a command that lists sessions never decides on its
//! own which ones a reader may see.
//!
//! A `Scoped` that [`is_empty`](Scoped::is_empty) lists nothing, decided here:
//! `push_filter` writes no clause for it, and a statement run with it would list
//! the whole store.

use rusqlite::Connection;

use super::scope::Scoped;
use crate::error::Result;

/// One session a listing shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// The transcript's path below its project folder, which `sessions` is keyed on.
    pub session_key: String,
    pub session_no: i64,
    pub project: Option<String>,
    pub project_pre_worktree: Option<String>,
    /// Turn rows this session contributed.
    pub turns: i64,
    /// The byte offset ingest will resume from, when one is recorded.
    pub watermark: Option<i64>,
    pub branch: Option<String>,
    pub first_turn_at: Option<String>,
    pub last_turn_at: Option<String>,
    /// A sidecar is a session whose `parent_session_key` is set.
    pub sidecar: bool,
    pub evicted: bool,
    pub session_id: Option<String>,
}

/// The sessions `scoped` allows, in ingest order.
///
/// A `LEFT JOIN`, so a session archived without a `session_meta` row is listed
/// outside a named scope rather than silently dropped: `terminus verify` is what
/// reports that damage, and a listing that hid it would hide the evidence.
pub fn sessions(conn: &Connection, scoped: &Scoped) -> Result<Vec<Session>> {
    select_sessions(conn, scoped, None)
}

/// The sessions among `keys` that `scoped` allows, in ingest order.
///
/// A key that names no session, or one the scope refuses, is not in the answer.
pub fn sessions_by_key(
    conn: &Connection,
    scoped: &Scoped,
    keys: &[String],
) -> Result<Vec<Session>> {
    select_sessions(conn, scoped, Some(keys))
}

fn select_sessions(
    conn: &Connection,
    scoped: &Scoped,
    keys: Option<&[String]>,
) -> Result<Vec<Session>> {
    if scoped.is_empty() {
        return Ok(Vec::new());
    }
    let mut sql = String::from(
        "SELECT s.session_key, s.session_no, m.project, m.project_pre_worktree,
                (SELECT count(*) FROM turns t WHERE t.session_key = s.session_key),
                (SELECT w.byte_offset FROM watermarks w
                  WHERE w.transcript_path = s.session_key),
                m.branch, m.first_turn_at, m.last_turn_at,
                m.parent_session_key IS NOT NULL, m.is_evicted, m.session_id
         FROM sessions s LEFT JOIN session_meta m ON m.session_key = s.session_key
         WHERE 1 = 1",
    );
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    scoped.push_filter(&mut sql, &mut params);
    if let Some(keys) = keys {
        sql.push_str(" AND s.session_key IN (SELECT value FROM json_each(?))");
        params.push(Box::new(serde_json::Value::from(keys).to_string()));
    }
    sql.push_str(" ORDER BY s.session_no");

    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(params.iter()), |r| {
        Ok(Session {
            session_key: r.get(0)?,
            session_no: r.get(1)?,
            project: r.get(2)?,
            project_pre_worktree: r.get(3)?,
            turns: r.get(4)?,
            watermark: r.get(5)?,
            branch: r.get(6)?,
            first_turn_at: r.get(7)?,
            last_turn_at: r.get(8)?,
            sidecar: r.get::<_, i64>(9)? != 0,
            evicted: r.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
            session_id: r.get(11)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// One stored observation row, as the table holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub session_key: String,
    pub session_id: Option<String>,
    pub generated_at: Option<String>,
    /// The mechanical facts, a JSON document in a TEXT column.
    pub mechanical: Option<String>,
}

/// The observations of the sessions `scoped` allows, in ingest order.
///
/// Driven by `sessions`, so an observation whose session has no `sessions` row
/// is not listed whatever the table holds.
pub fn observations(conn: &Connection, scoped: &Scoped) -> Result<Vec<Observation>> {
    if scoped.is_empty() {
        return Ok(Vec::new());
    }
    let mut sql = String::from(
        "SELECT o.session_key, o.session_id, o.generated_at, o.mechanical
         FROM observations o
         JOIN sessions s ON s.session_key = o.session_key
         LEFT JOIN session_meta m ON m.session_key = s.session_key
         WHERE 1 = 1",
    );
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    scoped.push_filter(&mut sql, &mut params);
    sql.push_str(" ORDER BY s.session_no");

    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(params.iter()), |r| {
        Ok(Observation {
            session_key: r.get(0)?,
            session_id: r.get(1)?,
            generated_at: r.get(2)?,
            mechanical: r.get(3)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}

/// One visible session's place in `usage`'s two archive tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveRow {
    pub project: Option<String>,
    /// The first seven characters of `first_turn_at`.
    pub month: Option<String>,
    /// The summed length of the session's block bytes, zero for a session with none.
    pub bytes: i64,
}

/// What `usage` buckets: one row per session `scoped` allows, with its stored bytes.
///
/// The `blocks` join is the only one-to-many in the statement, so the `GROUP BY`
/// leaves one row per session and a session with no blocks still counts.
pub fn archive_rows(conn: &Connection, scoped: &Scoped) -> Result<Vec<ArchiveRow>> {
    if scoped.is_empty() {
        return Ok(Vec::new());
    }
    let mut sql = String::from(
        "SELECT m.project, substr(m.first_turn_at, 1, 7), coalesce(sum(length(b.bytes)), 0)
         FROM sessions s
         LEFT JOIN session_meta m ON m.session_key = s.session_key
         LEFT JOIN blocks b ON b.session_no = s.session_no
         WHERE 1 = 1",
    );
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    scoped.push_filter(&mut sql, &mut params);
    sql.push_str(" GROUP BY s.session_no");

    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(params.iter()), |r| {
        Ok(ArchiveRow {
            project: r.get(0)?,
            month: r.get(1)?,
            bytes: r.get(2)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Into::into)
}
