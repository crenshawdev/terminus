//! What injection refuses to say twice.
//!
//! At the process boundary, like `tests/prompt.rs` and for the same reason: the
//! property under test is what the harness receives, and "the second prompt
//! wrote nothing" is a claim about bytes on a pipe. What it *chose* is asserted
//! in `terminus-core`; what is here is the answer Claude Code actually gets,
//! plus the file a person can open afterwards to see why.
//!
//! The three suppressions fail in three different ways, so each gets a test and
//! each gets a control that fires. A suppression test with no control is
//! indistinguishable from a retrieval that never worked - the whole feature can
//! be silent for free.
//!
//! Every spawn sets `TERMINUS_DATA_DIR`, `TERMINUS_CONFIG_DIR` **and**
//! `CLAUDE_CONFIG_DIR` at temporary directories: every hook spawns a bare
//! `terminus ingest` of its own, which walks the *configured* roots, so a spawn
//! that set only the data directory would walk the developer's live `~/.claude`
//! tree.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use terminus_core::testkit;

/// The fixture whose `Edit` stores an absolute path under `project-alpha`, and
/// the relative spelling of that same file.
const FIXTURE: &str = "session-edits.jsonl";
const RELATIVE: &str = "crates/gizmo/lantern.rs";

/// A transcript path that names no file: what a payload carries when the
/// session's own file is not the point of the test.
///
/// Not an empty string and not a fabricated absolute path, but a name under the
/// bench's own work directory - a path that cannot canonicalize is exactly the
/// case that suppresses nothing, and this keeps that case honest without
/// reaching outside the temporary tree.
const ABSENT: &str = "no-such-session.jsonl";

/// The file the compacted session's two tool turns both name, and the symbol
/// only the preserved one carries.
const GADGET: &str = "crates/gizmo/gadget.rs";
const SYMBOL: &str = "gadgetSpin";

/// The archived compaction: where it is, and the two turns the tests are about.
struct Compacted {
    path: PathBuf,
    /// The turn `preservedMessages.uuids` leaves out.
    fell_out: i64,
    /// The turn it names, which outranks the other and is never injected.
    preserved: i64,
}

struct Bench {
    _dir: tempfile::TempDir,
    data_dir: PathBuf,
    work: PathBuf,
    config_dir: PathBuf,
    claude_dir: PathBuf,
    root: PathBuf,
}

fn bench() -> Bench {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let work = dir.path().join("work");
    let config_dir = dir.path().join("config");
    let claude_dir = dir.path().join("claude");
    let root = dir.path().join("root");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(claude_dir.join("projects")).unwrap();
    Bench {
        _dir: dir,
        data_dir,
        work,
        config_dir,
        claude_dir,
        root,
    }
}

impl Bench {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_terminus"));
        command
            .args(args)
            .current_dir(&self.work)
            .env("TERMINUS_DATA_DIR", &self.data_dir)
            .env("TERMINUS_CONFIG_DIR", &self.config_dir)
            .env("CLAUDE_CONFIG_DIR", &self.claude_dir)
            .env(
                testkit::INJECT_DEADLINE_ENV,
                testkit::CONTENT_INJECT_DEADLINE_MS,
            );
        command
    }

    /// Archive the rooted fixture through the binary's own ingest path, to
    /// completion, and answer with the transcript the archive now keys on.
    ///
    /// Before any hook runs, always: a hook spawns a detached ingest of its
    /// own, and an explicit ingest racing that one for the lock would answer
    /// `LockHeld` and archive nothing at all.
    fn ingest_fixture(&self) -> PathBuf {
        let path = testkit::copy_rooted_fixture_into(FIXTURE, &self.work, &self.root);
        self.ingest(&path);
        path
    }

    fn ingest(&self, path: &Path) {
        let out = self
            .command(&["ingest", path.to_str().unwrap()])
            .output()
            .expect("spawn the ingest");
        assert!(
            out.status.success(),
            "ingest {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The project directory the fixture's `cwd` names.
    fn project(&self) -> PathBuf {
        testkit::fixture_project(FIXTURE, &self.root)
    }

    /// Write one session of assistant records into the same project and archive
    /// it, at timestamps later than the fixture's so it is the LAST session.
    fn archive(&self, name: &str, day: &str, records: Vec<Value>) -> PathBuf {
        let session = session_id(name);
        let mut body = String::new();
        for (n, message) in records.into_iter().enumerate() {
            let record = serde_json::json!({
                "parentUuid": null,
                "isSidechain": false,
                "cwd": self.project().to_string_lossy(),
                "sessionId": session,
                "type": message["role"],
                "uuid": format!("{session}-{n}"),
                "timestamp": format!("{day}T10:{:02}:00.000Z", n),
                "requestId": format!("req_{n}"),
                "message": message,
            });
            body.push_str(&record.to_string());
            body.push('\n');
        }
        let path = self.work.join(name);
        std::fs::write(&path, body).unwrap();
        self.ingest(&path);
        path
    }

    /// A session that has just been compacted, archived: three turns and the
    /// `compact_boundary` record saying which of them survived.
    ///
    /// The two tool turns name one file, and only the LATER one is preserved -
    /// so the turn the compaction dropped is the earlier one, and a reading
    /// that took "everything the prompt matches" or "everything still in the
    /// session" would return the preserved turn instead and be caught.
    fn compacted(&self) -> Compacted {
        self.compacted_with(true)
    }

    /// [`Bench::compacted`], with the boundary record's `uuid` left off when
    /// `boundary_uuid` is false, so the boundary is not a turn (#17).
    fn compacted_with(&self, boundary_uuid: bool) -> Compacted {
        const SESSION: &str = "dddddddd-0000-4000-8000-000000000000";
        let uuid = |n: usize| format!("{SESSION}-{n}");
        let gadget = self.project().join(GADGET);
        let gadget = gadget.to_str().unwrap().to_owned();

        let mut records = [
            serde_json::json!({
                "type": "user",
                "uuid": uuid(0),
                "message": {"role": "user", "content": [
                    {"type": "text", "text": "keep going until the context runs out"}
                ]},
            }),
            // Dropped: the model no longer has this, and it is what the prompt
            // after the compaction should be given back.
            serde_json::json!({
                "type": "assistant",
                "uuid": uuid(1),
                "message": {"role": "assistant", "model": "claude-opus-5", "content": [
                    {"type": "tool_use", "id": "toolu_g1", "name": "Read",
                     "input": {"file_path": gadget}}
                ]},
            }),
            // Preserved: two entities against the prompt's one, so it outranks
            // the dropped turn and must STILL never be injected.
            serde_json::json!({
                "type": "assistant",
                "uuid": uuid(2),
                "message": {"role": "assistant", "model": "claude-opus-5", "content": [
                    {"type": "tool_use", "id": "toolu_g2", "name": "Edit", "input": {
                        "file_path": gadget,
                        "old_string": format!("    let spin = {SYMBOL}(seed);"),
                        "new_string": "    let spin = gadgetHold(seed);",
                    }}
                ]},
            }),
            serde_json::json!({
                "type": "system",
                "subtype": "compact_boundary",
                "uuid": uuid(3),
                "content": "Conversation compacted",
                "level": "info",
                "compactMetadata": {
                    "trigger": "auto",
                    "preTokens": 45500,
                    "postTokens": 7436,
                    "cumulativeDroppedTokens": 38064,
                    "durationMs": 45468,
                    "preservedSegment": {
                        "headUuid": uuid(0),
                        "anchorUuid": uuid(2),
                        "tailUuid": uuid(2),
                    },
                    "preservedMessages": {
                        "anchorUuid": uuid(2),
                        "uuids": [uuid(2)],
                        "allUuids": [uuid(0), uuid(1), uuid(2)],
                    },
                },
            }),
        ];
        if !boundary_uuid {
            records[3].as_object_mut().unwrap().remove("uuid");
        }

        let mut body = String::new();
        for (n, record) in records.iter_mut().enumerate() {
            let object = record.as_object_mut().unwrap();
            object.insert("parentUuid".into(), Value::Null);
            object.insert("isSidechain".into(), Value::Bool(false));
            object.insert(
                "cwd".into(),
                Value::String(self.project().to_string_lossy().into_owned()),
            );
            object.insert("sessionId".into(), Value::String(SESSION.to_string()));
            object.insert(
                "timestamp".into(),
                Value::String(format!("2026-08-16T11:{n:02}:00.000Z")),
            );
            body.push_str(&record.to_string());
            body.push('\n');
        }

        let path = self.work.join("session-context.jsonl");
        std::fs::write(&path, body).unwrap();
        self.ingest(&path);
        Compacted {
            fell_out: self.turn_of(&uuid(1)),
            preserved: self.turn_of(&uuid(2)),
            path,
        }
    }

    fn store(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.data_dir.join(terminus_core::store::DB_FILE_NAME)).unwrap()
    }

    /// The `turns.id` one archived uuid became.
    fn turn_of(&self, uuid: &str) -> i64 {
        self.store()
            .query_row("SELECT id FROM turns WHERE uuid = ?1", [uuid], |r| r.get(0))
            .unwrap_or_else(|e| panic!("{uuid} is not archived: {e}"))
    }

    /// One hook invocation: the payload on stdin, then EOF, the way Claude Code
    /// writes it.
    fn hook(&self, event: &str, payload: &Value) -> Output {
        let mut child = self
            .command(&["hook", event])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the hook");
        let line = format!("{payload}\n");
        child
            .stdin
            .take()
            .expect("the hook's stdin")
            .write_all(line.as_bytes())
            .expect("write the payload");
        child.wait_with_output().expect("wait for the hook")
    }

    /// One `UserPromptSubmit` under a named session, with a named transcript.
    fn prompt(&self, session: &str, transcript: &Path, prompt: &str) -> Output {
        self.hook(
            "UserPromptSubmit",
            &serde_json::json!({
                "session_id": session,
                "transcript_path": transcript.to_str().unwrap(),
                "cwd": self.project().to_str().unwrap(),
                "hook_event_name": "UserPromptSubmit",
                "prompt": prompt,
            }),
        )
    }

    /// One `SessionStart` under a named session.
    fn session_start(&self, session: &str, source: &str) -> Output {
        self.hook(
            "SessionStart",
            &serde_json::json!({
                "session_id": session,
                "transcript_path": self.work.join(ABSENT).to_str().unwrap(),
                "cwd": self.project().to_str().unwrap(),
                "hook_event_name": "SessionStart",
                "source": source,
            }),
        )
    }

    /// One session's injection scratch, as JSON.
    ///
    /// Read as bytes off the disk and parsed here rather than through
    /// `state::State`: the file must give a reason a person can read,
    /// and a deserializer that maps `"already_injected"` back onto the enum it
    /// came from would pass on a file spelling it `3`.
    fn state(&self, session: &str) -> Value {
        let path = self
            .data_dir
            .join(terminus_core::inject::state::DIR_NAME)
            .join(format!("{session}.json"));
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        serde_json::from_slice(&bytes).expect("the state file is JSON")
    }
}

/// The session id [`Bench::archive`] writes a file's records under, and the
/// prefix of every record uuid inside it.
///
/// A function rather than a `format!` inside `archive`, because a test that
/// resolves one of those records back to its turn id has to name the same uuid
/// the writer used, and two spellings of one formula is how they come apart.
fn session_id(name: &str) -> String {
    format!("{:0>8}-0000-4000-8000-000000000000", name.len())
}

/// A turn that says something and stores nothing: prose, which emits no entity.
fn says(role: &str, text: &str) -> Value {
    serde_json::json!({
        "role": role,
        "model": "claude-opus-5",
        "content": [{"type": "text", "text": text}],
    })
}

/// An `Edit` of one file: the `path` entity a prompt can reach structurally.
///
/// The prose block naming `beaconWaver` sits ahead of the `Edit` because the
/// excerpt window starts at the first query token, and behind the absolute path
/// it falls out of the window once the temp directory's path is long (#46).
fn edits(file: &str) -> Value {
    serde_json::json!({
        "role": "assistant",
        "model": "claude-opus-5",
        "content": [{
            "type": "text",
            "text": "replacing beaconWaver with the steady helper",
        }, {
            "type": "tool_use",
            "id": "toolu_supp01",
            "name": "Edit",
            "input": {
                "file_path": file,
                "old_string": "    let beam = beaconWaver(seed);",
                "new_string": "    let beam = beaconSteady(seed);",
            },
        }],
    })
}

/// A `user` record the harness wrote, not the person: the result of the tool
/// call above it, which is what a real session ends on one time in eight.
///
/// The `tool_result` block in `message.content` is the whole discriminator -
/// no top-level `toolUseResult` key, because the block rule is the one
/// ingest reads and adding the key here would let a test pass against a build
/// that only ever looked at the key.
fn returns(text: &str) -> Value {
    serde_json::json!({
        "role": "user",
        "content": [{
            "type": "tool_result",
            "tool_use_id": "toolu_supp01",
            "content": text,
        }],
    })
}

/// The one JSON object on a hook's stdout, and the context inside it.
fn injected(out: &Output, event: &str) -> String {
    assert!(
        out.status.success(),
        "exited {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_else(|| panic!("nothing on stdout"));
    assert_eq!(lines.next(), None, "more than one object: {text:?}");

    let document: Value =
        serde_json::from_str(first).unwrap_or_else(|e| panic!("not one JSON object ({e}): {text}"));
    let inner = document
        .get("hookSpecificOutput")
        .unwrap_or_else(|| panic!("no hookSpecificOutput: {document}"));
    assert_eq!(
        inner.get("hookEventName").and_then(Value::as_str),
        Some(event),
        "{document}"
    );
    inner
        .get("additionalContext")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("no additionalContext: {document}"))
        .to_owned()
}

/// Nothing at all on stdout, and exit 0.
fn silent(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} exited {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "{what} wrote {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// The turn ids one field of a state file holds.
fn ids(state: &Value, field: &str) -> Vec<i64> {
    state
        .get(field)
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("no {field} array: {state}"))
        .iter()
        .map(|id| id.as_i64().expect("a turn id is an integer"))
        .collect()
}

/// The suppressions recorded, as `(turn_id, reason)`.
fn suppressed(state: &Value) -> Vec<(i64, String)> {
    state
        .get("suppressed")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("no suppressed array: {state}"))
        .iter()
        .map(|entry| {
            (
                entry["turn_id"].as_i64().expect("a turn id"),
                entry["reason"].as_str().expect("a reason").to_owned(),
            )
        })
        .collect()
}

/// End to end: the same entity-bearing prompt twice under one session is
/// answered once, and the file says which turn was held back and why.
#[test]
fn the_same_prompt_twice_in_one_session_is_answered_once() {
    const SESSION: &str = "aaaaaaaa-1111-4000-8000-000000000001";

    let bench = bench();
    bench.ingest_fixture();
    let absent = bench.work.join(ABSENT);
    let asked = format!("what changed in {RELATIVE}");

    let first = injected(&bench.prompt(SESSION, &absent, &asked), "UserPromptSubmit");
    assert!(
        first.contains("lanternFlicker"),
        "the first prompt did not get the edit that stored the path: {first}"
    );

    silent(
        &bench.prompt(SESSION, &absent, &asked),
        "the same prompt again in the same session",
    );

    let state = bench.state(SESSION);
    let injected_ids = ids(&state, "injected");
    assert_eq!(injected_ids.len(), 1, "{state}");
    assert!(
        framed_line(&first, injected_ids[0]),
        "the state file names a turn the injection did not: {first}"
    );
    assert_eq!(
        suppressed(&state),
        vec![(injected_ids[0], "already_injected".to_string())],
        "the suppressed turn and its reason are not in the file: {state}"
    );

    // The control, and the falsifier for the whole file: another session has
    // been given nothing, so the same prompt is answered there.
    let other = injected(
        &bench.prompt("aaaaaaaa-1111-4000-8000-000000000002", &absent, &asked),
        "UserPromptSubmit",
    );
    assert_eq!(other, first, "the suppression is not per session");
}

/// A turn of the session the user is looking at is never injected, and
/// the payload's own `transcript_path` is how that session is recognized.
///
/// The two halves differ in one field. The suppressed run names the transcript
/// the archive keyed the fixture on; the control names a file that is not
/// there, which is the case that suppresses nothing.
#[test]
fn a_turn_of_the_session_on_screen_is_never_injected() {
    const SESSION: &str = "bbbbbbbb-1111-4000-8000-000000000001";

    let bench = bench();
    let transcript = bench.ingest_fixture();
    let asked = format!("what changed in {RELATIVE}");

    silent(
        &bench.prompt(SESSION, &transcript, &asked),
        "a prompt whose only candidate is a turn of its own session",
    );

    let state = bench.state(SESSION);
    assert_eq!(ids(&state, "injected"), Vec::<i64>::new(), "{state}");
    let refused = suppressed(&state);
    assert_eq!(refused.len(), 1, "{state}");
    assert_eq!(refused[0].1, "visible_in_session", "{state}");

    let control = injected(
        &bench.prompt(
            "bbbbbbbb-1111-4000-8000-000000000002",
            &bench.work.join(ABSENT),
            &asked,
        ),
        "UserPromptSubmit",
    );
    assert!(
        framed_line(&control, refused[0].0),
        "the suppressed turn is not the one the same prompt otherwise gets: {control}"
    );
}

/// The third suppression: the resume brief quoted it, so the prompt does
/// not repeat it back.
///
/// The archived session's LAST assistant turn has to be the entity-bearing one,
/// because that is the turn the brief quotes - a fixture whose last turn is
/// prose would make this test pass with the brief carrying nothing at all.
#[test]
fn a_turn_the_brief_already_quoted_is_not_injected_again() {
    const SESSION: &str = "cccccccc-1111-4000-8000-000000000001";

    let bench = bench();
    bench.ingest_fixture();
    let beacon = bench.project().join("crates/gizmo/beacon.rs");
    bench.archive(
        "session-beacon.jsonl",
        "2026-08-15",
        vec![
            says("user", "steady the beacon"),
            edits(beacon.to_str().unwrap()),
        ],
    );

    let brief = injected(&bench.session_start(SESSION, "resume"), "SessionStart");
    assert!(
        brief.contains("beacon"),
        "the brief did not quote the edit, so nothing is being suppressed: {brief}"
    );
    let quoted = ids(&bench.state(SESSION), "brief");
    assert!(!quoted.is_empty(), "the brief recorded no turns");

    let asked = "what changed in crates/gizmo/beacon.rs";
    silent(
        &bench.prompt(SESSION, &bench.work.join(ABSENT), asked),
        "a prompt whose only candidate is a turn the brief quoted",
    );

    let state = bench.state(SESSION);
    let refused = suppressed(&state);
    assert!(
        refused
            .iter()
            .any(|(_, reason)| reason == "carried_by_brief"),
        "no turn was refused for having been in the brief: {state}"
    );
    for (turn_id, _) in &refused {
        assert!(quoted.contains(turn_id), "{turn_id} was not in the brief");
    }

    // The control: a session that never saw the brief is answered.
    let control = injected(
        &bench.prompt(
            "cccccccc-1111-4000-8000-000000000002",
            &bench.work.join(ABSENT),
            asked,
        ),
        "UserPromptSubmit",
    );
    assert!(
        control.contains("beaconWaver"),
        "the prompt does not reach the edit at all: {control}"
    );
}

/// At the process boundary: the state file names the turns the brief actually
/// quoted, though the quoted prompt need not be the session's last `user`
/// record, because the brief quotes only what a person typed.
///
/// The ids travel on the `Quote` that was assembled, so suppressing what the
/// brief quoted takes no separate bookkeeping. That is only worth anything if
/// something can falsify it, which is what this is: the session's LAST `user`
/// record is a tool result and the typed prompt is two turns earlier, so a
/// brief that recorded what it quoted by position rather than by the turn it
/// assembled would write the tool result's id here.
///
/// The control comes first for the reason the whole file states: a brief that
/// rendered no quotation at all would satisfy every `!contains` below.
#[test]
fn the_brief_records_the_typed_turn_it_quoted_and_not_the_tool_result_after_it() {
    const SESSION: &str = "ffffffff-1111-4000-8000-000000000001";
    const NAME: &str = "session-kettle.jsonl";
    /// What the person typed, two records before the end of the session.
    const TYPED: &str = "warm the kettle before the run";
    /// Text only the harness-written record carries, so "the brief did not
    /// quote it" is readable in the prose as well as in the id list.
    const RESULT: &str = "kettleWarmed in 3 files";

    let bench = bench();
    bench.ingest_fixture();
    let kettle = bench.project().join("crates/gizmo/kettle.rs");
    bench.archive(
        NAME,
        "2026-08-17",
        vec![
            says("user", TYPED),
            edits(kettle.to_str().unwrap()),
            returns(RESULT),
        ],
    );
    let uuid = |n: usize| format!("{}-{n}", session_id(NAME));
    let typed = bench.turn_of(&uuid(0));
    let harness = bench.turn_of(&uuid(2));

    let brief = injected(&bench.session_start(SESSION, "resume"), "SessionStart");
    assert!(
        brief.contains(TYPED),
        "the brief did not quote the typed prompt, so nothing is being \
         recorded: {brief}"
    );
    assert!(
        !brief.contains(RESULT),
        "the brief quoted the tool result the harness wrote: {brief}"
    );

    let quoted = ids(&bench.state(SESSION), "brief");
    assert!(
        quoted.contains(&typed),
        "the state file does not name the typed turn the brief quoted: \
         {quoted:?} without {typed}"
    );
    assert!(
        !quoted.contains(&harness),
        "the state file names the tool-result turn the brief never quoted, so \
         the next prompt would refuse to inject a turn the model never saw: \
         {quoted:?} contains {harness}"
    );
}

/// Is this turn's line between the frame's tags, with the closing tag once and
/// last?
///
/// Looked for as a line inside the block rather than as a substring, since
/// header prose of the frame's own would otherwise satisfy a bare `contains`.
fn framed_line(text: &str, turn_id: i64) -> bool {
    use terminus_core::inject::{CLOSE_TAG, OPEN_TAG};
    if text.matches(CLOSE_TAG).count() != 1 || !text.ends_with(&format!("\n{CLOSE_TAG}")) {
        return false;
    }
    let Some(open) = text.find(OPEN_TAG) else {
        return false;
    };
    text[open + OPEN_TAG.len()..text.len() - CLOSE_TAG.len()]
        .lines()
        .any(|line| line.starts_with(&format!("- turn {turn_id} (")))
}

/// Does the injection name this turn?
///
/// The trailing space and bracket matter: `turn 12` is a prefix of `turn 123`,
/// and an assertion that a turn was NOT injected has to be able to tell them
/// apart.
fn names(text: &str, turn_id: i64) -> bool {
    text.contains(&format!("turn {turn_id} ("))
}

/// The prompt after a compaction is answered out of what fell out of the
/// model's context, and the one after that is not.
///
/// Four claims in one test because they are one mechanism: the flag is set, it
/// is spent, it restricts what may be injected while it is set, and it is gone
/// afterwards. Split apart, each half would pass against a build that never
/// restricted anything.
#[test]
fn after_a_compaction_the_next_prompt_draws_from_what_fell_out() {
    const SESSION: &str = "dddddddd-1111-4000-8000-000000000001";
    const CONTROL: &str = "dddddddd-1111-4000-8000-000000000002";
    const RESTRICTED: &str = "dddddddd-1111-4000-8000-000000000003";

    let bench = bench();
    bench.ingest_fixture();
    let compacted = bench.compacted();
    let asked = format!("what happened to {SYMBOL} in {GADGET}");

    // The control first, and it is the falsifier for everything below: with no
    // compaction owed, this prompt reaches BOTH turns and ranks the preserved
    // one first. So the restricted answer cannot be an artifact of a prompt
    // that only ever matched one turn.
    let control = injected(
        &bench.prompt(CONTROL, &bench.work.join(ABSENT), &asked),
        "UserPromptSubmit",
    );
    assert!(
        names(&control, compacted.preserved) && names(&control, compacted.fell_out),
        "the prompt does not reach both turns: {control}"
    );
    assert!(
        control.find(&format!("turn {} (", compacted.preserved))
            < control.find(&format!("turn {} (", compacted.fell_out)),
        "the preserved turn does not outrank the dropped one, so \"never a \
         preserved one even when it matches better\" is untested: {control}"
    );

    injected(&bench.session_start(SESSION, "compact"), "SessionStart");
    assert_eq!(
        bench.state(SESSION)["compaction_owed"],
        Value::Bool(true),
        "a SessionStart whose source is compact left nothing owed"
    );

    let after = injected(
        &bench.prompt(SESSION, &compacted.path, &asked),
        "UserPromptSubmit",
    );
    assert!(
        names(&after, compacted.fell_out),
        "the turn that fell out of context was not offered back: {after}"
    );
    assert!(
        !names(&after, compacted.preserved),
        "a turn still in the model's context was injected: {after}"
    );
    assert_eq!(
        bench.state(SESSION)["compaction_owed"],
        Value::Bool(false),
        "the flag survived the prompt that spent it"
    );

    // The pool really is a restriction: the same flag, a prompt about another
    // session's turn, and nothing comes back - even though that same prompt is
    // answered below once the flag is gone.
    injected(&bench.session_start(RESTRICTED, "compact"), "SessionStart");
    let elsewhere = format!("what changed in {RELATIVE}");
    silent(
        &bench.prompt(RESTRICTED, &compacted.path, &elsewhere),
        "a prompt outside the dropped set while a compaction is owed",
    );

    // And the session that already spent its flag is on the ordinary path
    // again: the same prompt, answered.
    let later = injected(
        &bench.prompt(SESSION, &compacted.path, &elsewhere),
        "UserPromptSubmit",
    );
    assert!(
        later.contains("lanternFlicker"),
        "a later prompt is still restricted to the dropped set: {later}"
    );
}

/// #17's second case: a boundary record with no `uuid` is not a turn, and its
/// compaction is still answered out of what fell out. Before the boundary had a
/// row of its own, `compaction_owed` stuck here and the prompt stayed silent.
#[test]
fn a_boundary_with_no_uuid_still_offers_back_what_fell_out() {
    const SESSION: &str = "dddddddd-2222-4000-8000-000000000001";

    let bench = bench();
    bench.ingest_fixture();
    let compacted = bench.compacted_with(false);
    let asked = format!("what happened to {SYMBOL} in {GADGET}");

    injected(&bench.session_start(SESSION, "compact"), "SessionStart");
    assert_eq!(bench.state(SESSION)["compaction_owed"], Value::Bool(true));

    let after = injected(
        &bench.prompt(SESSION, &compacted.path, &asked),
        "UserPromptSubmit",
    );
    assert!(
        names(&after, compacted.fell_out),
        "the turn that fell out of context was not offered back: {after}"
    );
    assert!(
        !names(&after, compacted.preserved),
        "a turn still in the model's context was injected: {after}"
    );
    assert_eq!(
        bench.state(SESSION)["compaction_owed"],
        Value::Bool(false),
        "the flag survived the prompt that spent it"
    );
}

/// The ingest race, which is the reason the flag persists instead of being read
/// off the store: the ingest that commits the boundary row is running against
/// the prompt that needs it.
///
/// The row is removed rather than the ingest delayed, because what is under
/// test is the reader's behaviour when the row is not there yet, and a test
/// built on a sleep would assert about a scheduler.
#[test]
fn a_compaction_whose_boundary_is_not_committed_yet_keeps_the_debt() {
    const SESSION: &str = "eeeeeeee-1111-4000-8000-000000000001";

    let bench = bench();
    bench.ingest_fixture();
    let compacted = bench.compacted();
    let asked = format!("what happened to {SYMBOL} in {GADGET}");

    let row: (String, i64, Vec<u8>) = bench
        .store()
        .query_row(
            "SELECT session_key, stream_offset, metadata FROM compactions",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .expect("the compacted session archived a boundary");
    bench
        .store()
        .execute("DELETE FROM compactions", [])
        .unwrap();

    injected(&bench.session_start(SESSION, "compact"), "SessionStart");
    silent(
        &bench.prompt(SESSION, &compacted.path, &asked),
        "the first prompt after a compaction whose boundary is not committed",
    );
    assert_eq!(
        bench.state(SESSION)["compaction_owed"],
        Value::Bool(true),
        "the debt was settled against a boundary row that was not there"
    );

    // The ingest lands.
    bench
        .store()
        .execute(
            "INSERT INTO compactions (session_key, stream_offset, metadata) VALUES (?1, ?2, ?3)",
            rusqlite::params![row.0, row.1, row.2],
        )
        .unwrap();

    let after = injected(
        &bench.prompt(SESSION, &compacted.path, &asked),
        "UserPromptSubmit",
    );
    assert!(
        names(&after, compacted.fell_out),
        "the carried debt did not fire on the following prompt: {after}"
    );
    assert!(!names(&after, compacted.preserved), "{after}");
    assert_eq!(bench.state(SESSION)["compaction_owed"], Value::Bool(false));
}

/// A prompt whose search fails injects nothing, exits 0, and still saves the
/// session state: the compaction flag was spent before the search ran, and
/// losing that write would offer the same compaction's turns again.
///
/// `turns_fts` is dropped under the ingest lock. Every hook starts a detached
/// ingest, and a pass that opened the store would create the table again,
/// empty, and turn the failed search into one that finds nothing. Holding the
/// lock until the hook has returned keeps the breakage in place, and the
/// check after it shows the search could only have failed.
#[test]
fn a_prompt_whose_search_fails_is_silent_and_still_saves_the_spent_flag() {
    use std::time::{Duration, Instant};
    use terminus_core::ingest::{self, Attempt};

    const SESSION: &str = "ffffffff-1111-4000-8000-000000000001";

    let bench = bench();
    bench.ingest_fixture();
    let compacted = bench.compacted();
    let asked = format!("what happened to {SYMBOL} in {GADGET}");

    injected(&bench.session_start(SESSION, "compact"), "SessionStart");
    assert_eq!(bench.state(SESSION)["compaction_owed"], Value::Bool(true));

    // The pass the SessionStart hook started may still be running.
    let deadline = Instant::now() + Duration::from_secs(10);
    let lock = loop {
        match ingest::lock::try_acquire(&bench.data_dir).unwrap() {
            Attempt::Acquired(lock) => break lock,
            Attempt::Held if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Attempt::Held => panic!("the ingest the SessionStart started never finished"),
        }
    };

    bench.store().execute_batch("DROP TABLE turns_fts").unwrap();
    silent(
        &bench.prompt(SESSION, &compacted.path, &asked),
        "a prompt whose search failed",
    );

    let missing: i64 = rusqlite::Connection::open_with_flags(
        bench.data_dir.join(terminus_core::store::DB_FILE_NAME),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
    .query_row(
        "SELECT count(*) FROM sqlite_master WHERE name = 'turns_fts'",
        [],
        |r| r.get(0),
    )
    .unwrap();
    assert_eq!(missing, 0, "the search table was rebuilt under the lock");
    drop(lock);

    assert_eq!(
        bench.state(SESSION)["compaction_owed"],
        Value::Bool(false),
        "the arm returned before it saved the state it had changed"
    );
}
