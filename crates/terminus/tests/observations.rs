//! `terminus observations` at the process boundary: it lists what a finalized
//! session did, with no model and no network on any path.
//!
//! Spawns rather than library calls. `terminus-core`'s `tests/observe.rs`
//! asserts what the facts ARE; what is asserted here is that a real binary,
//! given a real store, writes them inside the `--json` envelope with the exit
//! code the CLI contract promises - and that the two ways this command can have
//! nothing to say (a machine that never ingested, a store older than the table)
//! are answers rather than a SQLite line escaping the envelope.
//!
//! The harness is a deliberate copy of `tests/cli.rs`'s, for the reason
//! `tests/decisions.rs` gives about its own: a shared `mod common` would be a
//! third file to keep in step, and these differ in what they assert.

use std::path::PathBuf;
use std::process::{Command, Output};

use rusqlite::Connection;
use serde_json::Value;
use terminus_core::store::DB_FILE_NAME;

/// The session the transcript below belongs to, and the branch it ran on.
const SESSION: &str = "11111111-1111-4111-8111-111111111111";
const BRANCH: &str = "phase-7";

/// A command with its arguments: `entities` holds `cargo`, so a listing
/// carrying this whole string can only have come off the blob.
const COMMAND: &str = "cargo test -p terminus-core --features testkit";

/// The commit subject, which `parse::Record` has no field for at all.
const SUBJECT: &str = "wire the observation step up";

/// The failure the session hit, as the transcript's own `tool_result` spells it.
const ERROR: &str = "Bash command failed";

/// How long ago the session's first turn was. Older than
/// `feedback::finalize::IDLE_HOURS`, so the pass that archives it also closes
/// it, which is the gate an observation is written behind.
const FIRST_TURN_SECONDS_AGO: i64 = 36_000;

/// Wall-clock seconds between the session's first turn and its last.
const DURATION_SECONDS: i64 = 100;

/// The error, branch and command a transcript is written with.
///
/// Every test but one writes [`ORDINARY`], so the transcripts they ingest stay
/// what they were; the control-character test plants ESC and BEL in each.
struct Words<'a> {
    error: &'a str,
    branch: &'a str,
    command: &'a str,
}

const ORDINARY: Words<'static> = Words {
    error: ERROR,
    branch: BRANCH,
    command: COMMAND,
};

/// A second session, days older than the first, for the `--since` selector to
/// leave alone.
const OLDER_SESSION: &str = "22222222-2222-4222-8222-222222222222";
const OLDER_FIRST_TURN_SECONDS_AGO: i64 = 200_000;

/// The bound between the two sessions' last turns, in seconds ago.
const BETWEEN_SECONDS_AGO: i64 = 100_000;

/// Stored facts no recompute could produce, so a row that was rebuilt and a row
/// that was left alone are distinguishable byte for byte.
const SPOILED: &str = r#"{"this":"was hand-edited and must not survive a rebuild"}"#;

/// Every directory a spawned `terminus` may touch, all of them temporary.
///
/// The config directory and the Claude directory are as load-bearing as the
/// data directory: a spawn that set only `TERMINUS_DATA_DIR` would resolve the
/// developer's real config and walk the live `~/.claude` tree. No test process
/// may resolve a real transcript root.
struct Bench {
    _dir: tempfile::TempDir,
    data_dir: PathBuf,
    /// Holds no `terminus.toml`, so the loader yields defaults.
    config_dir: PathBuf,
    /// `<claude_dir>/projects` is the only tree a spawn can reach.
    claude_dir: PathBuf,
    /// Where the transcript's `cwd` points: somewhere this test owns.
    root: PathBuf,
}

fn bench() -> Bench {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let config_dir = dir.path().join("config");
    let claude_dir = dir.path().join("claude");
    let root = dir.path().join("root");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(claude_dir.join("projects")).unwrap();
    std::fs::create_dir_all(root.join("project-alpha")).unwrap();
    Bench {
        _dir: dir,
        data_dir,
        config_dir,
        claude_dir,
        root,
    }
}

impl Bench {
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_terminus"))
            .args(args)
            .env("TERMINUS_DATA_DIR", &self.data_dir)
            .env("TERMINUS_CONFIG_DIR", &self.config_dir)
            .env("CLAUDE_CONFIG_DIR", &self.claude_dir)
            .output()
            .expect("spawn terminus")
    }

    fn conn(&self) -> Connection {
        Connection::open(self.data_dir.join(DB_FILE_NAME)).unwrap()
    }

    /// Put one transcript into the tree a pass walks, with a chosen clock.
    fn place(&self, session: &str, first_seconds_ago: i64) {
        self.place_with(session, first_seconds_ago, &ORDINARY);
    }

    /// [`Bench::place`], with chosen words.
    fn place_with(&self, session: &str, first_seconds_ago: i64, words: &Words) {
        self.place_as(
            &format!("{session}.jsonl"),
            session,
            first_seconds_ago,
            words,
        );
    }

    /// [`Bench::place_with`], under a chosen file name.
    fn place_as(&self, file: &str, session: &str, first_seconds_ago: i64, words: &Words) {
        let dir = self.claude_dir.join("projects").join("project-alpha");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(file),
            self.transcript(session, first_seconds_ago, words),
        )
        .unwrap();
    }

    /// Archive whatever is in the tree through the binary's own bare `ingest`.
    ///
    /// Bare and not `ingest <path>`: the pass is what runs `feedback::outcomes`
    /// and therefore what sets `session_meta.is_final`, which is the gate the
    /// observation step reads its sessions through.
    fn ingest(&self) {
        let out = self.run(&["ingest"]);
        assert!(
            out.status.success(),
            "the tree pass failed: {}",
            stderr(&out)
        );
    }

    /// The one session every fact assertion in this file is about.
    fn ingest_the_finalized_session(&self) {
        self.place(SESSION, FIRST_TURN_SECONDS_AGO);
        self.ingest();
    }

    /// The `mechanical` column of one session's row, as stored.
    fn stored(&self, session: &str) -> String {
        self.conn()
            .query_row(
                "SELECT o.mechanical FROM observations o WHERE o.session_id = ?1",
                [session],
                |r| r.get(0),
            )
            .unwrap_or_else(|e| panic!("no observation for {session}: {e}"))
    }

    /// Overwrite one session's stored facts with something no recompute could
    /// produce, so "this row was rebuilt" and "this row was left alone" are
    /// distinguishable afterwards.
    fn spoil(&self, session: &str) {
        let changed = self
            .conn()
            .execute(
                "UPDATE observations SET mechanical = ?2 WHERE session_id = ?1",
                rusqlite::params![session, SPOILED],
            )
            .unwrap();
        assert_eq!(changed, 1, "the premise: {session} has a row to spoil");
    }

    /// The file the session's `Edit` touched, spelled the way it is stored.
    fn edited(&self) -> String {
        self.root
            .join("project-alpha/crates/gizmo/lantern.rs")
            .to_string_lossy()
            .into_owned()
    }

    /// One session carrying every fact an observation records: an edit, two
    /// tools, a command with arguments, a failure, a branch, a commit, six
    /// turns and a duration.
    fn transcript(&self, session: &str, first_seconds_ago: i64, words: &Words) -> String {
        let cwd = self
            .root
            .join("project-alpha")
            .to_string_lossy()
            .into_owned();
        let mut body = String::new();
        let mut push = |seconds_ago: i64, n: usize, content: Value, kind: &str, extra: Value| {
            let mut record = serde_json::json!({
                "parentUuid": null,
                "isSidechain": false,
                "cwd": cwd.clone(),
                "sessionId": session,
                "gitBranch": words.branch,
                "type": kind,
                "uuid": format!("{session}-{n}"),
                "timestamp": ts(seconds_ago),
                "message": {"role": if kind == "user" { "user" } else { "assistant" },
                            "model": "claude-opus-5",
                            "content": content},
            });
            if let Value::Object(fields) = extra {
                for (key, value) in fields {
                    record.as_object_mut().unwrap().insert(key, value);
                }
            }
            body.push_str(&record.to_string());
            body.push('\n');
        };
        let first = first_seconds_ago;

        push(
            first,
            0,
            serde_json::json!([{"type": "text", "text": "swap the flicker helper for the steady one"}]),
            "user",
            Value::Null,
        );
        push(
            first - 1,
            1,
            serde_json::json!([{
                "type": "tool_use", "id": "toolu_1", "name": "Edit",
                "input": {"file_path": self.edited(),
                          "old_string": "lanternFlicker(seed)",
                          "new_string": "lanternSteady(seed)"},
            }]),
            "assistant",
            Value::Null,
        );
        push(
            first - 2,
            2,
            serde_json::json!([{
                "type": "tool_use", "id": "toolu_2", "name": "Bash",
                "input": {"command": words.command},
            }]),
            "assistant",
            Value::Null,
        );
        push(
            first - 3,
            3,
            serde_json::json!([{"tool_use_id": "toolu_2", "type": "tool_result",
                                "content": words.error, "is_error": true}]),
            "user",
            serde_json::json!({"toolUseResult": {"stdout": "", "stderr": words.error}}),
        );
        push(
            first - 4,
            4,
            serde_json::json!([{
                "type": "tool_use", "id": "toolu_3", "name": "Bash",
                "input": {"command": format!("git commit -m \"{SUBJECT}\"")},
            }]),
            "assistant",
            Value::Null,
        );
        push(
            first - DURATION_SECONDS,
            5,
            serde_json::json!([{"tool_use_id": "toolu_3", "type": "tool_result",
                                "content": "1 file changed", "is_error": false}]),
            "user",
            Value::Null,
        );
        body
    }
}

/// A UTC timestamp `seconds_ago` from now, in the shape a transcript writes.
///
/// SQLite computes it because SQLite is what the idle rule compares against: a
/// formatter written here could differ from the one under test in exactly the
/// way that would make the comparison pass for the wrong reason.
fn ts(seconds_ago: i64) -> String {
    Connection::open_in_memory()
        .unwrap()
        .query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?1)",
            [format!("-{seconds_ago} seconds")],
            |r| r.get(0),
        )
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The one JSON document a `--json` run wrote to stdout.
fn document(output: &Output) -> Value {
    let text = stdout(output);
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_else(|| panic!("stdout was empty"));
    assert_eq!(
        lines.next(),
        None,
        "stdout carried more than the document: {text:?}"
    );
    serde_json::from_str(first)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {text:?}"))
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("a fact list is an array")
        .iter()
        .map(|item| item.as_str().unwrap_or_default().to_owned())
        .collect()
}

/// Every fact an observation records, through the envelope, exit 0.
#[test]
fn a_finalized_session_is_listed_with_every_obs_01_fact() {
    let bench = bench();
    bench.ingest_the_finalized_session();

    let out = bench.run(&["observations", "--project", "*", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    let value = document(&out);
    assert_eq!(value["command"], "observations");
    assert_eq!(value["ok"], true, "{value}");
    let listed = value["data"]["observations"]
        .as_array()
        .unwrap_or_else(|| panic!("no observations array: {value}"));
    assert_eq!(listed.len(), 1, "{value}");

    let row = &listed[0];
    assert_eq!(row["session_id"], SESSION, "{row}");
    assert!(row["generated_at"].is_string(), "{row}");
    // The summary half is gone from the row, not left behind as nulls.
    for column in [
        "status",
        "model",
        "prompt_version",
        "topic",
        "outcome",
        "decisions",
        "learned",
        "unresolved",
        "raw",
        "tokens",
    ] {
        assert!(
            row.get(column).is_none(),
            "{column} is still in the row: {row}"
        );
    }

    let facts = &row["mechanical"];
    assert!(
        facts.is_object(),
        "the stored document came back as a string: {row}"
    );
    assert!(
        strings(&facts["files_modified"]).contains(&bench.edited()),
        "the edited file is not on the modified list: {facts}"
    );
    let tools = strings(&facts["tools"]);
    assert!(tools.contains(&"Edit".to_owned()), "{facts}");
    assert!(tools.contains(&"Bash".to_owned()), "{facts}");
    assert!(
        strings(&facts["commands"]).contains(&COMMAND.to_owned()),
        "the command lost its arguments: {facts}"
    );
    assert!(
        strings(&facts["errors"]).iter().any(|e| e.contains(ERROR)),
        "no error came back: {facts}"
    );
    assert_eq!(
        strings(&facts["commits"]),
        vec![SUBJECT.to_owned()],
        "{facts}"
    );
    assert_eq!(facts["branch"], BRANCH, "{facts}");
    assert_eq!(facts["turns"], 6, "{facts}");
    assert_eq!(facts["duration_seconds"], DURATION_SECONDS, "{facts}");
    assert_eq!(facts["compactions"], 0, "{facts}");

    // And the same facts a person sees, on stdout, without the flag.
    let human = bench.run(&["observations", "--project", "*"]);
    assert_eq!(human.status.code(), Some(0), "{}", stderr(&human));
    let text = stdout(&human);
    for expected in [BRANCH, COMMAND, SUBJECT, ERROR, "6 turn(s)", "1m 40s"] {
        assert!(
            text.contains(expected),
            "the human listing never names {expected:?}: {text}"
        );
    }
    assert!(text.contains(&bench.edited()), "{text}");
}

/// A machine that has never ingested: an empty answer with a reason, exit 0,
/// and not one byte created where the store would go.
#[test]
fn an_empty_data_directory_is_a_reason_and_creates_nothing() {
    let bench = bench();

    let out = bench.run(&["observations", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    let value = document(&out);
    assert_eq!(value["command"], "observations");
    assert_eq!(value["ok"], true, "{value}");
    assert!(
        value["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("no terminus store")),
        "{value}"
    );
    assert_eq!(
        value["data"]["observations"],
        serde_json::json!([]),
        "{value}"
    );

    assert!(
        !bench.data_dir.exists(),
        "a read created the data directory"
    );
}

/// `--since` rebuilds the rows after the bound and leaves every earlier
/// row byte for byte what it was.
///
/// Both rows are spoiled first, so "the earlier row still holds the hand-edited
/// bytes" is a clause that can fail: a regenerate that ignored its selector
/// would rewrite both and this would catch it, and one that selected nothing
/// would leave both spoiled and the first assertion would catch that.
#[test]
fn regenerate_rebuilds_the_selected_rows_and_leaves_the_rest_untouched() {
    let bench = bench();
    bench.place(SESSION, FIRST_TURN_SECONDS_AGO);
    bench.place(OLDER_SESSION, OLDER_FIRST_TURN_SECONDS_AGO);
    bench.ingest();

    bench.spoil(SESSION);
    bench.spoil(OLDER_SESSION);

    let since = ts(BETWEEN_SECONDS_AGO);
    let out = bench.run(&["observations", "regenerate", "--since", &since, "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    let value = document(&out);
    assert_eq!(value["command"], "observations regenerate", "{value}");
    assert_eq!(value["ok"], true, "{value}");
    let data = &value["data"];
    assert_eq!(data["since"], since.as_str(), "{data}");
    assert_eq!(data["selected"], 1, "{data}");
    assert_eq!(data["regenerated"], 1, "{data}");
    assert_eq!(data["notes"], serde_json::json!([]), "{data}");

    let rebuilt: Value = serde_json::from_str(&bench.stored(SESSION)).unwrap();
    assert!(
        strings(&rebuilt["commands"]).contains(&COMMAND.to_owned()),
        "the selected row was not recomputed: {rebuilt}"
    );
    assert_eq!(
        bench.stored(OLDER_SESSION),
        SPOILED,
        "a row outside the selector was rewritten"
    );
}

/// The two-word command's misuse arm: an unknown flag and an unknown second
/// word both exit 2 with nothing on stdout.
///
/// The second word matters more than the flag. `dispatch` matches single-word
/// names, so a `observations` that did not consume its own second word would
/// answer `no-such-verb` with a full listing and exit 0.
#[test]
fn an_unknown_flag_and_an_unknown_verb_are_both_misuse() {
    let bench = bench();
    bench.ingest_the_finalized_session();

    for argv in [
        vec!["observations", "regenerate", "--definitely-not-a-flag"],
        vec!["observations", "no-such-verb"],
        vec!["observations", "no-such-verb", "--json"],
        vec!["observations", "--definitely-not-a-flag"],
        // The verb comes first or not at all, so this is misuse rather than one
        // of the two commands chosen silently.
        vec!["observations", "--json", "regenerate"],
    ] {
        let out = bench.run(&argv);
        assert_eq!(
            out.status.code(),
            Some(2),
            "`{}` should be misuse: {}",
            argv.join(" "),
            stderr(&out)
        );
        assert_eq!(
            stdout(&out),
            "",
            "`{}` printed to stdout on misuse",
            argv.join(" ")
        );
    }
}

/// A malformed `--since` is misuse, not a plausible wrong set rebuilt in
/// silence: every string orders against every stored timestamp, so an
/// unvalidated bound would compare cleanly and report success.
#[test]
fn a_malformed_since_is_misuse_and_rebuilds_nothing() {
    let bench = bench();
    bench.ingest_the_finalized_session();
    bench.spoil(SESSION);

    // The second is well shaped and no day anyone lived through (#24).
    for since in ["last tuesday", "2026-02-30"] {
        let out = bench.run(&["observations", "regenerate", "--since", since]);
        assert_eq!(out.status.code(), Some(2), "{since}: {}", stderr(&out));
        assert_eq!(stdout(&out), "", "{since}");
        assert!(
            stderr(&out).contains("--since"),
            "{since}: {}",
            stderr(&out)
        );
        assert_eq!(
            bench.stored(SESSION),
            SPOILED,
            "a refused bound {since:?} still wrote"
        );
    }
}

/// #24: an impossible `--since` is misuse with no store as well, because the
/// bound is checked while the arguments are read.
#[test]
fn an_impossible_since_is_misuse_with_no_store() {
    let bench = bench();

    let out = bench.run(&["observations", "regenerate", "--since", "2026-02-30"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert_eq!(stdout(&out), "");
    assert!(stderr(&out).contains("--since"), "{}", stderr(&out));
    assert!(
        !bench.data_dir.exists(),
        "a refused command created the data directory"
    );
}

/// ESC and BEL archived in an error, a branch and a command print as `\u001b`
/// and `\u0007` in the human listing, and `--json` still carries the
/// characters themselves (#63).
///
/// Planted through serde_json, so the transcript holds the JSON escapes the way
/// Claude Code writes them rather than raw bytes no JSON parser would accept.
///
/// The file name carries them too: a bare `ingest` admits any `agent-*.jsonl`
/// name, so a sidecar name holding a control is archived and listed.
#[test]
fn archived_control_characters_print_escaped_in_the_listing() {
    let bench = bench();
    let words = Words {
        error: "Bash \u{1b}command\u{07} failed",
        branch: "phase\u{1b}seven\u{07}",
        command: "printf '\u{1b}]0;title\u{07}'",
    };
    bench.place_as(
        "agent-\u{1b}planted\u{07}.jsonl",
        SESSION,
        FIRST_TURN_SECONDS_AGO,
        &words,
    );
    bench.ingest();

    // `--json` still carries the raw characters.
    let value = document(&bench.run(&["observations", "--project", "*", "--json"]));
    let facts = &value["data"]["observations"][0]["mechanical"];
    assert!(
        strings(&facts["errors"])
            .iter()
            .any(|e| e.contains('\u{1b}') && e.contains('\u{07}')),
        "{value}"
    );

    let out = bench.run(&["observations", "--project", "*"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        !out.stdout.iter().any(|b| *b == 0x1b || *b == 0x07),
        "the listing wrote ESC or BEL to the terminal:\n{:?}",
        stdout(&out)
    );
    let text = stdout(&out);
    let header = text.lines().next().unwrap_or_default();
    assert!(
        header.contains("phase\\u001bseven\\u0007"),
        "the branch is not escaped: {text}"
    );
    assert!(
        header.contains("agent-\\u001bplanted\\u0007.jsonl"),
        "the file name is not escaped: {text}"
    );
    for (label, escaped) in [
        ("errors", "Bash \\u001bcommand\\u0007 failed"),
        ("commands", "printf '\\u001b]0;title\\u0007'"),
    ] {
        let line = text
            .lines()
            .find(|line| line.trim_start().starts_with(label))
            .unwrap_or_else(|| panic!("no {label} line: {text}"));
        assert!(line.contains(escaped), "{label} lacks {escaped}: {line}");
    }
}

/// Two finalized sessions in two projects: [`SESSION`] stays in `project-alpha`
/// and [`OLDER_SESSION`] is moved to `project-beta` once both are archived.
/// Returns the two project keys.
fn two_projects(bench: &Bench) -> (String, String) {
    bench.place(SESSION, FIRST_TURN_SECONDS_AGO);
    bench.place(OLDER_SESSION, OLDER_FIRST_TURN_SECONDS_AGO);
    bench.ingest();
    let alpha = bench
        .root
        .join("project-alpha")
        .to_string_lossy()
        .into_owned();
    let beta = bench
        .root
        .join("project-beta")
        .to_string_lossy()
        .into_owned();
    let moved = bench
        .conn()
        .execute(
            "UPDATE session_meta SET project = ?1, project_pre_worktree = ?1
             WHERE session_key LIKE ?2",
            rusqlite::params![beta, format!("%{OLDER_SESSION}.jsonl")],
        )
        .unwrap();
    assert_eq!(moved, 1, "the premise: the older session has a meta row");
    (alpha, beta)
}

/// The session ids `terminus observations --json <args>` lists, in order.
fn listed_sessions(bench: &Bench, project: &str) -> Vec<String> {
    let out = bench.run(&["observations", "--project", project, "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let value = document(&out);
    value["data"]["observations"]
        .as_array()
        .unwrap_or_else(|| panic!("no observations array: {value}"))
        .iter()
        .map(|row| row["session_id"].as_str().unwrap().to_owned())
        .collect()
}

fn observation_rows(bench: &Bench) -> i64 {
    bench
        .conn()
        .query_row("SELECT count(*) FROM observations", [], |r| r.get(0))
        .unwrap()
}

/// A project excluded after its session was archived drops out of `*`, and the
/// row stays in the table: exclusion hides, it does not delete.
#[test]
fn an_excluded_projects_observation_is_not_listed() {
    let bench = bench();
    let (_, beta) = two_projects(&bench);
    let mut before = listed_sessions(&bench, "*");
    before.sort();
    assert_eq!(
        before,
        vec![SESSION, OLDER_SESSION],
        "the control: both are listed before the exclusion"
    );

    std::fs::write(
        bench.config_dir.join("terminus.toml"),
        format!("exclude = [{beta:?}]\n"),
    )
    .unwrap();

    assert_eq!(listed_sessions(&bench, "*"), vec![SESSION]);
    assert_eq!(observation_rows(&bench), 2, "the excluded row was deleted");
}

/// Naming a project lists only that project's observation.
#[test]
fn a_named_project_lists_only_its_observation() {
    let bench = bench();
    let (alpha, beta) = two_projects(&bench);

    assert_eq!(listed_sessions(&bench, &alpha), vec![SESSION]);
    assert_eq!(listed_sessions(&bench, &beta), vec![OLDER_SESSION]);
}

/// Excluding `/` reads nothing, whatever the table holds.
#[test]
fn excluding_the_root_lists_no_observation() {
    let bench = bench();
    two_projects(&bench);
    std::fs::write(
        bench.config_dir.join("terminus.toml"),
        "exclude = [\"/\"]\n",
    )
    .unwrap();

    assert!(listed_sessions(&bench, "*").is_empty());
    assert_eq!(observation_rows(&bench), 2, "the rows were deleted");
}
