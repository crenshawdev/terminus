//! The opt-in `redact_recall` knob, over the derived projections
//! `recall_search` returns.
//!
//! Every store here is built by the ordinary `ingest::run` path over the whole
//! fixture corpus, and the knob is turned on the only way anything can turn it
//! on: by writing a `terminus.toml` and loading it through `Config::load_from`.
//! That is deliberate rather than incidental. There is no in-memory setter, so
//! a test that could flip the boolean on a `Config` it built would be exercising
//! a path the binary does not have - and the reason the setter is absent is that
//! an environment variable or an in-process toggle is inherited by the hook and
//! by the MCP server, which is the one thing the escape hatch must never be able
//! to do.
//!
//! The sentinels are `tests/fixtures/session-secrets.jsonl`'s, planted for the
//! egress tests, and `tests/fixtures/session-redaction.jsonl`'s keyed ones:
//! unrealistic values, because realistic ones in a public repository trip
//! GitHub push protection.

#![cfg(feature = "testkit")]

use std::path::PathBuf;

use rusqlite::Connection;
use terminus_core::config::{Config, REDACTED};
use terminus_core::inject::{prompt, Payload};
use terminus_core::observe::egress::Redaction;
use terminus_core::recall::{excerpt, search, Query, Request, Response, Scope, EXCERPT_CHARS};
use terminus_core::store::DB_FILE_NAME;
use terminus_core::{ingest, testkit};

/// The `Authorization: Bearer` value planted in `session-secrets.jsonl`.
const AUTHZ_SENTINEL: &str = "sk-VBEGRESS-authz-9f2";

/// The fragment every planted sentinel in that fixture shares.
///
/// Asserted on rather than the individual values because a search returns
/// several turns of that session at once: one surviving sentinel of any shape
/// is a leak, and naming only the one under test would miss it.
const SENTINEL_MARK: &str = "VBEGRESS";

struct Bench {
    _dir: tempfile::TempDir,
    data_dir: PathBuf,
    work: PathBuf,
    root: PathBuf,
}

/// A store with every transcript fixture ingested, built the way
/// `tests/recall.rs` builds one.
fn bench() -> Bench {
    let dir = tempfile::tempdir_in(testkit::temp_root()).unwrap();
    let data_dir = dir.path().join("data");
    let work = dir.path().join("work");
    let root = dir.path().join("root");
    std::fs::create_dir_all(&work).unwrap();

    for fixture in testkit::TRANSCRIPT_FIXTURES {
        let rooted = testkit::ROOTED_FIXTURES.iter().any(|(f, _)| f == fixture);
        let path = if rooted {
            testkit::copy_rooted_fixture_into(fixture, &work, &root)
        } else {
            testkit::copy_fixture_into(fixture, &work)
        };
        match ingest::run(&data_dir, &path).unwrap() {
            ingest::Outcome::Committed(_) => {}
            other => panic!("{fixture}: {other:?}"),
        }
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

    /// A config that has been through a real `terminus.toml`.
    ///
    /// `on = false` writes the table with the key spelled `false` rather than
    /// omitting it, so the two configs differ in exactly one token of one file
    /// and nothing else about how they were built.
    fn config(&self, on: bool) -> Config {
        let dir = self.work.join(format!("config-{on}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("terminus.toml"),
            format!("[privacy]\nredact_recall = {on}\n"),
        )
        .unwrap();
        Config::load_from(&dir).unwrap()
    }

    /// The project one rooted fixture's `cwd` names.
    fn project(&self, fixture: &str) -> Scope {
        Scope::Named(
            testkit::fixture_project(fixture, &self.root)
                .to_string_lossy()
                .into_owned(),
        )
    }

    /// Archive one session the test wrote itself, through the ordinary path.
    fn archive(&self, name: &str, body: &str) {
        let path = self.work.join(name);
        std::fs::write(&path, body).unwrap();
        match ingest::run(&self.data_dir, &path).unwrap() {
            ingest::Outcome::Committed(_) => {}
            other => panic!("{name}: {other:?}"),
        }
    }

    fn search(&self, config: &Config, scope: &Scope, raw: &str) -> Response {
        let request = Request::new(Query::parse(raw), scope.clone());
        search::run(&self.conn(), config, &request).unwrap()
    }
}

/// Every excerpt of a response, joined - which is the whole of what the caller
/// is handed as text.
fn excerpts(response: &Response) -> String {
    assert!(
        !response.hits.is_empty(),
        "the query matched nothing, so there is no projection to be filtered"
    );
    response
        .hits
        .iter()
        .map(|hit| hit.excerpt.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The default, stated as an assertion: with the knob off the archive answers
/// exactly what it holds.
#[test]
fn an_unfiltered_search_returns_the_planted_credential_whole() {
    let bench = bench();
    let scope = bench.project("session-secrets.jsonl");
    let text = excerpts(&bench.search(&bench.config(false), &scope, "gateway"));

    assert!(
        text.contains(AUTHZ_SENTINEL),
        "the default must not filter anything:\n{text}"
    );
}

/// The search excerpt. One token of one config file is the only difference.
#[test]
fn the_knob_takes_every_planted_credential_out_of_the_search_excerpt() {
    let bench = bench();
    let scope = bench.project("session-secrets.jsonl");

    let raw = excerpts(&bench.search(&bench.config(false), &scope, "gateway"));
    let filtered = excerpts(&bench.search(&bench.config(true), &scope, "gateway"));

    // The premise: this query really does return credential-bearing text, so
    // the assertions below are about the filter rather than about a query that
    // stopped matching.
    assert!(raw.contains(AUTHZ_SENTINEL), "{raw}");

    assert!(
        filtered.contains(REDACTED),
        "a filtered excerpt names what went:\n{filtered}"
    );
    for absent in [AUTHZ_SENTINEL, SENTINEL_MARK, "authz"] {
        assert!(
            !filtered.contains(absent),
            "{absent:?} survived into the excerpt:\n{filtered}"
        );
    }
    // The turns are still the same turns: filtering is not a filter on results.
    assert_eq!(
        bench
            .search(&bench.config(true), &scope, "gateway")
            .hits
            .iter()
            .map(|hit| hit.turn_id)
            .collect::<Vec<_>>(),
        bench
            .search(&bench.config(false), &scope, "gateway")
            .hits
            .iter()
            .map(|hit| hit.turn_id)
            .collect::<Vec<_>>()
    );
}

/// The control: a project with nothing credential-shaped in it is untouched in
/// both settings.
///
/// Here because the tolerated failure direction of the rule set is
/// over-matching (`observe::egress`'s module doc), and this phase points those
/// rules at free prose rather than at a request body. If a length floor is low
/// enough to fire on ordinary English, this is where it shows.
#[test]
fn the_knob_leaves_ordinary_prose_exactly_as_it_was() {
    let bench = bench();
    let scope = bench.project("session-recall.jsonl");

    assert_eq!(
        excerpts(&bench.search(&bench.config(true), &scope, "retry budget")),
        excerpts(&bench.search(&bench.config(false), &scope, "retry budget")),
    );
}

/// The filter runs over the FULL projection, before the 240-character window is
/// cut, and this test can tell the two orders apart.
///
/// The turn is built so that the two orderings disagree. Its projection opens
/// with `Authorization: Bearer` and a single unbroken value long enough that the
/// window centred on the query token contains the END of that value and not the
/// `Authorization:` that names it. Filter first and the whole value is gone;
/// window first and the header rule is handed a fragment with no name in it,
/// matches nothing, and the tail of the credential is returned to the model.
///
/// Both premises are asserted before the claim, because either one failing
/// would make the claim true for a reason that has nothing to do with ordering.
#[test]
fn a_credential_whose_name_falls_outside_the_window_is_still_taken() {
    let bench = bench();
    let tail = "VBEGRESS-tail-4c2";
    let value = format!("{}{tail}", "q".repeat(400 - tail.len()));
    let text = format!(
        "Authorization: Bearer {value} zorbfilament is the token this turn is found by, \
         and the rest of this sentence is here only so that the projection runs past the \
         end of the window the excerpt would cut around that word."
    );
    assert!(
        text.chars().count() > EXCERPT_CHARS,
        "the projection has to exceed the window for the ordering to matter"
    );

    let record = serde_json::json!({
        "parentUuid": null,
        "isSidechain": false,
        "cwd": bench.work.join("windowed").to_string_lossy(),
        "sessionId": "aaaaaaaa-1111-4111-8111-111111111111",
        "type": "user",
        "uuid": "aaaaaaaa-0000-4000-8000-000000000001",
        "timestamp": "2026-09-04T10:00:00.000Z",
        "message": {"role": "user", "content": [{"type": "text", "text": text}]},
    });
    bench.archive("session-windowed.jsonl", &format!("{record}\n"));

    let scope = Scope::Everything;
    let raw = excerpts(&bench.search(&bench.config(false), &scope, "zorbfilament"));
    let filtered = excerpts(&bench.search(&bench.config(true), &scope, "zorbfilament"));

    // Premise one: unfiltered, the window really does carry the tail of the
    // credential. Premise two: it really does not carry the name that labels
    // it, so a rule run after the cut has nothing to catch it by.
    assert!(raw.contains(tail), "{raw}");
    assert!(!raw.contains("Authorization"), "{raw}");

    assert!(
        !filtered.contains(SENTINEL_MARK),
        "a credential whose name was cut away survived the filter:\n{filtered}"
    );
}

// ---------------------------------------------------------------------------
// The per-prompt injection, which is the fifth model-facing surface

/// The credential planted on the turn a prompt fires on.
///
/// Its own value rather than the fixture's, because this store is built by this
/// test and the turn has to carry the secret and the entity the prompt matches
/// on at once - which no transcript fixture does.
const PROMPT_SENTINEL: &str = "sk-VBEGRESS-prompt-8d3";

/// Archive one turn that stored a path and quoted a credential, and return the
/// project directory a payload has to carry to reach it.
///
/// An `Edit`'s `file_path` is what makes the turn structurally eligible:
/// `inject::prompt` never injects on a text score, so a turn holding the secret
/// and nothing else would prove nothing about the filter because nothing would
/// ever be injected.
///
/// The prose block naming the credential sits ahead of the `Edit` because the
/// excerpt window starts at the first query token, and behind the absolute path
/// it falls out of the window once the temp directory's path is long (#46).
fn archive_a_prompt_target(bench: &Bench) -> (String, String) {
    let cwd = bench.root.join("project-injected");
    std::fs::create_dir_all(&cwd).unwrap();
    let file = cwd.join("crates/vault/rotate.rs");
    let record = serde_json::json!({
        "parentUuid": null,
        "isSidechain": false,
        "cwd": cwd.to_string_lossy(),
        "sessionId": "bbbbbbbb-2222-4222-8222-222222222222",
        "type": "assistant",
        "uuid": "bbbbbbbb-0000-4000-8000-000000000001",
        "timestamp": "2026-09-04T11:00:00.000Z",
        "requestId": "req_0",
        "message": {"role": "assistant", "model": "claude-opus-5", "content": [{
            "type": "text",
            "text": format!("rotate the vault call off Authorization: Bearer {PROMPT_SENTINEL}"),
        }, {
            "type": "tool_use",
            "id": "toolu_inject01",
            "name": "Edit",
            "input": {
                "file_path": file.to_string_lossy(),
                "old_string": format!("    let call = get(\"Authorization: Bearer {PROMPT_SENTINEL}\");"),
                "new_string": "    let call = get(&header_from_env());",
            },
        }]},
    });
    bench.archive("session-injected.jsonl", &format!("{record}\n"));

    (
        cwd.to_string_lossy().into_owned(),
        file.to_string_lossy().into_owned(),
    )
}

/// Every excerpt one prompt would inject, joined.
///
/// The session id is the caller's because injection suppresses a turn the
/// session it is asked under has already been given, and every call here asks
/// the same question of the same turn.
fn injected(bench: &Bench, config: &Config, session: &str, cwd: &str, prompt: &str) -> String {
    let fired = prompt::would_fire(
        &bench.data_dir,
        config,
        &Payload {
            session_id: Some(session),
            transcript_path: None,
            cwd: Some(cwd),
            prompt: Some(prompt),
            source: None,
        },
    );
    assert!(
        !fired.hits.is_empty(),
        "nothing fired, so there is no injection to be filtered: {fired:?}"
    );
    fired
        .hits
        .iter()
        .map(|hit| hit.excerpt.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The knob governs the per-prompt injection too.
///
/// This is the fifth model-facing surface, and the one the golden in
/// `recall_golden.rs` leaves out. It reaches the model the same way the others
/// do - hook stdout, as the next prompt's context - so a knob that left it raw
/// would hand the secret straight back to the model while the four filtered
/// surfaces made it look as though the setting had held.
///
/// The two calls differ in one token of one config file and in the session id
/// they are asked under, because the same session asking twice is asking about
/// suppression instead.
#[test]
fn the_knob_takes_the_credential_out_of_the_per_prompt_injection() {
    let bench = bench();
    let (cwd, file) = archive_a_prompt_target(&bench);

    let raw = injected(
        &bench,
        &bench.config(false),
        "cccccccc-0000-4000-8000-000000000001",
        &cwd,
        &file,
    );
    let filtered = injected(
        &bench,
        &bench.config(true),
        "cccccccc-0000-4000-8000-000000000002",
        &cwd,
        &file,
    );

    // The premise: the turn that fires really does carry the credential, so the
    // assertion below is about the filter and not about a prompt that stopped
    // matching.
    assert!(
        raw.contains(PROMPT_SENTINEL),
        "the default must not filter the injection:\n{raw}"
    );

    assert!(
        filtered.contains(REDACTED),
        "a filtered injection names what went:\n{filtered}"
    );
    for absent in [PROMPT_SENTINEL, SENTINEL_MARK, "prompt-8d3"] {
        assert!(
            !filtered.contains(absent),
            "{absent:?} survived into the injected excerpt:\n{filtered}"
        );
    }
}

/// With the knob off the injection is byte-identical to what it always was.
///
/// The other half of the criterion the fix reversed: filtering this surface is
/// what the knob does when it is set, and doing nothing at all is what it does
/// when it is not. `Redaction::of` collapses to `Redaction::none` there, so the
/// default path still borrows the projection rather than copying it.
#[test]
fn the_default_leaves_the_per_prompt_injection_exactly_as_it_was() {
    let bench = bench();
    let (cwd, file) = archive_a_prompt_target(&bench);

    let from_file = injected(
        &bench,
        &bench.config(false),
        "dddddddd-0000-4000-8000-000000000001",
        &cwd,
        &file,
    );
    let from_default = injected(
        &bench,
        &Config::default(),
        "dddddddd-0000-4000-8000-000000000002",
        &cwd,
        &file,
    );

    assert_eq!(from_file, from_default);
    assert!(from_default.contains(PROMPT_SENTINEL), "{from_default}");
}

// ---------------------------------------------------------------------------
// Keyed values in a tool's input, a tool's result and an attachment (#62)

/// The fixture holding one keyed secret in each of the three subtrees the
/// projection drops the keys of.
const KEYED_FIXTURE: &str = "session-redaction.jsonl";

/// The fragment every sentinel in that fixture shares.
const KEYED_MARK: &str = "VBREDACT";

/// Each keyed turn's own search word, its sentinel and the key it sits under.
const KEYED_TURNS: &[(&str, &str, &str)] = &[
    ("juniper", "VBREDACT-input-plainly-fake-3c1", "vault_secret"),
    ("thistle", "VBREDACT-result-plainly-fake-7a2", "relay_token"),
    ("bramble", "VBREDACT-attach-plainly-fake-5d9", "signing_key"),
];

/// With the knob off a search excerpt holds the keyed secret, and with it on
/// the secret is replaced where it stood and its key name is not added.
#[test]
fn the_knob_takes_a_keyed_secret_out_of_its_turns_search_excerpt() {
    let bench = bench();
    let scope = bench.project(KEYED_FIXTURE);

    for (word, sentinel, key) in KEYED_TURNS {
        let raw = bench.search(&bench.config(false), &scope, word);
        let filtered = bench.search(&bench.config(true), &scope, word);
        assert_eq!(raw.hits.len(), 1, "{word} should land on one turn: {raw:?}");
        let raw = excerpts(&raw);
        let filtered = excerpts(&filtered);

        assert!(
            raw.contains(sentinel),
            "{word}: the default must not filter:\n{raw}"
        );
        assert!(
            filtered.contains(REDACTED),
            "{word}: a filtered excerpt names what went:\n{filtered}"
        );
        for absent in [sentinel, KEYED_MARK, key] {
            assert!(
                !filtered.contains(absent),
                "{word}: {absent:?} is in the filtered excerpt:\n{filtered}"
            );
        }
    }
}

/// The `tool_use` secret is the one that can reach injected text, through a
/// prompt naming the file that turn wrote.
#[test]
fn the_knob_takes_a_keyed_secret_out_of_the_per_prompt_injection() {
    let bench = bench();
    let cwd = testkit::fixture_project(KEYED_FIXTURE, &bench.root)
        .to_string_lossy()
        .into_owned();
    let (_, sentinel, key) = KEYED_TURNS[0];
    let prompt = "what did we put in juniper/wren.toml";

    let raw = injected(
        &bench,
        &bench.config(false),
        "eeeeeeee-0000-4000-8000-000000000001",
        &cwd,
        prompt,
    );
    let filtered = injected(
        &bench,
        &bench.config(true),
        "eeeeeeee-0000-4000-8000-000000000002",
        &cwd,
        prompt,
    );

    assert!(
        raw.contains(sentinel),
        "the default must not filter:\n{raw}"
    );
    assert!(
        filtered.contains(REDACTED),
        "a filtered injection names what went:\n{filtered}"
    );
    for absent in [sentinel, KEYED_MARK, key] {
        assert!(
            !filtered.contains(absent),
            "{absent:?} is in the injected excerpt:\n{filtered}"
        );
    }
}

/// One record built for the tests below: prose in a text block, then the three
/// subtrees whose keys the projection drops.
fn keyed_record(
    input: serde_json::Value,
    result: serde_json::Value,
    attachment: serde_json::Value,
) -> Vec<u8> {
    serde_json::json!({
        "type": "assistant",
        "message": {"role": "assistant", "content": [
            {"type": "text", "text": "the orrery build wrote its settings out"},
            {"type": "tool_use", "id": "toolu_keyed", "name": "Write", "input": input},
        ]},
        "toolUseResult": result,
        "attachment": attachment,
    })
    .to_string()
    .into_bytes()
}

/// A secret-named key holding a number, a list of strings or an object with no
/// secret-named key inside has no keyed string to take, so the projection is
/// byte-identical with the knob on and off.
#[test]
fn a_secret_named_key_holding_no_string_projects_exactly_as_it_was() {
    let bench = bench();
    let on = Redaction::of(&bench.config(true));
    assert!(on.is_on());
    let query = Query::parse("orrery");
    let record = keyed_record(
        serde_json::json!({"api_port": 8443, "content": "port and mode only"}),
        serde_json::json!({"type": "create", "tokens": ["orrery", "armillary"]}),
        serde_json::json!({"type": "note", "secret_config": {"mode": "fast", "level": "high"}}),
    );

    let raw = excerpt::of_record_with(&query, &record, &Redaction::none());
    let filtered = excerpt::of_record_with(&query, &record, &on);

    assert!(raw.contains("armillary") && raw.contains("fast"), "{raw}");
    assert_eq!(filtered, raw);
}

/// A secret-named string two levels down is still taken, under an ordinary key
/// and inside an object under a secret-named key.
#[test]
fn a_nested_secret_named_string_is_taken_at_any_depth() {
    let bench = bench();
    let on = Redaction::of(&bench.config(true));
    let query = Query::parse("orrery");
    let under_ordinary = "VBREDACT-nested-ordinary-2f4";
    let under_secret = "VBREDACT-nested-secret-9b6";
    let record = keyed_record(
        serde_json::json!({"settings": {"store": {"db_password": under_ordinary}}}),
        serde_json::json!({"auth_keys": {"primary": {"session_token": under_secret}}}),
        serde_json::json!({"type": "note"}),
    );

    let raw = excerpt::of_record_with(&query, &record, &Redaction::none());
    let filtered = excerpt::of_record_with(&query, &record, &on);

    for sentinel in [under_ordinary, under_secret] {
        assert!(
            raw.contains(sentinel),
            "the default must not filter:\n{raw}"
        );
        assert!(
            !filtered.contains(sentinel),
            "{sentinel} is in the filtered projection:\n{filtered}"
        );
    }
    assert_eq!(filtered.matches(REDACTED).count(), 2, "{filtered}");
}
