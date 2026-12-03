//! Observations: an auditable account of what happened in a finalized session.
//!
//! **Mechanical facts, one row per session.** [`mechanical`] derives them from
//! the parsed transcript. No model is involved and no network connection is
//! opened.
//!
//! **Archival, never derived.** `observations` is deliberately absent
//! from [`crate::store::schema::DERIVED_TABLES`]: the facts come off the
//! session's block rows, and retention eviction deletes those rows, so a
//! `reindex` that dropped the table could not recompute an evicted session's
//! row. `terminus observations regenerate` is the only rebuild path.
//!
//! **Written by the pass, at the far end of it.** [`observe_new`] runs after
//! `feedback::outcomes` - which is what sets `session_meta.is_final` - and
//! before the `runs` row, so a session becomes final and gets its observation
//! on the same pass. It inserts and never overwrites.
//!
//! **Nothing here fails a pass.** The archive is the work. An observation that
//! could not be computed is said under `runs.error` - there is no log file, by
//! design - exactly as the drain's and the labeller's failures are. The line
//! naming sessions the per-pass bound left for the next pass goes under
//! `runs.notes` instead: nothing failed, and a pass that failed nothing shows
//! no error (#96).
//!
//! **Redaction is for recall, never for ingest.** [`egress`] holds the shape
//! rules recall applies to a projection on its way into the model's context
//! when `[privacy] redact_recall` is on. Nothing redacts at ingest, because
//! that would make the archive lossy.

pub mod egress;
pub mod mechanical;

use rusqlite::Connection;

use crate::config::Config;
use crate::error::Result;
use crate::recall::scope::{self, Scope, Scoped};

pub use mechanical::{observe, Mechanical};

/// How many sessions one pass may observe.
///
/// This step reads one blob per newly finalized session (p90 1.0 MB, largest
/// measured 10.1 MB uncompressed) and it runs inside the ingest lock, so it is
/// bounded the way the rest of the pass is bounded. Whatever is left over is
/// named in the note and picked up by the next pass; the hook spawn is the
/// scheduler, so "the next pass" is the next prompt rather than a day away. A
/// first pass over a whole backfilled history is the case this exists for.
pub const MAX_PER_PASS: usize = 100;

/// What one pass's observation step did.
///
/// Its failures and its overflow are reported apart, the way
/// `retention::Applied` reports them: [`Observed::errors`] for `runs.error`,
/// [`Observed::notes`] for `runs.notes`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observed {
    /// Rows written on this pass, never the number that exist: a session that
    /// already had an observation is not touched again.
    pub written: usize,
    /// Finalized sessions the per-pass bound left for the next pass.
    pub over: usize,
    /// Whatever could not be done, said rather than raised. There is no log
    /// file, so these travel into `runs.error` with the pass's other failures.
    pub notes: Vec<String>,
}

impl Observed {
    /// What went wrong, for `runs.error`: the sessions could not be listed,
    /// the finalized sessions could not be read, or one session's observation
    /// could not be written.
    pub fn errors(&self) -> Vec<String> {
        self.notes.clone()
    }

    /// What this step left for the next pass, for `runs.notes`. None of it is
    /// a failure.
    pub fn notes(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.over > 0 {
            out.push(format!(
                "{} more finalized session(s) are waiting to be observed; the next ingest \
                 takes the next {MAX_PER_PASS}",
                self.over
            ));
        }
        out
    }
}

/// Write one observation for every visible session that is final and has none.
///
/// **One statement carries the exclusion, not a listing of every session.**
/// Exclusion is retroactive by design: a project excluded after its sessions
/// were archived must stop being read, and this step reads a blob. The
/// statement is the same predicate every other reader writes, so a session it
/// refuses costs no read. With the filesystem root excluded nothing is read at
/// all.
pub fn observe_new(conn: &Connection, config: &Config) -> Observed {
    let mut out = Observed::default();

    let scoped = match scope::resolve(conn, config, &Scope::Everything) {
        Ok(scoped) => scoped,
        Err(e) => {
            out.notes
                .push(format!("the sessions to observe could not be listed: {e}"));
            return out;
        }
    };
    if scoped.is_empty() {
        return out;
    }
    let candidates = match pending(conn, &scoped) {
        Ok(pending) => pending,
        Err(e) => {
            out.notes
                .push(format!("the finalized sessions could not be read: {e}"));
            return out;
        }
    };

    out.over = candidates.len().saturating_sub(MAX_PER_PASS);
    for (session_key, session_id) in candidates.into_iter().take(MAX_PER_PASS) {
        match write_one(conn, &session_key, session_id.as_deref()) {
            Ok(()) => out.written += 1,
            // Named and skipped, the way one damaged transcript is skipped by
            // the walk it sits in: a blob that will not decompress is archive
            // damage `terminus verify` reports, and it is not a reason to
            // observe none of the other sessions.
            Err(e) => out
                .notes
                .push(format!("{session_key}: no observation was written: {e}")),
        }
    }
    out
}

/// Final sessions the scope allows that carry no observation yet, in ingest
/// order.
///
/// The order is `session_no` because a bounded pass has to take the oldest
/// unobserved sessions first every time, rather than a different hundred each
/// run. The join to `sessions` keeps a meta row with no session out of it.
fn pending(conn: &Connection, scoped: &Scoped) -> Result<Vec<(String, Option<String>)>> {
    let mut sql = String::from(
        "SELECT m.session_key, m.session_id
           FROM session_meta m
           JOIN sessions s ON s.session_key = m.session_key
           LEFT JOIN observations o ON o.session_key = m.session_key
          WHERE m.is_final = 1 AND o.session_key IS NULL",
    );
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    scoped.push_filter(&mut sql, &mut params);
    sql.push_str(" ORDER BY s.session_no");

    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(params.iter()), |r| {
        Ok((r.get::<_, String>(0)?, r.get(1)?))
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// One row, inserted and never overwritten.
///
/// `DO NOTHING` rather than an upsert, and that is the whole of why this step
/// is safe to run on every pass: `terminus observations regenerate` is the only
/// rebuild path, so a pass that found a row already there must leave it - the
/// session's blob may since have been evicted, and then nothing can recompute
/// the row.
fn write_one(conn: &Connection, session_key: &str, session_id: Option<&str>) -> Result<()> {
    let facts = mechanical::observe(conn, session_key)?;
    conn.execute(
        "INSERT INTO observations (session_key, session_id, generated_at, mechanical)
         VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?3)
         ON CONFLICT(session_key) DO NOTHING",
        rusqlite::params![session_key, session_id, facts.to_json().to_string()],
    )?;
    Ok(())
}

/// Which rows a regenerate acts on.
///
/// Without a bound it selects every session the scope predicate allows, which
/// is what makes a bare `terminus observations regenerate` mean "all of them"
/// rather than "none of them".
#[derive(Debug, Clone, Copy, Default)]
pub struct Selector<'a> {
    /// Sessions whose `session_meta.last_turn_at` is at or after this bound.
    ///
    /// A session carrying no `last_turn_at` is outside every bound, for the
    /// reason `terminus sessions`'s window says: a session that cannot say when
    /// it happened cannot be shown as evidence of when something did.
    pub since: Option<&'a str>,
}

/// What one regenerate did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Regenerated {
    /// Rows the selector named that the scope predicate allows.
    pub selected: usize,
    /// Rows whose `mechanical` column was rewritten.
    pub rewritten: usize,
    /// Whatever could not be recomputed, named and skipped.
    pub notes: Vec<String>,
}

/// Recompute the mechanical half of the selected rows, in place.
///
/// **The only rebuild path for this table.** `observations` is out of
/// `DERIVED_TABLES`, so `reindex` never touches it and the ingest pass inserts
/// and never overwrites; this is the one place a stored fact set is replaced.
///
/// **`mechanical` and nothing else.** Not `generated_at` and not `session_id`.
/// `generated_at`
/// dates the row as a whole, so a recompute that moved it would misdate the
/// parts it did not touch. One column, on exactly the selected rows, is what
/// makes a run under a narrowed selector provably scoped.
///
/// **The scope predicate is in the selecting statement.** This reads one blob
/// per selected session, and exclusion is retroactive: a project excluded
/// after its sessions were archived must stop being read, by a rebuild as much
/// as by a query. With the filesystem root excluded nothing is selected.
///
/// **Unbounded, unlike [`observe_new`].** The pass is bounded because it runs
/// inside the hook path on every prompt; this is asked for explicitly, the way
/// `terminus reindex` is, and a rebuild that silently did a hundred rows of the
/// set it was handed would be the wrong answer.
pub fn regenerate(
    conn: &Connection,
    config: &Config,
    selector: &Selector<'_>,
) -> Result<Regenerated> {
    let mut out = Regenerated::default();

    let scoped = scope::resolve(conn, config, &Scope::Everything)?;
    if scoped.is_empty() {
        return Ok(out);
    }

    let selected: Vec<String> = {
        let mut sql = String::from(
            "SELECT o.session_key
               FROM observations o
               JOIN sessions s ON s.session_key = o.session_key
               LEFT JOIN session_meta m ON m.session_key = o.session_key
              WHERE (?1 IS NULL OR m.last_turn_at >= ?1)",
        );
        let mut params: Vec<Box<dyn rusqlite::ToSql>> =
            vec![Box::new(selector.since.map(str::to_owned))];
        scoped.push_filter(&mut sql, &mut params);
        sql.push_str(" ORDER BY o.session_key");

        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(params.iter()), |r| {
            r.get::<_, String>(0)
        })?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    out.selected = selected.len();

    for session_key in selected {
        // Per row and not one transaction over the set: a session whose blob
        // will not decompress is archive damage `terminus verify` reports, and
        // it is not a reason to leave every other selected row un-rebuilt. The
        // rows that were rewritten were all selected either way, so the scoping
        // claim holds whichever ones failed.
        match rewrite_one(conn, &session_key) {
            Ok(()) => out.rewritten += 1,
            Err(e) => out
                .notes
                .push(format!("{session_key}: not regenerated: {e}")),
        }
    }
    Ok(out)
}

/// One row's `mechanical` column, recomputed and written over.
fn rewrite_one(conn: &Connection, session_key: &str) -> Result<()> {
    let facts = mechanical::observe(conn, session_key)?;
    conn.execute(
        "UPDATE observations SET mechanical = ?2 WHERE session_key = ?1",
        rusqlite::params![session_key, facts.to_json().to_string()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failure is an error and the overflow is a note, and neither list
    /// carries the other's line (#96).
    #[test]
    fn a_failure_is_an_error_and_the_overflow_is_a_note() {
        let observed = Observed {
            written: MAX_PER_PASS - 1,
            over: 3,
            notes: vec!["a.jsonl: no observation was written: boom".to_owned()],
        };
        assert_eq!(
            observed.errors(),
            vec!["a.jsonl: no observation was written: boom".to_owned()]
        );
        assert_eq!(
            observed.notes(),
            vec![format!(
                "3 more finalized session(s) are waiting to be observed; the next ingest \
                 takes the next {MAX_PER_PASS}"
            )]
        );
        assert!(Observed::default().notes().is_empty());
    }
}
