//! The decision log: what a prompt writes down, the table that survives a
//! rebuild, and the drain that fills it.
//!
//! `decisions` is the one derived-looking table that is not derived. A prompt's
//! decision is state that existed for a few milliseconds inside a hook - which
//! spellings it extracted, what the index answered, which thresholds were in
//! force - and no amount of replaying the session blobs can reconstruct it, so
//! `reindex` must give the rows back untouched.
//!
//! The record-writing tests live here rather than in `inject_prompt.rs` beside
//! the rest of the prompt arm: they are about the log, they run against the same
//! fixture through the same public entry point, and the replay and report
//! tests later in the file build on the same bench.

#![cfg(feature = "testkit")]

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::types::Value;
use rusqlite::Connection;
use terminus_core::config::Config;
use terminus_core::feedback::replay::{self, Replayed};
use terminus_core::feedback::stats;
use terminus_core::ingest::pass::{self, PassOutcome, Summary};
use terminus_core::inject::decision::{self, Decision};
use terminus_core::inject::prompt::Thresholds;
use terminus_core::inject::state::{self, Reason};
use terminus_core::inject::{prompt, Payload};
use terminus_core::recall::{search, Query, Request, Scope};
use terminus_core::store::{schema, Store, DB_FILE_NAME};
use terminus_core::{ingest, reindex, testkit};

/// The fixture that stores an absolute path, and the relative spelling of that
/// same file beneath its project - the same pair `inject_prompt.rs` uses, so a
/// prompt asserted about there is the prompt logged about here.
const FIXTURE: &str = "session-edits.jsonl";
const RELATIVE: &str = "crates/gizmo/lantern.rs";

/// The `session_id` a payload carries unless the test names another.
const SESSION: &str = "0e5e6a1e-9f2b-4c7a-8d31-6b4f2a9c1d55";

/// The session id the edits fixture's own records carry.
///
/// A decision is only ever labelled - and so only ever replayed - against a
/// session the archive holds and has closed (`label::ELIGIBLE`), and a decision
/// belongs to a session by `session_id` alone. So a test about labels
/// submits under this id and not under [`SESSION`].
const FIXTURE_SESSION: &str = "44444444-4444-4444-8444-444444444444";

struct Bench {
    _dir: tempfile::TempDir,
    data_dir: PathBuf,
    work: PathBuf,
    root: PathBuf,
}

/// A store holding the edits fixture, ingested the ordinary way.
fn bench() -> Bench {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let work = dir.path().join("work");
    let root = dir.path().join("root");
    std::fs::create_dir_all(&work).unwrap();

    let path = testkit::copy_rooted_fixture_into(FIXTURE, &work, &root);
    match ingest::run(&data_dir, &path).unwrap() {
        ingest::Outcome::Committed(_) => {}
        other => panic!("{FIXTURE}: {other:?}"),
    }

    Bench {
        _dir: dir,
        data_dir,
        work,
        root,
    }
}

impl Bench {
    fn conn(&self) -> Connection {
        Connection::open(self.data_dir.join(DB_FILE_NAME)).unwrap()
    }

    /// The directory the fixture's `cwd` names: what a payload carries.
    fn project(&self) -> String {
        testkit::fixture_project(FIXTURE, &self.root)
            .to_string_lossy()
            .into_owned()
    }

    /// The one `path` entity value the fixture stored, read back out of the
    /// store rather than composed here: what the query has to match is what
    /// ingest actually wrote.
    fn stored_path(&self) -> String {
        let values: Vec<String> = self
            .conn()
            .prepare("SELECT DISTINCT value_norm FROM entities WHERE kind = 'path'")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(values.len(), 1, "{values:?}");
        values.into_iter().next().unwrap()
    }

    /// What a `UserPromptSubmit` in this project carries.
    fn payload<'a>(&self, cwd: &'a str, prompt: &'a str) -> Payload<'a> {
        Payload {
            session_id: Some(SESSION),
            transcript_path: None,
            cwd: Some(cwd),
            prompt: Some(prompt),
            source: None,
        }
    }

    /// One prompt through the arm the hook calls - which is the only arm that
    /// persists a record.
    fn submit(&self, cwd: &str, prompt: &str) -> Option<String> {
        prompt::user_prompt_submit(
            &self.data_dir,
            &Config::default(),
            &self.payload(cwd, prompt),
        )
    }

    /// The same, under a session id the archive actually holds.
    fn submit_as(&self, session_id: &str, cwd: &str, prompt: &str) -> Option<String> {
        prompt::user_prompt_submit(
            &self.data_dir,
            &Config::default(),
            &Payload {
                session_id: Some(session_id),
                transcript_path: None,
                cwd: Some(cwd),
                prompt: Some(prompt),
                source: None,
            },
        )
    }

    /// The decision records this data directory holds, oldest first.
    ///
    /// Every one of them must parse: a record this build wrote and cannot read
    /// back is the failure the format field exists to make visible, and a helper
    /// that skipped it would hide it.
    fn records(&self) -> Vec<Decision> {
        decision::read_all(&self.data_dir)
            .into_iter()
            .map(|found| {
                found
                    .decision
                    .unwrap_or_else(|| panic!("{} did not parse", found.path.display()))
            })
            .collect()
    }

    /// The one decision this prompt left behind.
    fn record_of(&self, prompt: &str) -> Decision {
        let mut matching: Vec<Decision> = self
            .records()
            .into_iter()
            .filter(|record| record.prompt == prompt)
            .collect();
        assert_eq!(matching.len(), 1, "{prompt:?}: {matching:?}");
        matching.pop().unwrap()
    }

    /// One tree pass over a transcript root that holds nothing.
    ///
    /// The fixtures are archived through `ingest::run` directly, so the walk has
    /// nothing to do and every row this pass writes came out of the decision
    /// log - which is what the assertions are about.
    fn pass(&self) -> Summary {
        self.pass_excluding(Vec::new())
    }

    /// The same pass, under these exclusions.
    fn pass_excluding(&self, exclusions: Vec<String>) -> Summary {
        let claude = self._dir.path().join("claude");
        std::fs::create_dir_all(claude.join("projects")).unwrap();
        let config = Config::from_parts(vec![claude], exclusions);
        match pass::run_with(&self.data_dir, &config).unwrap() {
            PassOutcome::Ran(summary) => summary,
            PassOutcome::LockHeld => panic!("nothing else holds the lock"),
        }
    }

    /// Every decision file currently on disk.
    fn files(&self) -> Vec<PathBuf> {
        decision::read_all(&self.data_dir)
            .into_iter()
            .map(|found| found.path)
            .collect()
    }

    /// The highest `sessions.session_no` this store holds: the watermark a
    /// decision records.
    fn watermark(&self) -> i64 {
        self.conn()
            .query_row("SELECT max(session_no) FROM sessions", [], |r| r.get(0))
            .unwrap()
    }

    /// Archive one session of hand-written records through the ordinary ingest
    /// path, under a project directory of its own.
    fn archive(&self, name: &str, project: &str, records: Vec<serde_json::Value>) {
        let cwd = self.root.join(project);
        let session = format!("{:0>8}-0000-4000-8000-000000000000", name.len());
        let mut body = String::new();
        for (n, content) in records.into_iter().enumerate() {
            let record = serde_json::json!({
                "parentUuid": null,
                "isSidechain": false,
                "cwd": cwd.to_string_lossy(),
                "sessionId": session,
                "type": "assistant",
                "uuid": format!("{session}-{n}"),
                "timestamp": format!("2026-08-14T10:{:02}:{:02}.000Z", n / 60, n % 60),
                "requestId": format!("req_{n}"),
                "message": {"role": "assistant", "model": "claude-opus-5", "content": [content]},
            });
            body.push_str(&record.to_string());
            body.push('\n');
        }

        let path = self.work.join(name);
        std::fs::write(&path, body).unwrap();
        match ingest::run(&self.data_dir, &path).unwrap() {
            ingest::Outcome::Committed(_) => {}
            other => panic!("{name}: {other:?}"),
        }
    }
}

/// A record holds the whole prompt, so an excluded project gets none, whether
/// the session is still in it or has moved out of it with a `cd`.
#[test]
fn a_prompt_in_an_excluded_project_leaves_no_record() {
    let bench = bench();
    let project = bench.root.join("client-work");
    let excluded = project.to_string_lossy().into_owned();
    let config = Config::from_parts(Vec::new(), vec![excluded.clone()]);

    let inside = project.join("sub");
    let in_the_project = Payload {
        session_id: Some(SESSION),
        transcript_path: None,
        cwd: inside.to_str(),
        prompt: Some("a private prompt"),
        source: None,
    };
    assert_eq!(
        prompt::user_prompt_submit(&bench.data_dir, &config, &in_the_project),
        None
    );

    let folder = bench.work.join(terminus_core::config::encode(&excluded));
    std::fs::create_dir_all(&folder).unwrap();
    let transcript = folder.join(format!("{SESSION}.jsonl"));
    let moved_out = Payload {
        transcript_path: transcript.to_str(),
        cwd: Some("/elsewhere"),
        ..in_the_project
    };
    assert_eq!(
        prompt::user_prompt_submit(&bench.data_dir, &config, &moved_out),
        None
    );

    assert!(bench.files().is_empty(), "{:?}", bench.files());
}

/// A record queued before its project was excluded is removed without becoming
/// a row, and the pass says so. A row already in the store stays, and so does a
/// record from any other project.
#[test]
fn a_record_queued_before_its_project_was_excluded_never_becomes_a_row() {
    let bench = bench();
    let cwd = bench.project();
    bench.submit(&cwd, "logged before the exclusion");
    assert_eq!(bench.pass().feedback.decisions, 1);

    bench.submit(&cwd, "queued before the exclusion");
    bench.submit("/elsewhere", "from another project");
    let summary = bench.pass_excluding(vec![cwd]);
    assert_eq!(summary.feedback.decisions, 1, "{summary:?}");
    assert_eq!(summary.feedback.excluded, 1, "{summary:?}");
    assert!(summary.feedback.discarded.is_empty(), "{summary:?}");
    assert!(bench.files().is_empty(), "{:?}", bench.files());

    let conn = bench.conn();
    let prompts: Vec<String> = conn
        .prepare("SELECT prompt FROM decisions ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        prompts,
        ["logged before the exclusion", "from another project"]
    );
    let notes: String = conn
        .query_row("SELECT notes FROM runs ORDER BY id DESC LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(notes.contains("1 queued prompt record(s)"), "{notes}");
}

/// A prompt that injected something says what it injected, what the
/// candidates matched on, what it spent and under which thresholds.
///
/// The threshold values are asserted as literals on purpose. They are
/// compile-time constants a build may change, and the record is the only
/// place a later analysis can learn which numbers produced a label - so a change
/// to one of them has to be a deliberate edit here rather than a silently
/// re-derived expectation.
#[test]
fn a_firing_prompt_records_what_it_injected() {
    let bench = bench();
    let cwd = bench.project();
    let stored = bench.stored_path();
    let raw = format!("what changed in {RELATIVE}");

    let text = bench
        .submit(&cwd, &raw)
        .expect("the prompt names a path the archive stored");

    let record = bench.record_of(&raw);
    assert_eq!(record.session_id.as_deref(), Some(SESSION));
    assert_eq!(record.cwd.as_deref(), Some(cwd.as_str()));
    assert!(record.at_ms > 0, "no wall clock on the anchor: {record:?}");

    // The store was opened, so the watermark bound was taken here rather than
    // left for the drain.
    let sessions: i64 = bench
        .conn()
        .query_row("SELECT max(session_no) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(record.watermark_session_no, Some(sessions));

    // What the prompt asked the archive about: the resolved absolute spelling
    // is in there, which is what resolving a relative path is for.
    assert!(
        record.spellings.contains(&stored),
        "the resolved spelling is not in the record: {:?}",
        record.spellings
    );

    let injected: Vec<i64> = record.injected.iter().map(|i| i.turn_id).collect();
    assert_eq!(injected.len(), 1, "{record:?}");
    assert!(record.injected[0].chars > 0, "{record:?}");
    assert_eq!(
        record.chars_injected,
        text.chars().count(),
        "the record's total is not what was emitted"
    );

    let candidate = record
        .candidates
        .iter()
        .find(|candidate| candidate.turn_id == injected[0])
        .expect("the injected turn is not among the scored candidates");
    assert_eq!(
        candidate.matched_on.len(),
        candidate.entity_count,
        "{candidate:?}"
    );
    assert!(
        candidate
            .matched_on
            .iter()
            .any(|matched| matched.kind == "path" && matched.value == stored),
        "the candidate does not say it matched the stored path: {candidate:?}"
    );
    assert!(candidate.relevance > 0.0 && candidate.entity_score > 0.0);

    assert_eq!(record.thresholds.ranked, 10);
    assert_eq!(record.thresholds.compacted_ranked, 50);
    assert_eq!(record.thresholds.entity_rank, 3);
    assert_eq!(record.thresholds.co_occurring, 2);
    assert_eq!(record.thresholds.max_turns, prompt::MAX_TURNS);
    assert_eq!(record.thresholds.max_candidates, 8);
    assert_eq!(record.thresholds.prompt_chars, 4_000);

    assert!(record.suppressed.is_empty(), "{record:?}");
    assert!(!record.compacted, "{record:?}");
}

/// Two kinds of non-fire, which are different facts and must read differently.
///
/// One reached the index and was refused by the threshold; the other never
/// opened the store at all. A log that could not tell them apart would put every
/// prompt a person types into one bucket, and the miss data lives in exactly
/// that difference.
#[test]
fn a_non_fire_records_how_far_it_got() {
    let bench = bench();
    let cwd = bench.project();
    bench.archive(
        "prose.jsonl",
        "project-alpha",
        vec![serde_json::json!({
            "type": "text",
            "text": "the widgetFactory helper is still the one we settled on",
        })],
    );

    // Refused by the threshold: a candidate, a scored hit, and nothing injected.
    let refused = "is widgetFactory still the one we settled on";
    assert_eq!(bench.submit(&cwd, refused), None);
    let record = bench.record_of(refused);
    assert!(
        record.spellings.contains(&"widgetFactory".to_owned()),
        "{record:?}"
    );
    assert!(record.watermark_session_no.is_some(), "{record:?}");
    assert_eq!(record.candidates.len(), 1, "{record:?}");
    assert_eq!(
        record.candidates[0].entity_count, 0,
        "the hit is not free-text-only, so the threshold is not what refused \
         it: {record:?}"
    );
    assert!(record.candidates[0].matched_on.is_empty(), "{record:?}");
    assert!(record.injected.is_empty(), "{record:?}");
    assert_eq!(record.chars_injected, 0);

    // Nothing path-shaped and nothing identifier-shaped: the store was never
    // opened, so there is no watermark to stamp and no candidate to score.
    let bare = "what changed";
    assert_eq!(bench.submit(&cwd, bare), None);
    let record = bench.record_of(bare);
    assert!(record.spellings.is_empty(), "{record:?}");
    assert!(record.candidates.is_empty(), "{record:?}");
    assert_eq!(
        record.watermark_session_no, None,
        "a prompt that never opened the store stamped a watermark: {record:?}"
    );
    assert_eq!(record.chars_injected, 0);
    // Written all the same: this is the row a miss is counted against.
    assert_eq!(record.prompt, bare);
}

/// A prompt whose every candidate was suppressed records the refusals
/// with their reasons.
///
/// The record's list is THIS prompt's, which is what the session state file's
/// cannot be: that one is cumulative and capped, so the second prompt below
/// would inherit the first prompt's refusals if the record were read back out of
/// it.
#[test]
fn a_suppressed_prompt_records_the_refusals_and_why() {
    let bench = bench();
    let cwd = bench.project();
    let raw = format!("what changed in {RELATIVE}");

    assert!(
        bench.submit(&cwd, &raw).is_some(),
        "the first prompt has to inject something"
    );
    // The same session and the same question: suppression refuses what it was
    // already given.
    assert_eq!(
        bench.submit(&cwd, &raw),
        None,
        "the turn was injected twice"
    );

    let records: Vec<Decision> = bench
        .records()
        .into_iter()
        .filter(|record| record.prompt == raw)
        .collect();
    assert_eq!(records.len(), 2, "{records:?}");
    let injected = records[0].injected[0].turn_id;

    let refused = &records[1];
    assert!(refused.injected.is_empty(), "{refused:?}");
    assert_eq!(refused.chars_injected, 0);
    assert_eq!(refused.suppressed.len(), 1, "{refused:?}");
    assert_eq!(refused.suppressed[0].turn_id, injected);
    assert_eq!(refused.suppressed[0].reason, Reason::AlreadyInjected);
    // The candidate is still there and still scored: what changed is the
    // decision, not what the index answered.
    assert!(
        refused
            .candidates
            .iter()
            .any(|candidate| candidate.turn_id == injected),
        "{refused:?}"
    );
}

/// Every column of every `decisions` row, in id order: the whole of what a
/// rebuild has to hand back.
fn decision_rows(conn: &Connection) -> Vec<Vec<Value>> {
    let mut statement = conn.prepare("SELECT * FROM decisions ORDER BY id").unwrap();
    let columns = statement.column_count();
    let rows = statement
        .query_map([], |row| {
            (0..columns).map(|i| row.get::<_, Value>(i)).collect()
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<Vec<Value>>>>()
        .unwrap();
    rows
}

/// One row with every column set, so a rebuild that dropped one column would be
/// as visible as a rebuild that dropped the table.
fn insert_decision(conn: &Connection) {
    conn.execute(
        "INSERT INTO decisions (
            session_id, ts, cwd, prompt, watermark_session_no, chars_injected,
            spellings, candidates, injected, suppressed, thresholds,
            compacted, dropped
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        rusqlite::params![
            "0e5e6a1e-9f2b-4c7a-8d31-6b4f2a9c1d55",
            "2026-08-20T09:14:21.000Z",
            "/code/verbatim",
            "where did we settle the retry budget in docs/RETRY.md",
            7_i64,
            412_i64,
            r#"["/code/verbatim/docs/RETRY.md","docs/RETRY.md"]"#,
            r#"[{"turn_id":117440514,"relevance":17.36,"entity_score":7.86,"entity_count":1,"matched_on":[{"kind":"path","value":"docs/RETRY.md"}]}]"#,
            r#"[{"turn_id":117440514,"chars":412}]"#,
            r#"[{"turn_id":117440515,"reason":"already_injected"}]"#,
            r#"{"ranked":10,"entity_rank":3,"co_occurring":2,"max_turns":3}"#,
            1_i64,
            "[117440510,117440511]",
        ],
    )
    .unwrap();
}

/// One `decisions` row, as the columns a test reads off it.
fn row_of(conn: &Connection, prompt: &str) -> (String, Option<i64>, i64, String, String, String) {
    conn.query_row(
        "SELECT ts, watermark_session_no, chars_injected, spellings, candidates, injected
         FROM decisions WHERE prompt = ?1",
        [prompt],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        },
    )
    .unwrap_or_else(|e| panic!("no decisions row for {prompt:?}: {e}"))
}

/// The drain: the files the prompt path wrote become rows on the next pass,
/// and stop being files.
///
/// The pass is the whole entry point under test. `ingest::run`'s single-file
/// path deliberately does not drain - the hook only ever spawns the pass - so a
/// test that called the library's drain directly would prove nothing about what
/// a real machine does.
#[test]
fn a_pass_drains_every_decision_file_into_the_table() {
    let bench = bench();
    let cwd = bench.project();
    let fired = format!("what changed in {RELATIVE}");
    let bare = "what changed";

    let text = bench.submit(&cwd, &fired).expect("the prompt injects");
    assert_eq!(bench.submit(&cwd, bare), None);
    assert_eq!(bench.files().len(), 2, "the premise: two records on disk");

    let summary = bench.pass();
    assert_eq!(summary.feedback.decisions, 2, "{summary:?}");
    assert!(summary.feedback.discarded.is_empty(), "{summary:?}");
    assert_eq!(summary.files_committed, 0, "the walk had nothing to do");
    assert!(
        bench.files().is_empty(),
        "the drained files are still there: {:?}",
        bench.files()
    );

    let conn = bench.conn();
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM decisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 2);

    let (ts, watermark, chars, spellings, candidates, injected) = row_of(&conn, &fired);
    // The archive's own timestamp shape, produced by SQLite from the unix
    // milliseconds the prompt path recorded - so a decision sorts and compares
    // against `turns.ts` directly.
    assert_eq!(ts.len(), 24, "{ts}");
    assert!(ts.starts_with("20") && ts.ends_with('Z'), "{ts}");
    let sessions: i64 = conn
        .query_row("SELECT max(session_no) FROM sessions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(watermark, Some(sessions));
    assert_eq!(chars, text.chars().count() as i64);

    // The list-shaped columns are JSON documents and arrived whole.
    let spellings: Vec<String> = serde_json::from_str(&spellings).unwrap();
    assert!(
        spellings.iter().any(|s| s.ends_with(RELATIVE)),
        "{spellings:?}"
    );
    let candidates: serde_json::Value = serde_json::from_str(&candidates).unwrap();
    assert!(
        candidates[0]["matched_on"][0]["kind"] == "path",
        "the matched pairs did not survive the drain: {candidates}"
    );
    let injected: serde_json::Value = serde_json::from_str(&injected).unwrap();
    assert!(injected[0]["chars"].as_i64().unwrap() > 0, "{injected}");

    // The prompt that never opened the store had no bound of its own, so
    // the drain stamped the archive as it stood before this pass walked.
    let (_, stamped, chars, spellings, _, _) = row_of(&conn, bare);
    assert_eq!(stamped, Some(sessions));
    assert_eq!(chars, 0);
    assert_eq!(spellings, "[]");

    // A second pass has nothing left to move, and moves nothing.
    let again = bench.pass();
    assert_eq!(again.feedback.decisions, 0, "{again:?}");
    let rows: i64 = bench
        .conn()
        .query_row("SELECT count(*) FROM decisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 2, "the second pass inserted a decision twice");
}

/// A file that is not a record this build can read is removed and named, and
/// the pass commits everything else.
///
/// Named because there is no log file: the note has to reach `runs.error`, which
/// is what `terminus status` surfaces. Removed because there is no migration -
/// leaving it would mean re-reading and re-reporting it on every pass forever.
#[test]
fn a_file_that_is_not_a_record_is_removed_and_named() {
    let bench = bench();
    let cwd = bench.project();
    let fired = format!("what changed in {RELATIVE}");
    assert!(bench.submit(&cwd, &fired).is_some());

    let garbage = bench
        .data_dir
        .join(decision::DIR_NAME)
        .join("99999999-9999-4999-8999-999999999999-0-0-0.json");
    std::fs::write(
        &garbage,
        b"{\"format\": 99, \"prompt\": \"from the future\"}",
    )
    .unwrap();

    let summary = bench.pass();
    assert_eq!(summary.feedback.decisions, 1, "{summary:?}");
    assert_eq!(summary.feedback.discarded.len(), 1, "{summary:?}");
    assert_eq!(summary.feedback.discarded[0].0, garbage);
    assert!(!garbage.exists(), "the unreadable file is still there");
    assert!(bench.files().is_empty());

    let conn = bench.conn();
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM decisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1, "the good record did not commit");

    // The one textual channel this product has.
    let error: Option<String> = conn
        .query_row("SELECT error FROM runs ORDER BY id DESC LIMIT 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    let error = error.expect("the pass wrote no note about the discarded file");
    assert!(
        error.contains(&garbage.display().to_string()),
        "the note does not name the file: {error}"
    );
}

/// Far enough back that the drain treats a writer's leftover as abandoned.
const ELEVEN_MINUTES: Duration = Duration::from_secs(11 * 60);

/// Move a file's or a directory's mtime back by `by`.
fn age(path: &Path, by: Duration) {
    std::fs::File::open(path)
        .unwrap()
        .set_modified(SystemTime::now() - by)
        .unwrap();
}

/// The `error` of the last `runs` row.
fn last_error(conn: &Connection) -> Option<String> {
    conn.query_row("SELECT error FROM runs ORDER BY id DESC LIMIT 1", [], |r| {
        r.get(0)
    })
    .unwrap()
}

/// #38: a pass deletes the writers' own `.tmp` files once they are old, and
/// nothing else in either directory, and says nothing about it.
///
/// `decisions/` holds no `.json` here, so this is also the drain that finds no
/// record and used to return before doing anything.
#[test]
fn a_pass_sweeps_the_writers_old_temporaries_and_nothing_else() {
    let bench = bench();
    let outside = bench._dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();

    let mut swept = Vec::new();
    let mut kept = Vec::new();
    for (dir, writer) in [
        (decision::DIR_NAME, "decision"),
        (state::DIR_NAME, "inject"),
    ] {
        let dir = bench.data_dir.join(dir);
        std::fs::create_dir_all(&dir).unwrap();

        let abandoned = dir.join(format!(".{writer}-4242-0.tmp"));
        std::fs::write(&abandoned, b"{\"prompt\": \"cut off").unwrap();
        age(&abandoned, ELEVEN_MINUTES);
        swept.push(abandoned);

        let writing = dir.join(format!(".{writer}-4242-1.tmp"));
        std::fs::write(&writing, b"{").unwrap();

        // Old enough to go if the sweep followed the link.
        let target = outside.join(format!("{writer}-target"));
        std::fs::write(&target, b"not ours").unwrap();
        age(&target, ELEVEN_MINUTES);
        let link = dir.join(format!(".{writer}-4242-2.tmp"));
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let directory = dir.join(format!(".{writer}-4242-3.tmp"));
        std::fs::create_dir(&directory).unwrap();
        age(&directory, ELEVEN_MINUTES);

        let other = dir.join(format!("{writer}-4242-0.tmp"));
        std::fs::write(&other, b"not ours either").unwrap();
        age(&other, ELEVEN_MINUTES);

        kept.extend([writing, target, link, directory, other]);
    }
    assert!(bench.files().is_empty(), "the premise: no record on disk");

    let summary = bench.pass();
    assert_eq!(summary.feedback.decisions, 0, "{summary:?}");
    assert!(summary.feedback.discarded.is_empty(), "{summary:?}");
    for path in &swept {
        assert!(
            std::fs::symlink_metadata(path).is_err(),
            "{} was not swept",
            path.display()
        );
    }
    for path in &kept {
        assert!(
            std::fs::symlink_metadata(path).is_ok(),
            "{} was swept",
            path.display()
        );
    }
    assert_eq!(last_error(&bench.conn()), None);
}

/// An empty decision file named like a record, as `write_file` reserves one
/// before renaming the record over it.
fn reserve(bench: &Bench) -> PathBuf {
    let dir = bench.data_dir.join(decision::DIR_NAME);
    std::fs::create_dir_all(&dir).unwrap();
    let reserved = dir.join(format!("{SESSION}-4242-1760000000000-0.json"));
    std::fs::File::create(&reserved).unwrap();
    reserved
}

/// The drain race: a pass that finds the empty reservation of a write still in
/// flight leaves it alone, and the next pass inserts the record renamed over
/// it.
#[test]
fn a_young_empty_reservation_is_left_for_the_next_pass() {
    let bench = bench();
    let cwd = bench.project();
    let reserved = reserve(&bench);

    let summary = bench.pass();
    assert_eq!(summary.feedback.decisions, 0, "{summary:?}");
    assert!(summary.feedback.discarded.is_empty(), "{summary:?}");
    assert!(reserved.exists(), "the reservation was deleted");
    let rows: i64 = bench
        .conn()
        .query_row("SELECT count(*) FROM decisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);

    // The writer's rename lands.
    let prompt = "written while a pass was draining";
    let record = Decision::opened(Some(SESSION), Some(&cwd), prompt);
    let temporary = reserved.with_file_name(".decision-4242-0.tmp");
    std::fs::write(&temporary, serde_json::to_vec(&record).unwrap()).unwrap();
    std::fs::rename(&temporary, &reserved).unwrap();

    let summary = bench.pass();
    assert_eq!(summary.feedback.decisions, 1, "{summary:?}");
    assert!(summary.feedback.discarded.is_empty(), "{summary:?}");
    assert!(!reserved.exists(), "the drained record is still there");
    row_of(&bench.conn(), prompt);
}

/// An empty reservation older than any hook's life is not a write in flight,
/// and goes the way of any other file that is not a record.
#[test]
fn an_old_empty_reservation_is_removed_and_named() {
    let bench = bench();
    let reserved = reserve(&bench);
    age(&reserved, ELEVEN_MINUTES);

    let summary = bench.pass();
    assert_eq!(summary.feedback.decisions, 0, "{summary:?}");
    assert_eq!(summary.feedback.discarded.len(), 1, "{summary:?}");
    assert_eq!(summary.feedback.discarded[0].0, reserved);
    assert!(!reserved.exists(), "the old reservation is still there");
}

/// The `compacted` flag and the dropped turns of each record, read off its
/// row by prompt.
fn compaction_of(conn: &Connection, prompt: &str) -> (Option<i64>, Option<String>) {
    conn.query_row(
        "SELECT compacted, dropped FROM decisions WHERE prompt = ?1",
        [prompt],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap_or_else(|e| panic!("no decisions row for {prompt:?}: {e}"))
}

/// #40: a decision made under the compacted pool keeps that fact and its
/// dropped turns through the drain, and an ordinary one is stored as ordinary
/// rather than as unknown.
#[test]
fn a_drained_decision_keeps_its_compaction() {
    let bench = bench();
    let cwd = bench.project();

    let mut compacted = Decision::opened(Some(SESSION), Some(&cwd), "after the compaction");
    compacted.compacted = true;
    compacted.dropped = vec![41, 42];
    assert!(compacted.save(&bench.data_dir), "the record did not land");
    let ordinary = Decision::opened(Some(SESSION), Some(&cwd), "before any compaction");
    assert!(ordinary.save(&bench.data_dir), "the record did not land");

    let summary = bench.pass();
    assert_eq!(summary.feedback.decisions, 2, "{summary:?}");

    let conn = bench.conn();
    assert_eq!(
        compaction_of(&conn, "after the compaction"),
        (Some(1), Some("[41,42]".to_owned()))
    );
    assert_eq!(
        compaction_of(&conn, "before any compaction"),
        (Some(0), Some("[]".to_owned()))
    );
}

/// A rebuild returns the decision log exactly as it was.
///
/// The comparison is every column of the row rather than a count of rows: a
/// `reindex` that recreated the table and lost the JSON payload would keep the
/// count and destroy the only record of what the injector decided.
#[test]
fn reindex_gives_back_every_logged_decision() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    // A real archived session, so the rebuild has blobs to work from and the
    // assertion is about a store that was rebuilt rather than one that was
    // empty.
    let path = testkit::copy_fixture_into("session-basic.jsonl", &work);
    match ingest::run(&data_dir, &path).unwrap() {
        ingest::Outcome::Committed(_) => {}
        other => panic!("the fixture must archive: {other:?}"),
    }

    let mut store = Store::open(&data_dir).unwrap();
    insert_decision(store.conn());
    let before = decision_rows(store.conn());
    assert_eq!(before.len(), 1, "the premise: one logged decision");

    let rebuilt = reindex::reindex(&mut store).expect("the rebuild runs");
    assert!(
        rebuilt.turns > 0,
        "the rebuild rebuilt nothing: {rebuilt:?}"
    );
    drop(store);

    let conn = Connection::open(data_dir.join(DB_FILE_NAME)).unwrap();
    assert_eq!(
        decision_rows(&conn),
        before,
        "the rebuild changed the decision log"
    );
}

// ---------------------------------------------------------------------------
// Replay against the index as it stood
// ---------------------------------------------------------------------------

/// A `Read` tool call, which is what leaves a `path` entity behind.
fn read_call(path: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "tool_use",
        "id": "toolu_read",
        "name": "Read",
        "input": {"file_path": path},
    })
}

/// A search bounded by a watermark answers about the archive as it stood,
/// and a session ingested afterwards is invisible to it.
///
/// Two sessions naming the same file, archived in order. The bound is
/// `turn_id(watermark + 1, 0)`, which is sound because a turn id is
/// `session_no << TURN_SEQ_BITS | turn_seq`: every turn of the first session
/// sits below it and every turn of the second sits above. The unbounded search
/// is the premise - without it "one hit" could mean the second session simply
/// did not match.
#[test]
fn a_watermark_bound_hides_a_later_ingested_session() {
    let bench = bench();
    let project = "project-beta";
    let file = "/code/beta/src/kettle.rs";

    bench.archive("first.jsonl", project, vec![read_call(file)]);
    let first = bench.watermark();
    bench.archive("second2.jsonl", project, vec![read_call(file)]);
    let second = bench.watermark();
    assert!(second > first, "the two sessions share a session_no");

    let conn = bench.conn();
    let cwd = bench.root.join(project);
    let scope = Scope::Directory(cwd.clone());
    let request = Request::new(Query::parse(file), scope)
        .candidates(vec![Query::parse(file)])
        .excerpts(false)
        .limit(10);

    let unbounded = search::run(&conn, &Config::default(), &request).unwrap();
    let sessions: Vec<i64> = unbounded
        .hits
        .iter()
        .map(|hit| schema::split_turn_id(hit.turn_id).0)
        .collect();
    // Both hits carry the same relevance and the same timestamp, so the total
    // order falls through to `t.id ASC` and the first-archived session leads.
    assert_eq!(sessions, vec![first, second], "{:?}", unbounded.hits);

    let bounded = search::run(
        &conn,
        &Config::default(),
        &request
            .clone()
            .before_turn_id(Some(schema::turn_id(first + 1, 0))),
    )
    .unwrap();
    let sessions: Vec<i64> = bounded
        .hits
        .iter()
        .map(|hit| schema::split_turn_id(hit.turn_id).0)
        .collect();
    assert_eq!(sessions, vec![first], "{:?}", bounded.hits);

    // The default is no bound at all, so every existing caller is untouched.
    assert_eq!(request.before_turn_id, None);
}

/// One session of hand-written records with the timestamps the test chose.
///
/// [`Bench::archive`] stamps its own clock a second apart, and every replay
/// assertion here is about which side of a decision's wall clock a turn falls
/// on - so the times have to be the test's to set.
fn archive_at(
    bench: &Bench,
    name: &str,
    project: &str,
    session: &str,
    turns: &[(&str, serde_json::Value)],
) {
    let cwd = bench.root.join(project);
    let mut body = String::new();
    for (n, (at, content)) in turns.iter().enumerate() {
        let record = serde_json::json!({
            "parentUuid": null,
            "isSidechain": false,
            "cwd": cwd.to_string_lossy(),
            "sessionId": session,
            "type": "assistant",
            "uuid": format!("{session}-{n}"),
            "timestamp": at,
            "requestId": format!("req_{n}"),
            "message": {"role": "assistant", "model": "claude-opus-5", "content": [content]},
        });
        body.push_str(&record.to_string());
        body.push('\n');
    }
    let path = bench.work.join(name);
    std::fs::write(&path, body).unwrap();
    match ingest::run(&bench.data_dir, &path).unwrap() {
        ingest::Outcome::Committed(_) => {}
        other => panic!("{name}: {other:?}"),
    }
}

/// One logged decision, written straight into the table the drain fills.
///
/// Hand-built because these tests choose the wall clock, the watermark and the
/// refusals - three things the injector reads off a real machine.
#[allow(clippy::too_many_arguments)]
fn decide(
    bench: &Bench,
    session: &str,
    at: &str,
    cwd: &str,
    prompt: &str,
    watermark: i64,
    injected: &[(i64, usize)],
    chars: i64,
    suppressed: &[i64],
) -> i64 {
    let injected: Vec<serde_json::Value> = injected
        .iter()
        .map(|(turn_id, chars)| serde_json::json!({"turn_id": turn_id, "chars": chars}))
        .collect();
    let suppressed: Vec<serde_json::Value> = suppressed
        .iter()
        .map(|turn_id| serde_json::json!({"turn_id": turn_id, "reason": "already_injected"}))
        .collect();
    let conn = bench.conn();
    conn.execute(
        "INSERT INTO decisions (
            session_id, ts, cwd, prompt, watermark_session_no, chars_injected,
            spellings, candidates, injected, suppressed, thresholds
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, '[]', '[]', ?7, ?8, '{}')",
        rusqlite::params![
            session,
            at,
            cwd,
            prompt,
            watermark,
            chars,
            serde_json::to_string(&injected).unwrap(),
            serde_json::to_string(&suppressed).unwrap(),
        ],
    )
    .unwrap();
    conn.last_insert_rowid()
}

/// One label's `(old, new)` out of a replay.
fn movement(replayed: &Replayed, label: &str) -> (usize, usize) {
    let found = replayed
        .labels
        .iter()
        .find(|movement| movement.label == label)
        .unwrap_or_else(|| panic!("{label} is not in the diff: {replayed:?}"));
    (found.old, found.new)
}

/// Replay this store under `thresholds`, through the read-only open the command
/// uses.
fn replayed(bench: &Bench, thresholds: &Thresholds) -> Replayed {
    let store = Store::open_read_only(&bench.data_dir).unwrap();
    replay::replay(&store, &Config::default(), thresholds).unwrap()
}

/// Replaying the shipped thresholds over freshly-written labels moves nothing.
///
/// The zero diff is the whole assertion and it is not vacuous: the counts it
/// compares are non-zero, so a replay that re-extracted a different spelling,
/// searched a different pool or judged by a different rule would show up as
/// movement rather than as an empty answer. This is what makes any diff a
/// later run reports attributable to the change under test.
#[test]
fn replaying_the_shipped_thresholds_moves_nothing() {
    let bench = bench();
    let cwd = bench.project();
    let raw = format!("what changed in {RELATIVE}");

    assert!(
        bench.submit_as(FIXTURE_SESSION, &cwd, &raw).is_some(),
        "the prompt has to inject for there to be a label to reproduce"
    );

    let labelled = bench.pass();
    assert_eq!(labelled.feedback.decisions, 1, "{labelled:?}");
    assert_eq!(labelled.outcomes.count("false positive"), 1, "{labelled:?}");
    assert_eq!(labelled.outcomes.count("wasted budget"), 1, "{labelled:?}");

    let diff = replayed(&bench, &Thresholds::default());
    assert_eq!(diff.decisions, 1, "{diff:?}");
    assert_eq!(diff.changed, Vec::<i64>::new(), "{diff:?}");
    assert_eq!(movement(&diff, "false positive"), (1, 1), "{diff:?}");
    assert_eq!(movement(&diff, "wasted budget"), (1, 1), "{diff:?}");
    assert_eq!(movement(&diff, "hit"), (0, 0), "{diff:?}");
    assert_eq!(movement(&diff, "miss"), (0, 0), "{diff:?}");

    // Determinism: the same store and the same thresholds, twice.
    assert_eq!(replayed(&bench, &Thresholds::default()), diff);
}

/// A turn that sat one place below the rank threshold is injected under a
/// widened one, and the label that would have earned is what the diff reports.
///
/// The decision under test refused everything the default admits - the three
/// suppressions are read off the ranked order the store actually produces, not
/// guessed - so under the shipped numbers it injects nothing and carries no
/// label. Widening the rank by one admits exactly one more turn, and a later
/// turn of the same session names the same file, so that turn is a `hit`.
#[test]
fn a_widened_rank_threshold_moves_a_decision_from_silence_to_a_hit() {
    let bench = bench();
    let session = "55555555-5555-4555-8555-555555555555";
    let project = "project-beta";
    let file = "/code/beta/src/kettle.rs";
    let cwd = bench.root.join(project).to_string_lossy().into_owned();

    archive_at(
        &bench,
        "beta.jsonl",
        project,
        session,
        &[
            ("2026-08-14T10:00:00.000Z", read_call(file)),
            ("2026-08-14T10:01:00.000Z", read_call(file)),
            ("2026-08-14T10:02:00.000Z", read_call(file)),
            ("2026-08-14T10:03:00.000Z", read_call(file)),
            // After the decision below, and what makes an injected turn a hit:
            // the session went back to the same file.
            ("2026-08-14T12:00:00.000Z", read_call(file)),
        ],
    );
    let closed = bench.pass();
    assert_eq!(closed.outcomes.finalized, 2, "{closed:?}");

    // The ranked order this store actually produces, through the same
    // extraction and the same request shape the injector builds.
    let raw = format!("what happened in {file}");
    let (_, candidates) = prompt::candidates(&raw, Some(&cwd), prompt::MAX_CANDIDATES);
    let request = Request::new(
        prompt::query_of(&raw, Some(&cwd)),
        Scope::Directory(bench.root.join(project)),
    )
    .candidates(candidates)
    .excerpts(false)
    .limit(prompt::RANKED);
    let hits = search::run(&bench.conn(), &Config::default(), &request)
        .unwrap()
        .hits;
    assert!(hits.len() >= 4, "{hits:?}");
    for hit in &hits[..4] {
        assert!(
            hit.entity_match.is_some() && hit.entity_count < prompt::CO_OCCURRING,
            "the rank is what admits this hit, so it has to be the only thing \
             that does: {hit:?}"
        );
    }
    let suppressed: Vec<i64> = hits[..prompt::ENTITY_RANK]
        .iter()
        .map(|hit| hit.turn_id)
        .collect();

    let id = decide(
        &bench,
        session,
        "2026-08-14T11:00:00.000Z",
        &cwd,
        &raw,
        bench.watermark(),
        &[],
        0,
        &suppressed,
    );
    let labelled = bench.pass();
    assert!(
        labelled.outcomes.labels.is_empty(),
        "the decision injected nothing, so it carries no label: {labelled:?}"
    );

    // Under the shipped numbers: every eligible turn was refused, so nothing.
    let same = replayed(&bench, &Thresholds::default());
    assert_eq!(same.decisions, 1, "{same:?}");
    assert_eq!(same.changed, Vec::<i64>::new(), "{same:?}");
    assert_eq!(movement(&same, "hit"), (0, 0), "{same:?}");

    // One rank wider, and the turn below the cut is injected and earns a hit.
    let widened = Thresholds {
        entity_rank: prompt::ENTITY_RANK + 1,
        ..Thresholds::default()
    };
    let diff = replayed(&bench, &widened);
    assert_eq!(diff.changed, vec![id], "{diff:?}");
    assert_eq!(movement(&diff, "hit"), (0, 1), "{diff:?}");
    assert_eq!(movement(&diff, "false positive"), (0, 0), "{diff:?}");
    assert_eq!(movement(&diff, "wasted budget"), (0, 0), "{diff:?}");
}

/// A decision is scored against the archive as it stood, so a session
/// ingested after it cannot be offered to it however well it matches.
///
/// The two halves are one test on purpose. Raising the stored watermark and
/// replaying again is what makes the first half a statement about the bound
/// rather than about a prompt that simply matched nothing.
#[test]
fn a_decision_is_never_scored_against_a_session_archived_after_it() {
    let bench = bench();
    let project = "project-gamma";
    let cwd = bench.root.join(project).to_string_lossy().into_owned();
    let earlier = "66666666-6666-4666-8666-666666666666";
    let later = "77777777-7777-4777-8777-777777777777";
    let file = "/code/gamma/src/beacon.rs";

    // The session the decision belongs to, holding nothing that matches.
    archive_at(
        &bench,
        "gamma-one.jsonl",
        project,
        earlier,
        &[(
            "2026-08-14T10:00:00.000Z",
            read_call("/code/gamma/src/other.rs"),
        )],
    );
    let watermark = bench.watermark();
    // Archived afterwards, and the only thing in the store that names the file
    // the prompt asks about.
    archive_at(
        &bench,
        "gamma-two.jsonl",
        project,
        later,
        &[("2026-08-14T10:30:00.000Z", read_call(file))],
    );
    assert!(bench.watermark() > watermark, "one session, not two");
    bench.pass();

    let raw = format!("what happened in {file}");
    let id = decide(
        &bench,
        earlier,
        "2026-08-14T11:00:00.000Z",
        &cwd,
        &raw,
        watermark,
        &[],
        0,
        &[],
    );

    let bounded = replayed(&bench, &Thresholds::default());
    assert_eq!(bounded.decisions, 1, "{bounded:?}");
    assert_eq!(
        bounded.changed,
        Vec::<i64>::new(),
        "a turn archived after the decision was offered to it: {bounded:?}"
    );
    assert_eq!(movement(&bounded, "false positive"), (0, 0), "{bounded:?}");

    // The falsifying half: the same prompt, the same store, one integer moved.
    bench
        .conn()
        .execute(
            "UPDATE decisions SET watermark_session_no = ?1 WHERE id = ?2",
            rusqlite::params![bench.watermark(), id],
        )
        .unwrap();
    let unbounded = replayed(&bench, &Thresholds::default());
    assert_eq!(unbounded.changed, vec![id], "{unbounded:?}");
    assert_eq!(
        movement(&unbounded, "false positive"),
        (0, 1),
        "{unbounded:?}"
    );
    assert_eq!(
        movement(&unbounded, "wasted budget"),
        (0, 1),
        "{unbounded:?}"
    );
}

/// How many turns a replay injected across every decision: each one earns
/// exactly one `hit` or one `false positive`.
fn injected_total(replayed: &Replayed) -> (usize, usize) {
    let (hit_old, hit_new) = movement(replayed, "hit");
    let (fp_old, fp_new) = movement(replayed, "false positive");
    (hit_old + fp_old, hit_new + fp_new)
}

/// One session of hand-written records, `type` and `parentUuid` included, at
/// the timestamps the test chose.
///
/// [`archive_at`] writes assistant records only, and a tool result is a `user`
/// record answering one of them. Each entry carries what is particular to its
/// record; this fills in the envelope the session shares.
fn archive_records_at(
    bench: &Bench,
    name: &str,
    project: &str,
    session: &str,
    records: &[(&str, serde_json::Value)],
) {
    let cwd = bench.root.join(project);
    let mut body = String::new();
    for (n, (at, particular)) in records.iter().enumerate() {
        let mut record = serde_json::json!({
            "parentUuid": null,
            "isSidechain": false,
            "cwd": cwd.to_string_lossy(),
            "sessionId": session,
            "uuid": format!("{session}-{n}"),
            "timestamp": at,
        });
        for (key, value) in particular.as_object().expect("a record is an object") {
            record[key] = value.clone();
        }
        body.push_str(&record.to_string());
        body.push('\n');
    }
    let path = bench.work.join(name);
    std::fs::write(&path, body).unwrap();
    match ingest::run(&bench.data_dir, &path).unwrap() {
        ingest::Outcome::Committed(_) => {}
        other => panic!("{name}: {other:?}"),
    }
}

/// Replay credits a decision with the turns the live hook would inject, and a
/// Read result is not one of them.
///
/// The session's only turns naming the file are a Read and the result
/// answering it, written in the shape Claude Code writes a Read result, so the
/// injected total is 1 with the exclusion and 2 without it.
#[test]
fn replay_never_credits_a_tool_result_the_hook_refuses() {
    let bench = bench();
    let session = "99999999-9999-4999-8999-999999999999";
    let project = "project-epsilon";
    let file = "/code/epsilon/src/ledger.rs";
    let cwd = bench.root.join(project).to_string_lossy().into_owned();

    archive_records_at(
        &bench,
        "epsilon.jsonl",
        project,
        session,
        &[
            (
                "2026-08-14T10:00:00.000Z",
                serde_json::json!({
                    "type": "assistant",
                    "requestId": "req_read",
                    "message": {
                        "role": "assistant",
                        "model": "claude-opus-5",
                        "content": [read_call(file)],
                    },
                }),
            ),
            (
                "2026-08-14T10:00:30.000Z",
                serde_json::json!({
                    "type": "user",
                    "parentUuid": format!("{session}-0"),
                    "message": {"role": "user", "content": [{
                        "type": "tool_result",
                        "tool_use_id": "toolu_read",
                        "content": "     1\tpub struct Ledger;\n",
                    }]},
                    "toolUseResult": {
                        "type": "text",
                        "file": {
                            "content": "pub struct Ledger;\n",
                            "filePath": file,
                            "numLines": 1,
                            "startLine": 1,
                            "totalLines": 1,
                        },
                    },
                }),
            ),
        ],
    );
    let closed = bench.pass();
    assert_eq!(closed.outcomes.finalized, 2, "{closed:?}");

    let result: i64 = bench
        .conn()
        .query_row(
            "SELECT id FROM turns WHERE uuid = ?1 AND record_type = 'user' AND is_typed = 0",
            [format!("{session}-1")],
            |r| r.get(0),
        )
        .unwrap();

    // The premise: the result turn ranks inside the top three with an entity
    // match, through the request shape the injector builds.
    let raw = format!("what happened in {file}");
    let (_, candidates) = prompt::candidates(&raw, Some(&cwd), prompt::MAX_CANDIDATES);
    let request = Request::new(
        prompt::query_of(&raw, Some(&cwd)),
        Scope::Directory(bench.root.join(project)),
    )
    .candidates(candidates)
    .excerpts(false)
    .limit(prompt::RANKED);
    let hits = search::run(&bench.conn(), &Config::default(), &request)
        .unwrap()
        .hits;
    let rank = hits
        .iter()
        .position(|hit| hit.turn_id == result)
        .unwrap_or_else(|| panic!("the result turn is not ranked: {hits:?}"));
    assert!(rank < prompt::ENTITY_RANK, "ranked {rank}: {hits:?}");
    assert!(hits[rank].entity_match.is_some(), "{hits:?}");

    decide(
        &bench,
        session,
        "2026-08-14T11:00:00.000Z",
        &cwd,
        &raw,
        bench.watermark(),
        &[],
        0,
        &[],
    );
    bench.pass();

    let live = prompt::would_fire(
        &bench.data_dir,
        &Config::default(),
        &Payload {
            session_id: Some("99999999-0000-4000-8000-000000000001"),
            transcript_path: None,
            cwd: Some(&cwd),
            prompt: Some(&raw),
            source: None,
        },
    );
    let diff = replayed(&bench, &Thresholds::default());
    assert_eq!(diff.decisions, 1, "{diff:?}");
    assert_eq!(injected_total(&diff).1, 1, "{diff:?}");
    assert_eq!(injected_total(&diff).1, live.hits.len(), "{live:?}");
}

/// Under a `prompt_chars` too small for the frame the live hook hands over
/// nothing, and replay credits nothing either.
///
/// One Read naming the file, replayed at the default budget and at 200, with
/// the budget loaded from `terminus.toml` the way the binary loads it. Each
/// replay matches what `prompt::would_fire` gives under the same config.
#[test]
fn replay_credits_nothing_when_the_budget_cannot_hold_the_frame() {
    let bench = bench();
    let session = "99999999-9999-4999-8999-999999999998";
    let project = "project-zeta";
    let file = "/code/zeta/src/ledger.rs";
    let cwd = bench.root.join(project).to_string_lossy().into_owned();

    archive_records_at(
        &bench,
        "zeta.jsonl",
        project,
        session,
        &[(
            "2026-08-14T10:00:00.000Z",
            serde_json::json!({
                "type": "assistant",
                "requestId": "req_read",
                "message": {
                    "role": "assistant",
                    "model": "claude-opus-5",
                    "content": [read_call(file)],
                },
            }),
        )],
    );
    bench.pass();

    let raw = format!("what happened in {file}");
    decide(
        &bench,
        session,
        "2026-08-14T11:00:00.000Z",
        &cwd,
        &raw,
        bench.watermark(),
        &[],
        0,
        &[],
    );
    bench.pass();

    let small = bench.work.join("config-200");
    std::fs::create_dir_all(&small).unwrap();
    std::fs::write(
        small.join("terminus.toml"),
        "[injection]\nprompt_chars = 200\n",
    )
    .unwrap();
    let small = Config::load_from(&small).unwrap();

    let store = Store::open_read_only(&bench.data_dir).unwrap();
    for (config, expected) in [(Config::default(), 1), (small, 0)] {
        let live = prompt::would_fire(
            &bench.data_dir,
            &config,
            &Payload {
                session_id: Some("99999999-0000-4000-8000-000000000002"),
                transcript_path: None,
                cwd: Some(&cwd),
                prompt: Some(&raw),
                source: None,
            },
        );
        let diff = replay::replay(&store, &config, &Thresholds::default()).unwrap();
        assert_eq!(diff.decisions, 1, "{diff:?}");
        assert_eq!(injected_total(&diff).1, expected, "{diff:?}");
        assert_eq!(injected_total(&diff).1, live.hits.len(), "{live:?}");
    }
}

/// A replay fills the cap from below the refused turns (#81).
///
/// Five turns, each naming both files, so the shipped thresholds admit every
/// one wherever it ranks. The same prompt twice under one session: the second
/// refuses the three turns the first injected, ranked ahead of the two that
/// remain, and fires on those. Replaying the hook's own records must credit
/// the second decision with two turns, not none (the cap taken before the
/// refusals) and not three (the refusals ignored).
#[test]
fn replay_credits_the_turns_the_hook_fired_when_stored_refusals_rank_ahead_of_the_cap() {
    let bench = bench();
    let project = "project-zeta";
    let (one, two) = ("/code/zeta/src/anvil.rs", "/code/zeta/src/bellows.rs");
    let cwd = bench.root.join(project).to_string_lossy().into_owned();

    let turns: Vec<(String, serde_json::Value)> = (0..5)
        .map(|n| {
            (
                format!("2026-08-14T10:0{n}:00.000Z"),
                serde_json::json!({
                    "type": "assistant",
                    "requestId": format!("req_{n}"),
                    "message": {
                        "role": "assistant",
                        "model": "claude-opus-5",
                        "content": [read_call(one), read_call(two)],
                    },
                }),
            )
        })
        .collect();
    let records: Vec<(&str, serde_json::Value)> = turns
        .iter()
        .map(|(at, record)| (at.as_str(), record.clone()))
        .collect();
    archive_records_at(
        &bench,
        "zeta.jsonl",
        project,
        "66666666-6666-4666-8666-666666666666",
        &records,
    );

    let raw = format!("what changed in {one} and {two}");
    assert!(bench.submit_as(FIXTURE_SESSION, &cwd, &raw).is_some());
    assert!(bench.submit_as(FIXTURE_SESSION, &cwd, &raw).is_some());

    // The premise, read off the hook's own records before the pass drains them.
    let records: Vec<Decision> = bench
        .records()
        .into_iter()
        .filter(|record| record.prompt == raw)
        .collect();
    assert_eq!(records.len(), 2, "{records:?}");
    let (first, second) = (&records[0], &records[1]);
    assert_eq!(first.injected.len(), prompt::MAX_TURNS, "{first:?}");
    assert!(!second.injected.is_empty(), "{second:?}");
    assert!(second.injected.len() < prompt::MAX_TURNS, "{second:?}");
    let given: Vec<i64> = first.injected.iter().map(|shown| shown.turn_id).collect();
    let refused: Vec<i64> = second.suppressed.iter().map(|one| one.turn_id).collect();
    assert_eq!(refused, given, "{second:?}");
    let place = |turn_id: i64| {
        second
            .candidates
            .iter()
            .position(|candidate| candidate.turn_id == turn_id)
            .unwrap_or_else(|| panic!("{turn_id} is not a candidate: {second:?}"))
    };
    let last_refused = refused.iter().map(|turn_id| place(*turn_id)).max().unwrap();
    let first_fired = second
        .injected
        .iter()
        .map(|shown| place(shown.turn_id))
        .min()
        .unwrap();
    assert!(last_refused < first_fired, "{second:?}");

    let labelled = bench.pass();
    assert_eq!(labelled.feedback.decisions, 2, "{labelled:?}");

    let diff = replayed(&bench, &Thresholds::default());
    assert_eq!(diff.decisions, 2, "{diff:?}");
    assert_eq!(diff.changed, Vec::<i64>::new(), "{diff:?}");
    let credited = first.injected.len() + second.injected.len();
    assert_eq!(injected_total(&diff), (credited, credited), "{diff:?}");
}

/// A search that fails is an error to a replay, not a silent decision.
///
/// Scored as silence it would show up as every label moving, which reads as a
/// finding about the thresholds. `turns_fts` is dropped through a writable
/// connection after the session is closed, so the store still opens and every
/// other table still answers.
#[test]
fn a_replay_whose_search_fails_returns_the_error() {
    let bench = bench();
    let session = "77777777-7777-4777-8777-777777777777";
    let project = "project-eta";
    let file = "/code/eta/src/gantry.rs";
    let cwd = bench.root.join(project).to_string_lossy().into_owned();

    archive_at(
        &bench,
        "eta.jsonl",
        project,
        session,
        &[("2026-08-14T10:00:00.000Z", read_call(file))],
    );
    let closed = bench.pass();
    assert_eq!(closed.outcomes.finalized, 2, "{closed:?}");
    decide(
        &bench,
        session,
        "2026-08-14T11:00:00.000Z",
        &cwd,
        &format!("what happened in {file}"),
        bench.watermark(),
        &[],
        0,
        &[],
    );

    let store = Store::open_read_only(&bench.data_dir).unwrap();
    let diff = replay::replay(&store, &Config::default(), &Thresholds::default()).unwrap();
    assert_eq!(diff.decisions, 1, "{diff:?}");
    drop(store);

    bench.conn().execute_batch("DROP TABLE turns_fts").unwrap();
    let store = Store::open_read_only(&bench.data_dir).unwrap();
    assert!(replay::replay(&store, &Config::default(), &Thresholds::default()).is_err());
}

/// #40: a decision made under the compacted pool replays through the
/// compacted window and its own dropped set, so `compacted_ranked` moves it,
/// and decisions recorded as ordinary or of unknown kind replay as they always
/// have.
///
/// Three decisions alike in everything but `compacted`. Each one's stored
/// `injected` is what the live arm gave it, so the shipped thresholds reproduce
/// every label and any movement is the change under test.
#[test]
fn a_compacted_decision_replays_through_the_compacted_pool() {
    let bench = bench();
    let session = "88888888-8888-4888-8888-888888888888";
    let project = "project-delta";
    let file = "/code/delta/src/anchor.rs";
    let cwd = bench.root.join(project).to_string_lossy().into_owned();

    archive_at(
        &bench,
        "delta.jsonl",
        project,
        session,
        &[
            ("2026-08-14T10:00:00.000Z", read_call(file)),
            ("2026-08-14T10:01:00.000Z", read_call(file)),
            ("2026-08-14T10:02:00.000Z", read_call(file)),
            ("2026-08-14T10:03:00.000Z", read_call(file)),
            ("2026-08-14T12:00:00.000Z", read_call(file)),
        ],
    );
    bench.pass();

    // The ranked order this store produces, read the way the injector reads it.
    let raw = format!("what happened in {file}");
    let (_, candidates) = prompt::candidates(&raw, Some(&cwd), prompt::MAX_CANDIDATES);
    let request = Request::new(
        prompt::query_of(&raw, Some(&cwd)),
        Scope::Directory(bench.root.join(project)),
    )
    .candidates(candidates)
    .excerpts(false)
    .limit(prompt::RANKED);
    let hits = search::run(&bench.conn(), &Config::default(), &request)
        .unwrap()
        .hits;
    let ranked: Vec<i64> = hits.iter().map(|hit| hit.turn_id).collect();
    assert!(ranked.len() >= 4, "{hits:?}");
    // The ordinary arm gives the top three. The compacted one is given only
    // the third, the one turn of the three the compaction dropped.
    let ordinary: Vec<(i64, usize)> = ranked[..prompt::MAX_TURNS]
        .iter()
        .map(|turn_id| (*turn_id, 100))
        .collect();
    let dropped = ranked[2];

    let watermark = bench.watermark();
    let at = "2026-08-14T11:00:00.000Z";
    let compacted = decide(
        &bench,
        session,
        at,
        &cwd,
        &raw,
        watermark,
        &[(dropped, 100)],
        100,
        &[],
    );
    let plain = decide(
        &bench,
        session,
        at,
        &cwd,
        &raw,
        watermark,
        &ordinary,
        300,
        &[],
    );
    let unknown = decide(
        &bench,
        session,
        at,
        &cwd,
        &raw,
        watermark,
        &ordinary,
        300,
        &[],
    );
    let conn = bench.conn();
    conn.execute(
        "UPDATE decisions SET compacted = 1, dropped = ?1 WHERE id = ?2",
        rusqlite::params![format!("[{dropped}]"), compacted],
    )
    .unwrap();
    conn.execute(
        "UPDATE decisions SET compacted = 0, dropped = '[]' WHERE id = ?1",
        [plain],
    )
    .unwrap();
    let kinds: Vec<Option<i64>> = [compacted, plain, unknown]
        .iter()
        .map(|id| {
            conn.query_row("SELECT compacted FROM decisions WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
        })
        .collect();
    assert_eq!(kinds, vec![Some(1), Some(0), None], "the premise");
    bench.pass();

    // The shipped numbers reproduce all three. For the compacted decision that
    // is one injected turn, not three: nothing outside its dropped set got in.
    let shipped = replayed(&bench, &Thresholds::default());
    assert_eq!(shipped.decisions, 3, "{shipped:?}");
    assert_eq!(shipped.changed, Vec::<i64>::new(), "{shipped:?}");
    assert_eq!(injected_total(&shipped), (7, 7), "{shipped:?}");

    // No compacted window at all: the compacted decision is given nothing, and
    // the other two do not notice.
    let closed = Thresholds {
        compacted_ranked: 0,
        ..Thresholds::default()
    };
    let diff = replayed(&bench, &closed);
    assert_eq!(diff.changed, vec![compacted], "{diff:?}");
    assert_eq!(injected_total(&diff), (7, 6), "{diff:?}");
}

// ---------------------------------------------------------------------------
// What the log adds up to
// ---------------------------------------------------------------------------

/// A decision and its labels, written straight into both tables.
///
/// The aggregation is the subject here, so the mix is placed rather than
/// produced: a fixture driven through the labeller would make the expected
/// numbers a second computation of the thing under test, and any drift between
/// them would cancel out instead of failing.
fn logged(
    bench: &Bench,
    prompt: &str,
    chars: i64,
    injected: &[(i64, i64)],
    labels: &[(&str, i64)],
) {
    let conn = bench.conn();
    let document: Vec<serde_json::Value> = injected
        .iter()
        .map(|(turn_id, chars)| serde_json::json!({"turn_id": turn_id, "chars": chars}))
        .collect();
    conn.execute(
        "INSERT INTO decisions (
            session_id, ts, cwd, prompt, watermark_session_no, chars_injected,
            spellings, candidates, injected, suppressed, thresholds
         ) VALUES (?1, '2026-08-14T11:00:00.000Z', '/code', ?2, 1, ?3,
                   '[]', '[]', ?4, '[]', '{}')",
        rusqlite::params![
            FIXTURE_SESSION,
            prompt,
            chars,
            serde_json::to_string(&document).unwrap(),
        ],
    )
    .unwrap();
    let decision = conn.last_insert_rowid();
    for (label, turn_id) in labels {
        conn.execute(
            "INSERT INTO labels (decision_id, turn_id, label, labeled_at)
             VALUES (?1, ?2, ?3, '2026-08-14T12:00:00.000Z')",
            rusqlite::params![decision, (*turn_id >= 0).then_some(*turn_id), label],
        )
        .unwrap();
    }
}

/// A known outcome mix, placed in one store.
///
/// Three decisions: one that injected two turns and was right about one of
/// them, one that injected a turn and was right about nothing, and one non-fire
/// the model then went to recall over.
fn known_mix(bench: &Bench) {
    logged(
        bench,
        "the mixed one",
        100,
        &[(10, 60), (11, 40)],
        &[("hit", 10), ("false positive", 11)],
    );
    logged(
        bench,
        "the wasteful one",
        50,
        &[(12, 50)],
        &[("false positive", 12), ("wasted budget", -1)],
    );
    logged(bench, "the non-fire", 0, &[], &[("miss", -1)]);
}

/// The report's numbers, against a mix a reader can add up by hand.
///
/// Every one of them is written out as a literal rather than derived, which is
/// the whole value of the test: an aggregation asserted against an expression
/// over the same rows agrees with itself however wrong it is.
#[test]
fn the_report_adds_up_the_known_mix() {
    let bench = bench();
    known_mix(&bench);

    let counted = stats::stats(&Store::open_read_only(&bench.data_dir).unwrap()).unwrap();

    // Three prompts, including the one that injected nothing.
    assert_eq!(counted.decisions, 3, "{counted:?}");
    assert_eq!(counted.injected_turns, 3, "{counted:?}");
    assert_eq!(counted.hits, 1, "{counted:?}");
    assert_eq!(counted.false_positives, 2, "{counted:?}");
    assert_eq!(counted.misses, 1, "{counted:?}");
    assert_eq!(counted.wasted_budget, 1, "{counted:?}");
    // 1 hit over 1 + 2 judged turns.
    assert_eq!(counted.precision, Some(1.0 / 3.0), "{counted:?}");
    // 100 + 50 + 0, the emitted totals - not the sum of the turns' shares.
    assert_eq!(counted.chars_injected, 150, "{counted:?}");
    // The one turn that was a hit carried 60 of them.
    assert_eq!(counted.chars_referenced, 60, "{counted:?}");
}

/// #40: compacted decisions are counted apart from ordinary ones, and a
/// decision whose kind was never recorded is in neither count while still being
/// one of `decisions`.
#[test]
fn the_report_counts_compacted_decisions_apart_from_ordinary_ones() {
    let bench = bench();
    known_mix(&bench);
    logged(&bench, "after a compaction", 0, &[], &[]);
    logged(&bench, "logged before the split", 0, &[], &[]);
    let conn = bench.conn();
    for (prompt, compacted) in [
        ("the mixed one", Some(1)),
        ("after a compaction", Some(1)),
        ("the wasteful one", Some(0)),
        ("the non-fire", Some(0)),
        ("logged before the split", None),
    ] {
        conn.execute(
            "UPDATE decisions SET compacted = ?1 WHERE prompt = ?2",
            rusqlite::params![compacted, prompt],
        )
        .unwrap();
    }

    let counted = stats::stats(&Store::open_read_only(&bench.data_dir).unwrap()).unwrap();
    assert_eq!(counted.decisions, 5, "{counted:?}");
    assert_eq!(counted.compacted_decisions, 2, "{counted:?}");
    assert_eq!(counted.ordinary_decisions, 2, "{counted:?}");
    // The rest of the report is the known mix's, untouched by the split.
    assert_eq!(counted.hits, 1, "{counted:?}");
    assert_eq!(counted.chars_injected, 150, "{counted:?}");
}

/// An archive with no labels yet has no precision, and says so rather than
/// reporting zero.
///
/// Zero is the answer "injection never helps", and a store whose sessions are
/// all still open has not said that about anything.
#[test]
fn an_unlabelled_archive_has_no_precision_rather_than_a_precision_of_zero() {
    let bench = bench();
    let counted = stats::stats(&Store::open_read_only(&bench.data_dir).unwrap()).unwrap();

    assert_eq!(counted.decisions, 0, "{counted:?}");
    assert_eq!(counted.precision, None, "{counted:?}");
    assert_eq!(counted.chars_injected, 0, "{counted:?}");
    assert_eq!(counted.chars_referenced, 0, "{counted:?}");

    // One decision, no label: still nothing to be precise about.
    logged(&bench, "not judged yet", 40, &[(10, 40)], &[]);
    let counted = stats::stats(&Store::open_read_only(&bench.data_dir).unwrap()).unwrap();
    assert_eq!(counted.decisions, 1, "{counted:?}");
    assert_eq!(counted.injected_turns, 1, "{counted:?}");
    assert_eq!(counted.precision, None, "{counted:?}");
}
