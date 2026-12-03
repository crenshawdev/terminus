//! `terminus sessions`: every session a read path may see.
//!
//! **One statement, in `recall::listing`.** The rows, their counts and the
//! columns this command displays come from a single core query that carries the
//! scope and the exclusions, so this file decides neither. The counts ARE what
//! a listing is for and it runs when a person asks for it, which is why it is
//! not the project-only projection the hot query paths use.
//!
//! Exclusion is applied retroactively, which is all a read path does about it:
//! no flag is written at ingest, the predicate is re-applied on every read, and
//! the case that matters is precisely the session archived *before* its project
//! was excluded.

use std::collections::BTreeMap;

use terminus_core::observe::egress::Redaction;
use terminus_core::recall::{listing, scope};

use super::json::Document;
use super::read::{self, Opened};
use super::Failure;

const COMMAND: &str = "sessions";

pub fn run(args: Args) -> Result<(), Failure> {
    let reader = match read::open()? {
        Opened::Ready(reader) => reader,
        Opened::Nothing(reason) => return read::empty(empty(), &reason, args.json),
    };
    let conn = reader.store().conn();
    let config = reader.config();

    let scoped = scope::resolve(conn, config, &read::scope(args.project.as_deref())?)?;
    if let Some(reason) = scoped.reason() {
        return read::empty(empty(), &reason.to_string(), args.json);
    }

    // A store older than this build has no such table yet, and `read::open` has
    // already said the store is out of date, so it's a listing without titles.
    let titles: BTreeMap<String, String> =
        match conn.prepare("SELECT session_key, title FROM session_titles") {
            Ok(mut statement) => {
                let rows = op(statement.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                }))?;
                let mut out = BTreeMap::new();
                for row in rows {
                    let (key, title) = op(row)?;
                    out.insert(key, title);
                }
                out
            }
            Err(_) => BTreeMap::new(),
        };
    let redaction = Redaction::of(config);
    let mut listed: Vec<Listing> = Vec::new();
    for session in listing::sessions(conn, &scoped)? {
        if !args.window.covers(&session) {
            continue;
        }
        // Claude can run this through `Bash`, so a title gets the same filter an
        // excerpt does, and one line per session has to stay one line.
        let title = titles.get(&session.session_key).map(|title| {
            redaction
                .apply(title)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        });
        listed.push(Listing { session, title });
        if listed.len() == args.limit {
            break;
        }
    }

    if args.json {
        document(&listed.iter().map(value).collect::<Vec<_>>()).emit();
        return Ok(());
    }

    for listing in &listed {
        outln!(
            "{}  {}  {} turn(s)  {}  {}{}{}{}",
            day(listing.session.first_turn_at.as_deref()),
            file_name(&listing.session.session_key),
            listing.session.turns,
            listing.session.project.as_deref().unwrap_or("(no project)"),
            listing.session.branch.as_deref().unwrap_or("(no branch)"),
            if listing.session.sidecar {
                "  (subagent)"
            } else {
                ""
            },
            if listing.session.evicted {
                "  (evicted)"
            } else {
                ""
            },
            // Last, so the columns before it stay where a script expects them.
            listing
                .title
                .as_deref()
                .map(|title| format!("  {title}"))
                .unwrap_or_default(),
        );
    }

    // Commentary on stderr the way `status` reports its own, so stdout stays one
    // parseable line per session.
    errln!("{} session(s)", listed.len());
    Ok(())
}

/// One listed session: the row the core statement returned, plus its title.
struct Listing {
    session: listing::Session,
    title: Option<String>,
}

/// A store error is operational (exit 1), never misuse.
fn op<T, E: std::fmt::Display>(result: std::result::Result<T, E>) -> Result<T, Failure> {
    result.map_err(|e| Failure::Operational(e.to_string()))
}

/// The time window a listing is narrowed to.
///
/// A session is a span, not an instant, so the test is overlap: a session is in
/// the window when it was still going after `since` and had already started by
/// `until`. Comparing one end only would hide a session that ran across the
/// boundary, which is the session a user asking "what was I doing that week"
/// most wants.
#[derive(Debug, Default)]
pub struct Window {
    since: Option<String>,
    until: Option<String>,
}

impl Window {
    fn covers(&self, session: &listing::Session) -> bool {
        if let Some(since) = &self.since {
            match &session.last_turn_at {
                Some(last) if last.as_str() >= since.as_str() => {}
                // A session with no timestamps is outside every window, for the
                // reason a turn with none is: it cannot say when it happened, so
                // it cannot be shown as evidence of when something did.
                _ => return false,
            }
        }
        if let Some(until) = &self.until {
            match &session.first_turn_at {
                Some(first) if first.as_str() <= until.as_str() => {}
                _ => return false,
            }
        }
        true
    }
}

fn value(listing: &Listing) -> serde_json::Value {
    serde_json::json!({
        "session_key": listing.session.session_key,
        "session_no": listing.session.session_no,
        "project": listing.session.project,
        "project_pre_worktree": listing.session.project_pre_worktree,
        "branch": listing.session.branch,
        "first_turn_at": listing.session.first_turn_at,
        "last_turn_at": listing.session.last_turn_at,
        "turns": listing.session.turns,
        "watermark": listing.session.watermark,
        "sidecar": listing.session.sidecar,
        "evicted": listing.session.evicted,
        "title": listing.title,
    })
}

fn document(sessions: &[serde_json::Value]) -> Document {
    Document::new(COMMAND).field("sessions", sessions.to_vec())
}

/// A transcript timestamp at day resolution (one shape, UTC only).
fn day(ts: Option<&str>) -> &str {
    match ts {
        // `get` and not `&ts[..10]`: `len` counts bytes, the slice needs a char
        // boundary, and a stored `ts` is any JSON string the transcript carried
        // (`parse::record` validates neither shape nor encoding). A timestamp
        // with a multi-byte character across byte 10 panicked the whole command
        // - exit 101, outside the documented 0/1/2 vocabulary - and took the
        // project's every hit with it. Falling back to the raw string is what
        // the short-timestamp arm already does.
        Some(ts) => ts.get(..10).unwrap_or(ts),
        None => "(no time)",
    }
}

fn file_name(session_key: &str) -> &str {
    session_key
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(session_key)
}

/// The document with no session. The no-store answer, and what `main` writes
/// when the command fails.
pub(crate) fn empty() -> Document {
    document(&[])
}

/// The parsed command line for `sessions`.
#[derive(Debug)]
pub struct Args {
    pub project: Option<String>,
    pub window: Window,
    /// How many to list. A listing has no natural page, so the default is all of
    /// them: `terminus sessions | wc -l` is a question a user has.
    pub limit: usize,
    pub json: bool,
}

pub fn parse(parser: &mut lexopt::Parser) -> Result<Args, Failure> {
    use lexopt::prelude::*;

    let mut project = None;
    let mut window = Window::default();
    let mut limit = usize::MAX;
    let mut json = false;

    while let Some(arg) = parser.next().map_err(|e| Failure::Misuse(e.to_string()))? {
        match arg {
            Long("project") => project = Some(super::value(parser, "project")?),
            Long("since") => window.since = Some(super::date_value(parser, "since")?),
            Long("until") => window.until = Some(super::date_value(parser, "until")?),
            Long("limit") => {
                let raw = super::value(parser, "limit")?;
                limit = raw
                    .parse::<usize>()
                    .map_err(|_| Failure::Misuse(format!("--limit {raw:?} is not a number")))?;
                if limit == 0 {
                    return Err(Failure::Misuse("--limit 0 asks for no sessions".into()));
                }
            }
            Long(super::JSON_FLAG) => json = true,
            other => return Err(Failure::Misuse(crate::unexpected(other))),
        }
    }

    Ok(Args {
        project,
        window,
        limit,
        json,
    })
}

#[cfg(test)]
mod tests {
    use super::day;

    /// A stored timestamp is any JSON string the transcript carried, so the
    /// day cut has to be total over arbitrary bytes rather than over the one
    /// measured shape.
    #[test]
    fn the_day_cut_survives_a_timestamp_that_is_not_the_measured_shape() {
        // The shape 22,412 of 22,412 sampled turns actually carry.
        assert_eq!(day(Some("2026-08-12T09:14:21.000Z")), "2026-08-12");

        // A multi-byte character across byte 10. `len()` is 10 or more, so the
        // old length guard admitted it and the slice panicked.
        let ragged = "2026-08-1\u{e9}9:00:00.000Z";
        assert!(ragged.len() > 10, "the premise: the length guard passes");
        assert!(
            !ragged.is_char_boundary(10),
            "the premise: byte 10 is inside a character"
        );
        assert_eq!(day(Some(ragged)), ragged, "the whole string, not a panic");

        // Shorter than the cut, and empty, both already fell through.
        assert_eq!(day(Some("2026")), "2026");
        assert_eq!(day(Some("")), "");
        assert_eq!(day(None), "(no time)");
    }
}
