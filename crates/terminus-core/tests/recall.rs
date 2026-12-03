//! The query layer both terminal recall and the MCP server sit on.
//!
//! Every test runs against a store holding the whole fixture corpus, built by
//! the ordinary ingest path, so what is asserted is what a real pass wrote and
//! not what a helper decided to insert.

#![cfg(feature = "testkit")]

use std::path::PathBuf;

use rusqlite::Connection;
use terminus_core::config::{Config, REDACTED};
use terminus_core::recall::{
    context, get, search, EntityMatch, Filters, Hit, Query, Reason, Request, Response, Scope,
    Window, MAX_CONTEXT_SIDE, MAX_QUERY_TOKENS, MAX_RESULTS,
};
use terminus_core::retention::{self, Selection};
use terminus_core::store::archive::read_log;
use terminus_core::store::{Store, DB_FILE_NAME};
use terminus_core::{ingest, reindex, testkit};

struct Bench {
    _dir: tempfile::TempDir,
    data_dir: PathBuf,
    work: PathBuf,
    /// The root the rooted fixtures' `cwd` values were substituted with, and so
    /// the parent of every project directory a scoped search can stand in.
    root: PathBuf,
}

/// A store with every transcript fixture ingested.
fn bench() -> Bench {
    let dir = tempfile::tempdir().unwrap();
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

    /// Archive one more session, written by the test and ingested through the
    /// ordinary path.
    ///
    /// The fixture corpus is 47 turns and no single term reaches 17 of them, so
    /// a claim about a result limit in the tens has nothing to be true about
    /// until a session exists that exceeds it. The records are as thin as the
    /// parser accepts: what is being measured is how many rows come back, not
    /// what is in them.
    fn flood(&self, name: &str, token: &str, records: usize) -> PathBuf {
        let session = "77777777-7777-4777-8777-777777777777";
        let mut body = String::new();
        for n in 0..records {
            let line = serde_json::json!({
                "parentUuid": null,
                "isSidechain": false,
                // A directory nothing created, so project identity degrades to
                // the path itself rather than spawning git for an answer.
                "cwd": self.work.join("flooded").to_string_lossy(),
                "sessionId": session,
                "type": "user",
                "uuid": format!("dddddddd-0000-4000-8000-{n:012}"),
                "timestamp": format!("2026-08-12T21:{:02}:{:02}.000Z", n / 60, n % 60),
                "message": {
                    "role": "user",
                    "content": [{"type": "text", "text": format!("{token} line {n}")}],
                },
            });
            body.push_str(&line.to_string());
            body.push('\n');
        }

        self.archive(name, &body)
    }

    /// A session of `Read` tool calls, one per named path.
    ///
    /// A path reaches the `entities` table only from a tool call's own input,
    /// so a document frequency to weight by is something only a real tool
    /// record can produce.
    fn reads(&self, name: &str, paths: &[&str]) -> PathBuf {
        let mut body = String::new();
        for (n, file) in paths.iter().enumerate() {
            let line = serde_json::json!({
                "parentUuid": null,
                "isSidechain": false,
                "cwd": self.work.join("entities").to_string_lossy(),
                "sessionId": "88888888-8888-4888-8888-888888888888",
                "type": "assistant",
                "uuid": format!("eeeeeeee-0000-4000-8000-{n:012}"),
                "timestamp": format!("2026-08-12T22:{:02}:{:02}.000Z", n / 60, n % 60),
                "message": {
                    "role": "assistant",
                    "model": "claude-opus-5",
                    "content": [{
                        "type": "tool_use",
                        "id": format!("toolu_e{n}"),
                        "name": "Read",
                        "input": {"file_path": file},
                    }],
                },
            });
            body.push_str(&line.to_string());
            body.push('\n');
        }
        self.archive(name, &body)
    }

    /// A session whose records carry the given timestamps, in the given order.
    ///
    /// Written so a test can hand it a clock that goes backwards: 31 of 62 real
    /// transcripts carry a record whose timestamp does, which is the whole of
    /// why a context window is ordered by `turn_seq`.
    fn timeline(&self, name: &str, stamps: &[&str]) -> PathBuf {
        let mut body = String::new();
        for (n, stamp) in stamps.iter().enumerate() {
            let line = serde_json::json!({
                "parentUuid": null,
                "isSidechain": false,
                "cwd": self.work.join("timeline").to_string_lossy(),
                "sessionId": "99999999-9999-4999-8999-999999999999",
                "type": "user",
                "uuid": format!("ffffffff-0000-4000-8000-{n:012}"),
                "timestamp": stamp,
                "message": {
                    "role": "user",
                    "content": [{"type": "text", "text": format!("timeline step {n}")}],
                },
            });
            body.push_str(&line.to_string());
            body.push('\n');
        }
        self.archive(name, &body)
    }

    /// A config that has been through a real `terminus.toml`, with the
    /// `redact_recall` knob written either way.
    ///
    /// Loaded from a file rather than built in memory because there is no
    /// in-memory setter for it: the only thing that can turn the knob on is a
    /// `terminus.toml`, and `on = false` spells the key out rather than omitting
    /// it, so the two configs differ in one token of one file and nothing else.
    fn redacting(&self, on: bool) -> Config {
        let dir = self.work.join(format!("privacy-{on}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("terminus.toml"),
            format!("[privacy]\nredact_recall = {on}\n"),
        )
        .unwrap();
        Config::load_from(&dir).unwrap()
    }

    /// A session of at least three blocks: one record whose text is
    /// `SPANNING_WORD` and then filler past three blocks, and two short records
    /// after it, each carrying a word of its own.
    fn spanning(&self) -> PathBuf {
        let texts = [
            format!("{SPANNING_WORD} {}", "filler ".repeat(30_000)),
            format!("{INSIDE_WORD} is a short record"),
            "and another short record".to_owned(),
        ];
        let mut body = String::new();
        for (n, text) in texts.iter().enumerate() {
            let line = serde_json::json!({
                "parentUuid": null,
                "isSidechain": false,
                "cwd": self.work.join("spanning").to_string_lossy(),
                "sessionId": "99999999-9999-4999-8999-999999999999",
                "type": "user",
                "uuid": format!("ffffffff-0000-4000-8000-{n:012}"),
                "timestamp": format!("2026-08-12T23:00:{n:02}.000Z"),
                "message": {"role": "user", "content": [{"type": "text", "text": text}]},
            });
            body.push_str(&line.to_string());
            body.push('\n');
        }
        let path = self.archive(SPANNING, &body);
        let key = path.canonicalize().unwrap().to_string_lossy().into_owned();
        let rows = testkit::block_count(&self.conn(), &key);
        assert!(
            rows >= 3,
            "{SPANNING} must be at least three blocks: {rows}"
        );
        path
    }

    fn archive(&self, name: &str, body: &str) -> PathBuf {
        let path = self.work.join(name);
        std::fs::write(&path, body).unwrap();
        match ingest::run(&self.data_dir, &path).unwrap() {
            ingest::Outcome::Committed(_) => {}
            other => panic!("{name}: {other:?}"),
        }
        path
    }
}

/// [`Bench::spanning`]'s file name and the words its first two records carry.
const SPANNING: &str = "spanning.jsonl";
const SPANNING_WORD: &str = "pangolinspan";
const INSIDE_WORD: &str = "aardvarkinside";

/// The turn ids one FTS5 expression returns, or the error it raised.
///
/// Deliberately fallible where the rest of the suite unwraps: the whole point
/// here is which strings raise and which do not, so the error has to be a value
/// the test can assert on rather than a panic.
fn matching(conn: &Connection, expression: &str) -> rusqlite::Result<Vec<i64>> {
    conn.prepare("SELECT rowid FROM turns_fts WHERE turns_fts MATCH ?1 ORDER BY rowid")?
        .query_map([expression], |r| r.get::<_, i64>(0))?
        .collect()
}

/// A user's raw string, run the way a read command will run it.
fn search_ids(conn: &Connection, raw: &str) -> rusqlite::Result<Vec<i64>> {
    match Query::parse(raw).match_expression() {
        Some(expression) => matching(conn, &expression),
        // `MATCH ''` is itself an fts5 error, so a query that reduces to no
        // tokens is answered without asking SQLite anything.
        None => Ok(Vec::new()),
    }
}

/// One turn's record bytes, read back out of its session blob.
fn record(conn: &Connection, turn_id: i64) -> String {
    let (bytes, _) = testkit::read_turn(conn, turn_id);
    String::from_utf8(bytes).unwrap()
}

/// How many archived turns carry `needle` anywhere in their raw record.
fn turns_whose_record_contains(conn: &Connection, needle: &str) -> Vec<i64> {
    conn.prepare("SELECT id FROM turns ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get::<_, i64>(0))
        .unwrap()
        .map(Result::unwrap)
        .filter(|id| record(conn, *id).contains(needle))
        .collect()
}

/// The strings measured to break a raw `MATCH`, plus the two shapes an empty
/// result has to survive: a query that is nothing at all and a query that is
/// nothing but punctuation.
const HOSTILE: &[&str] = &[
    "src/worker/S.ts",
    "foo AND (bar",
    "\"unbalanced",
    "*",
    "",
    "!@#$%^&*()",
];

/// No raw query reaches `MATCH`, so none of these is an error.
///
/// The control is the first half of the loop. "The query layer returned Ok" says
/// nothing unless the raw string really would have failed, and every one of
/// these six does - `fts5: syntax error near "/"`, `near ""`, `unterminated
/// string`, `unknown special query`. A query that simply found nothing must
/// never exit non-zero, and searching for a path is the headline case, so the
/// most natural command in the product is exactly the one that would have
/// failed.
#[test]
fn no_raw_query_reaches_fts5() {
    let bench = bench();
    let conn = bench.conn();

    for raw in HOSTILE {
        assert!(
            matching(&conn, raw).is_err(),
            "`{raw}` is not an fts5 syntax error, so routing it through the \
             query layer proves nothing"
        );

        let result = search_ids(&conn, raw);
        assert!(
            result.is_ok(),
            "`{raw}` reached fts5 as written: {:?}",
            result.unwrap_err()
        );
    }
}

/// The headline case: `terminus search src/worker/S.ts` finds the turn that
/// names that path.
#[test]
fn a_path_query_returns_the_turn_that_contains_it() {
    let bench = bench();
    let conn = bench.conn();

    let carriers = turns_whose_record_contains(&conn, "src/worker/S.ts");
    assert_eq!(
        carriers.len(),
        1,
        "the fixture corpus should name that path in exactly one turn"
    );

    let hits = search_ids(&conn, "src/worker/S.ts").unwrap();
    assert!(
        hits.contains(&carriers[0]),
        "turn {} carries `src/worker/S.ts` and the search missed it: {hits:?}",
        carriers[0]
    );
}

/// A query that found nothing is an empty result, never an error and never a
/// wrong one.
#[test]
fn a_query_matching_nothing_is_an_empty_result() {
    let bench = bench();
    let conn = bench.conn();

    assert_eq!(
        search_ids(&conn, "zzzzunfindable").unwrap(),
        Vec::<i64>::new()
    );
    // A real token beside one nothing carries: the conjunction is what makes
    // this empty, not the absence of any indexable word at all.
    assert!(!search_ids(&conn, testkit::UNIQUE_TOKEN).unwrap().is_empty());
    assert_eq!(
        search_ids(&conn, &format!("{} zzzzunfindable", testkit::UNIQUE_TOKEN)).unwrap(),
        Vec::<i64>::new()
    );
}

/// A query that reduces to no tokens asks SQLite nothing.
#[test]
fn a_query_of_no_tokens_makes_no_match_call() {
    for raw in ["", "   ", "!@#$%^&*()", "-- ... --"] {
        let query = Query::parse(raw);
        assert!(query.is_empty(), "`{raw}` produced {:?}", query.tokens());
        assert_eq!(query.match_expression(), None, "`{raw}`");
    }
}

/// And the search says so, because an empty result with no reason looks the
/// same as an empty archive.
#[test]
fn a_query_of_no_tokens_is_empty_with_a_reason() {
    let bench = bench();
    let conn = bench.conn();

    for raw in ["*", "?!"] {
        let response = answer(&conn, &[], Scope::Everything, raw);
        assert!(response.hits.is_empty(), "`{raw}`");
        assert_eq!(response.reason, Some(Reason::NothingSearchable), "`{raw}`");
    }
}

/// Every token is a quoted fts5 string and the tokens are conjoined, so nothing
/// the user typed can be read as an operator.
#[test]
fn tokens_are_quoted_and_conjoined() {
    assert_eq!(
        Query::parse("src/worker/S.ts")
            .match_expression()
            .as_deref(),
        Some(r#""src" AND "worker" AND "S" AND "ts""#)
    );
    // `AND` survives as a term rather than as the operator it looks like: it is
    // inside quotes, where fts5 reads a string and hands it to the tokenizer.
    assert_eq!(
        Query::parse("foo AND (bar").match_expression().as_deref(),
        Some(r#""foo" AND "AND" AND "bar""#)
    );
}

/// Query tokens are not expanded, because the expansion already happened at
/// index time.
///
/// Both halves matter. `SearchManager` stays one term - expanding it into
/// `Search` and `Manager` would widen a specific query into every turn that
/// says `manager` - and a query for `manager` still finds the turn, because
/// `index::expand` put that component in the stored body.
#[test]
fn query_tokens_are_not_expanded() {
    let bench = bench();
    let conn = bench.conn();

    assert_eq!(Query::parse("SearchManager").tokens(), ["SearchManager"]);

    let carriers = turns_whose_record_contains(&conn, "SearchManager");
    assert_eq!(carriers.len(), 1, "one fixture turn names SearchManager");

    for raw in ["SearchManager", "manager"] {
        assert!(
            search_ids(&conn, raw).unwrap().contains(&carriers[0]),
            "`{raw}` missed turn {}",
            carriers[0]
        );
    }
}

/// The same token twice is one term, whatever case it was typed in.
#[test]
fn repeated_tokens_collapse() {
    let query = Query::parse("cargo Cargo cargo/cargo");
    assert_eq!(query.tokens(), ["cargo"]);
    assert!(!query.truncated());
}

/// A pasted stack trace cannot build a thousand-term expression.
///
/// Truncation is safe in one direction only, and this is the direction: the
/// tokens are conjoined, so dropping some makes the query broader than the one
/// asked for rather than wrong in a way the user cannot see.
#[test]
fn the_token_count_is_bounded() {
    let bench = bench();
    let conn = bench.conn();

    let pasted: String = (0..MAX_QUERY_TOKENS * 4)
        .map(|n| format!("frame{n} "))
        .collect();

    let query = Query::parse(&pasted);
    assert_eq!(query.tokens().len(), MAX_QUERY_TOKENS);
    assert!(query.truncated());
    assert_eq!(
        query.match_expression().unwrap().matches(" AND ").count(),
        MAX_QUERY_TOKENS - 1
    );

    // And it still runs: a bounded expression is one fts5 accepts.
    assert_eq!(search_ids(&conn, &pasted).unwrap(), Vec::<i64>::new());

    let short = Query::parse("one two");
    assert!(!short.truncated());
}

/// The pointed Hebrew word for peace: shin, qamats, shin dot, lamed, vav,
/// holam, final mem. Three of its seven characters are ones `unicode61` makes
/// no token from.
const POINTED_SHALOM: &str = "\u{5E9}\u{5B8}\u{5C1}\u{5DC}\u{5D5}\u{5B9}\u{5DD}";

/// #23: a word the tokenizer makes no token from is dropped, and the rest of
/// the query is kept.
#[test]
fn a_word_the_tokenizer_makes_no_token_from_is_dropped() {
    assert_eq!(Query::parse("foo \u{345}").tokens(), ["foo"]);

    let nothing = Query::parse("\u{345} \u{24B6} \u{24D0}");
    assert!(nothing.is_empty(), "{:?}", nothing.tokens());
    assert!(!nothing.truncated());
    assert_eq!(nothing.match_expression(), None);
}

/// #23: a word with one character the tokenizer makes a token from is kept
/// whole and as typed, because fts5 splits it inside the quoted phrase.
#[test]
fn a_word_with_one_indexable_character_is_kept_whole() {
    assert_eq!(Query::parse("foo\u{345}bar").tokens(), ["foo\u{345}bar"]);
    assert_eq!(Query::parse(POINTED_SHALOM).tokens(), [POINTED_SHALOM]);
}

/// #23: a dropped word takes no slot under the cap and never marks the query
/// truncated.
#[test]
fn a_dropped_word_takes_no_slot_under_the_cap() {
    let raw: String = (0..MAX_QUERY_TOKENS)
        .map(|n| format!("word{n} \u{345} \u{24B6} "))
        .collect();
    let query = Query::parse(&raw);
    assert_eq!(query.tokens().len(), MAX_QUERY_TOKENS);
    assert!(!query.truncated());
}

/// #23: a query made only of words the tokenizer makes no token from takes
/// the path a query of punctuation takes.
#[test]
fn a_query_of_only_unindexable_words_is_nothing_searchable() {
    let bench = bench();
    let conn = bench.conn();

    let response = answer(&conn, &[], Scope::Everything, "\u{345} \u{24B6}");
    assert!(response.hits.is_empty(), "{:?}", response.hits);
    assert_eq!(response.reason, Some(Reason::NothingSearchable));
}

/// #23: a pointed Hebrew word keeps its search terms, so a word plus that word
/// finds only the turn that holds both.
#[test]
fn a_pointed_word_still_narrows_a_search() {
    let bench = bench();
    let word = "quokkapointed";
    let mut body = String::new();
    for (n, text) in [format!("{word} {POINTED_SHALOM}"), word.to_owned()]
        .iter()
        .enumerate()
    {
        let line = serde_json::json!({
            "parentUuid": null,
            "isSidechain": false,
            "cwd": bench.work.join("eta").to_string_lossy(),
            "sessionId": "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
            "type": "user",
            "uuid": format!("cccccccc-0000-4000-8000-{n:012}"),
            "timestamp": format!("2026-08-12T23:00:{n:02}.000Z"),
            "message": {
                "role": "user",
                "content": [{"type": "text", "text": text}],
            },
        });
        body.push_str(&line.to_string());
        body.push('\n');
    }
    bench.archive("eta-pointed.jsonl", &body);

    let conn = bench.conn();
    let both = turns_whose_record_contains(&conn, POINTED_SHALOM);
    assert_eq!(both.len(), 1, "one turn holds the pointed word");
    let either = turns_whose_record_contains(&conn, word);
    assert_eq!(either.len(), 2, "two turns hold the plain word");

    let ids = |raw: &str| -> Vec<i64> {
        let mut ids: Vec<i64> = answer(&conn, &[], Scope::Everything, raw)
            .hits
            .iter()
            .map(|hit| hit.turn_id)
            .collect();
        ids.sort_unstable();
        ids
    };
    assert_eq!(ids(&format!("{word} {POINTED_SHALOM}")), both);
    assert_eq!(ids(word), either);
}

/// A config with no roots and the given exclusions: the read path never opens a
/// transcript, so the roots are not what it is about.
fn config(exclusions: &[&str]) -> Config {
    Config::from_parts(
        Vec::new(),
        exclusions.iter().map(|e| (*e).to_owned()).collect(),
    )
}

/// What `call` read through `conn`'s database, from the read log, beside what
/// it returned. Nothing else may read this database between the two readings.
fn read_by<T>(conn: &Connection, call: impl FnOnce() -> T) -> (T, read_log::Totals) {
    let before = read_log::totals(conn);
    let out = call();
    (out, read_log::totals(conn).since(before))
}

/// One search, as a read command runs it.
fn answer(conn: &Connection, exclusions: &[&str], scope: Scope, raw: &str) -> Response {
    search::run(
        conn,
        &config(exclusions),
        &Request::new(Query::parse(raw), scope).limit(MAX_RESULTS),
    )
    .unwrap()
}

/// The ranked search over every project, which is what the ranking tests are
/// about.
fn ranked(conn: &Connection, raw: &str, limit: usize) -> Vec<Hit> {
    search::run(
        conn,
        &config(&[]),
        &Request::new(Query::parse(raw), Scope::Everything).limit(limit),
    )
    .unwrap()
    .hits
}

/// The last component of a session key, which is the fixture's own file name.
fn fixture_of(hit: &Hit) -> &str {
    hit.session_key
        .rsplit(['/', '\\'])
        .next()
        .expect("a session key is a path")
}

/// Hits come back best-first, across every session that matched.
#[test]
fn hits_come_back_in_descending_relevance() {
    let bench = bench();
    let conn = bench.conn();

    let found = ranked(&conn, "cargo", MAX_RESULTS);
    assert!(found.len() > 2, "{found:?}");

    let mut sessions: Vec<&str> = found.iter().map(fixture_of).collect();
    sessions.sort_unstable();
    sessions.dedup();
    assert!(
        sessions.len() > 1,
        "one query should reach several fixtures: {sessions:?}"
    );

    for pair in found.windows(2) {
        assert!(
            pair[0].relevance >= pair[1].relevance,
            "out of order: {:?} then {:?}",
            pair[0],
            pair[1]
        );
    }

    // The sign, which is the thing a "hits came back" assertion cannot see.
    // bm25 is negative and more negative is better, so a relevance that came
    // back unnegated would be ordered exactly backwards and still be sorted.
    assert!(
        found.iter().all(|hit| hit.relevance > 0.0),
        "relevance is not the negated bm25: {found:?}"
    );
}

/// A subagent turn is searchable, and at equal score it sorts below the turn
/// the user actually watched.
///
/// The two fixture turns carry the same sentence and nothing else, so their
/// projected bodies are byte-identical and bm25 scores them identically - which
/// is what makes this a test of the tie-break rather than of bm25.
#[test]
fn a_sidechain_turn_sorts_below_an_identical_top_level_turn() {
    let bench = bench();
    let conn = bench.conn();

    let found = ranked(
        &conn,
        "the echo agent repeats this line exactly",
        MAX_RESULTS,
    );
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(
        found[0].relevance, found[1].relevance,
        "the two turns should score identically, so the order is the tie-break"
    );

    assert_eq!(fixture_of(&found[0]), "session-recall.jsonl");
    assert!(!found[0].sidechain);
    assert_eq!(fixture_of(&found[1]), "agent-echo.jsonl");
    assert!(found[1].sidechain);
}

/// The result limit is a budget the caller may lower and may not raise.
#[test]
fn the_result_limit_cannot_be_raised() {
    let bench = bench();
    bench.flood("flooded.jsonl", "floodtoken", MAX_RESULTS + 10);
    let conn = bench.conn();

    assert_eq!(
        Request::new(Query::parse("floodtoken"), Scope::Everything)
            .limit(usize::MAX)
            .effective_limit(),
        MAX_RESULTS
    );

    assert_eq!(ranked(&conn, "floodtoken", usize::MAX).len(), MAX_RESULTS);
    assert_eq!(ranked(&conn, "floodtoken", 3).len(), 3);
}

/// The distinct projects a set of hits came from.
fn projects_of(response: &Response) -> Vec<String> {
    let mut out: Vec<String> = response
        .hits
        .iter()
        .map(|hit| hit.project.clone().unwrap_or_default())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The default scope is the project the caller is standing in, found by
/// matching the directory against the keys ingest already wrote.
#[test]
fn a_search_is_scoped_to_the_project_the_caller_stands_in() {
    let bench = bench();
    let conn = bench.conn();

    let alpha = testkit::fixture_project("session-recall.jsonl", &bench.root);
    let alpha_key = alpha.to_string_lossy().into_owned();

    // The control: this word is in more than one project, so a single-project
    // result is the scope working and not the corpus being thin.
    let everywhere = answer(&conn, &[], Scope::Everything, "the");
    assert!(
        projects_of(&everywhere).len() > 2,
        "`the` should reach several projects: {:?}",
        projects_of(&everywhere)
    );

    let here = answer(&conn, &[], Scope::Directory(alpha.clone()), "the");
    assert!(!here.hits.is_empty());
    assert_eq!(here.reason, None);
    assert_eq!(projects_of(&here), vec![alpha_key.clone()]);

    // A subdirectory of the project resolves to the same key: the match is on
    // path components, so anywhere inside the project is inside the project.
    let deeper = answer(
        &conn,
        &[],
        Scope::Directory(alpha.join("crates").join("core")),
        "the",
    );
    assert_eq!(projects_of(&deeper), vec![alpha_key.clone()]);

    // And naming it explicitly is the same rule over a caller-supplied string.
    let named = answer(&conn, &[], Scope::parse(&alpha_key), "the");
    assert_eq!(projects_of(&named), vec![alpha_key]);
    assert_eq!(Scope::parse("*"), Scope::Everything);
}

/// A directory no archived project covers matches nothing, and says so.
///
/// The alternative is silently widening to every project, which reads as a
/// scoping bug to anyone who notices and as an answer to everyone who does not.
#[test]
fn an_unknown_directory_matches_nothing_and_says_why() {
    let bench = bench();
    let conn = bench.conn();

    let elsewhere = bench.root.join("no-project-here");
    let response = answer(&conn, &[], Scope::Directory(elsewhere.clone()), "the");

    assert!(response.hits.is_empty());
    assert_eq!(
        response.reason,
        Some(Reason::UnknownProject {
            named: elsewhere.to_string_lossy().into_owned()
        })
    );
    // The reason renders: an empty result hands it to the caller to print.
    assert!(response
        .reason
        .unwrap()
        .to_string()
        .contains("no-project-here"));
}

/// An exclusion covering the filesystem root short-circuits before any query.
#[test]
fn excluding_everything_short_circuits() {
    let bench = bench();
    let conn = bench.conn();

    let response = answer(&conn, &["/"], Scope::Everything, "the");
    assert!(response.hits.is_empty());
    assert_eq!(response.reason, Some(Reason::EverythingExcluded));
}

/// The scope a caller stands in, when the config excludes it.
#[test]
fn standing_in_an_excluded_project_says_so() {
    let bench = bench();
    let conn = bench.conn();

    let alpha = testkit::fixture_project("session-recall.jsonl", &bench.root);
    let alpha_key = alpha.to_string_lossy().into_owned();

    let response = answer(&conn, &[&alpha_key], Scope::Directory(alpha), "the");
    assert!(response.hits.is_empty());
    assert_eq!(
        response.reason,
        Some(Reason::ProjectExcluded {
            project: alpha_key.clone()
        })
    );

    // And `*` still hides it, where there is no scope to report a reason for.
    let everywhere = answer(&conn, &[&alpha_key], Scope::Everything, "the");
    assert_eq!(everywhere.reason, None);
    assert!(!everywhere.hits.is_empty());
    assert!(!projects_of(&everywhere).contains(&alpha_key));
}

/// One filtered search over every project.
fn narrowed(conn: &Connection, raw: &str, filters: Filters) -> terminus_core::Result<Response> {
    search::run(
        conn,
        &config(&[]),
        &Request::new(Query::parse(raw), Scope::Everything)
            .filters(filters)
            .limit(MAX_RESULTS),
    )
}

/// The timestamps a response answered with, in the order it answered.
fn stamps(response: &Response) -> Vec<String> {
    response
        .hits
        .iter()
        .map(|hit| hit.ts.clone().expect("every fixture turn carries a ts"))
        .collect()
}

/// One turn's `tool_name`, straight off the row.
fn tool_of(conn: &Connection, turn_id: i64) -> Option<String> {
    conn.query_row(
        "SELECT tool_name FROM turns WHERE id = ?1",
        [turn_id],
        |r| r.get(0),
    )
    .unwrap()
}

/// `turns.tool_name` is the whole tool filter.
#[test]
fn a_tool_filter_returns_only_that_tools_turns() {
    let bench = bench();
    let conn = bench.conn();

    // The control: this query reaches turns that are not tool calls at all, so
    // a filtered result being all-Bash is the filter and not the corpus.
    let unfiltered = ranked(&conn, "cargo", MAX_RESULTS);
    assert!(unfiltered
        .iter()
        .any(|hit| tool_of(&conn, hit.turn_id).is_none()));

    let bash = narrowed(
        &conn,
        "cargo",
        Filters {
            tool: Some("Bash".into()),
            ..Filters::default()
        },
    )
    .unwrap();
    assert!(!bash.hits.is_empty());
    assert!(bash.hits.len() < unfiltered.len());
    for hit in &bash.hits {
        assert_eq!(tool_of(&conn, hit.turn_id).as_deref(), Some("Bash"));
    }

    // A tool nothing in the corpus ran is an empty result, not an error.
    let none = narrowed(
        &conn,
        "cargo",
        Filters {
            tool: Some("WebFetch".into()),
            ..Filters::default()
        },
    )
    .unwrap();
    assert!(none.hits.is_empty());
    assert_eq!(none.reason, None);
}

#[test]
fn a_kind_filter_returns_only_that_record_type() {
    let bench = bench();
    let conn = bench.conn();

    let unfiltered = ranked(&conn, "the", MAX_RESULTS);
    assert!(unfiltered.iter().any(|hit| hit.record_type != "user"));

    let users = narrowed(
        &conn,
        "the",
        Filters {
            kind: Some("user".into()),
            ..Filters::default()
        },
    )
    .unwrap();
    assert!(!users.hits.is_empty());
    assert!(users.hits.iter().all(|hit| hit.record_type == "user"));
}

fn typed_only() -> Filters {
    Filters {
        typed: true,
        ..Filters::default()
    }
}

fn kind_user() -> Filters {
    Filters {
        kind: Some("user".into()),
        ..Filters::default()
    }
}

/// `quince` is in a prompt and in a tool result, and both are `user` records.
#[test]
fn a_typed_filter_returns_only_what_a_person_typed() {
    let bench = bench();
    let conn = bench.conn();

    let users = narrowed(&conn, "quince", kind_user()).unwrap();
    assert!(
        users.hits.iter().any(|hit| hit.is_typed == Some(false)),
        "the premise: kind user holds a turn nobody typed: {users:?}"
    );

    let typed = narrowed(&conn, "quince", typed_only()).unwrap();
    assert_eq!(typed.hits.len(), 1, "{typed:?}");
    assert_eq!(typed.hits[0].is_typed, Some(true));
    assert!(typed.hits[0]
        .excerpt
        .contains("wire up the quince exporter"));
}

/// A subagent's prompt passes `is_typed`, and Claude wrote it.
#[test]
fn a_typed_filter_leaves_out_a_subagents_prompt() {
    let bench = bench();
    let conn = bench.conn();

    let users = narrowed(&conn, "framing", kind_user()).unwrap();
    assert!(
        users
            .hits
            .iter()
            .any(|hit| hit.sidechain && hit.is_typed == Some(true)),
        "the premise: a subagent's prompt reads as typed: {users:?}"
    );

    let typed = narrowed(&conn, "framing", typed_only()).unwrap();
    assert!(typed.hits.iter().all(|hit| !hit.sidechain), "{typed:?}");
}

/// Filtering after the ranking query would lose this prompt: the tool results
/// outrank it and there are more of them than the query keeps.
#[test]
fn a_typed_turn_behind_a_full_candidate_pool_is_still_found() {
    let bench = bench();
    let record = |n: usize, content: serde_json::Value| {
        serde_json::json!({
            "parentUuid": null,
            "isSidechain": false,
            "cwd": bench.work.join("pool").to_string_lossy(),
            "sessionId": "55555555-5555-4555-8555-555555555555",
            "type": "user",
            "uuid": format!("bbbbbbbb-0000-4000-8000-{n:012}"),
            "timestamp": format!("2026-08-12T20:{:02}:{:02}.000Z", n / 60, n % 60),
            "message": {"role": "user", "content": content},
        })
        .to_string()
    };

    let results = MAX_RESULTS * 4 + 1;
    let mut lines: Vec<String> = (0..results)
        .map(|n| {
            record(
                n,
                serde_json::json!([{
                    "type": "tool_result",
                    "tool_use_id": format!("toolu_p{n}"),
                    "content": "poolword",
                }]),
            )
        })
        .collect();
    // Long, so bm25 ranks it under every one of those one-word results.
    let prompt = format!("poolword {}", "padding ".repeat(200));
    lines.push(record(
        results,
        serde_json::json!([{"type": "text", "text": prompt}]),
    ));
    bench.archive("pool.jsonl", &(lines.join("\n") + "\n"));

    let conn = bench.conn();
    let top = ranked(&conn, "poolword", MAX_RESULTS);
    assert!(
        top.iter().all(|hit| hit.is_typed == Some(false)),
        "the premise: the results outrank the prompt"
    );

    let typed = narrowed(&conn, "poolword", typed_only()).unwrap();
    assert_eq!(typed.hits.len(), 1, "{typed:?}");
    assert_eq!(typed.hits[0].is_typed, Some(true));
}

/// Eviction takes the text and a rebuild skips the session, and neither touches
/// the turn's own row, so what a person typed is still found, with no excerpt.
#[test]
fn a_typed_filter_still_finds_an_evicted_turn_after_a_rebuild() {
    let bench = bench();
    let conn = bench.conn();

    let before = narrowed(&conn, "quince", typed_only()).unwrap();
    assert_eq!(before.hits.len(), 1, "{before:?}");
    let hit = &before.hits[0];

    let mut store = Store::open(&bench.data_dir).unwrap();
    let applied = retention::apply(
        &mut store,
        &Selection {
            evict: vec![hit.session_key.clone()],
            ..Selection::default()
        },
    );
    assert_eq!(applied.evicted, vec![hit.session_key.clone()]);
    let rebuilt = reindex::reindex(&mut store).unwrap();
    assert_eq!(rebuilt.preserved, 1, "the rebuild took the wrong path");

    let after = narrowed(&conn, "quince", typed_only()).unwrap();
    assert_eq!(after.hits.len(), 1, "{after:?}");
    assert_eq!(after.hits[0].turn_id, hit.turn_id);
    assert_eq!(after.hits[0].is_typed, Some(true));
    assert_eq!(after.hits[0].excerpt, "");
}

/// The path filter is structural: it reads the `paths` table, so a turn that
/// merely names the path in prose is not a hit.
///
/// Both turns match the query as text - one is the `Read` that opened the file,
/// the other is the sentence about what was in it - which is what makes this a
/// test of where the filter reads rather than of what the query matched.
#[test]
fn a_path_filter_is_structural_and_not_textual() {
    let bench = bench();
    let conn = bench.conn();

    let textual = ranked(&conn, "docs/RETRY.md", MAX_RESULTS);
    assert_eq!(textual.len(), 2, "{textual:?}");

    let structural = narrowed(
        &conn,
        "docs/RETRY.md",
        Filters {
            paths: vec!["docs/RETRY.md".into()],
            ..Filters::default()
        },
    )
    .unwrap();
    assert_eq!(structural.hits.len(), 1);
    assert_eq!(
        tool_of(&conn, structural.hits[0].turn_id).as_deref(),
        Some("Read"),
        "the surviving hit should be the tool call that opened the file"
    );

    // Several paths are a union, and a turn carrying two of them is still one
    // hit rather than one per row.
    let union = narrowed(
        &conn,
        "the",
        Filters {
            paths: vec!["docs/RETRY.md".into(), "src".into()],
            ..Filters::default()
        },
    )
    .unwrap();
    let mut ids: Vec<i64> = union.hits.iter().map(|hit| hit.turn_id).collect();
    let unique = {
        ids.sort_unstable();
        ids.dedup();
        ids.len()
    };
    assert_eq!(unique, union.hits.len(), "a turn came back twice");
}

/// #108: the path list is one bound parameter, so a list longer than SQLite's
/// 32,766 variables still runs, and none of it is cut.
///
/// The one path a turn carries is last, so a list cut anywhere would lose it
/// and answer with no hit.
#[test]
fn a_path_list_past_the_variable_limit_still_finds_its_turn() {
    let bench = bench();
    let conn = bench.conn();

    let mut paths: Vec<String> = (0..39_999).map(|n| format!("nowhere/{n}.md")).collect();
    paths.push("docs/RETRY.md".into());

    let response = narrowed(
        &conn,
        "docs/RETRY.md",
        Filters {
            paths,
            ..Filters::default()
        },
    )
    .expect("40,000 paths are one parameter, not 40,000");
    assert_eq!(response.hits.len(), 1, "{:?}", response.hits);
    assert_eq!(
        tool_of(&conn, response.hits[0].turn_id).as_deref(),
        Some("Read"),
        "the hit should be the tool call that opened the file"
    );
}

/// The window is a lexicographic comparison against `turns.ts`, and a bare
/// date covers its own whole day.
#[test]
fn a_time_window_includes_and_excludes_by_timestamp() {
    let bench = bench();
    let conn = bench.conn();

    let everything = stamps(&narrowed(&conn, "cargo", Filters::default()).unwrap());
    assert!(everything.iter().any(|ts| ts.starts_with("2026-08-12")));
    assert!(
        everything.iter().any(|ts| ts.starts_with("2026-08-19")),
        "the corpus needs turns on two days for a window to exclude anything"
    );

    // The bare-date case that discriminates: `until` on a day whose turns
    // happen in the afternoon. Compared as written, `2026-08-12` sorts BEFORE
    // every timestamp on 2026-08-12, so an unextended bound would return
    // nothing at all from that day.
    let until_day = stamps(
        &narrowed(
            &conn,
            "cargo",
            Filters {
                until: Some("2026-08-12".into()),
                ..Filters::default()
            },
        )
        .unwrap(),
    );
    assert!(!until_day.is_empty());
    assert!(until_day.iter().all(|ts| ts.starts_with("2026-08-12")));
    assert!(until_day.iter().any(|ts| ts.as_str() > "2026-08-12T12:00"));

    let since_day = stamps(
        &narrowed(
            &conn,
            "cargo",
            Filters {
                since: Some("2026-08-19".into()),
                ..Filters::default()
            },
        )
        .unwrap(),
    );
    assert!(!since_day.is_empty());
    assert!(since_day.iter().all(|ts| ts.starts_with("2026-08-19")));

    // A full timestamp is used as written.
    let afternoon = stamps(
        &narrowed(
            &conn,
            "cargo",
            Filters {
                since: Some("2026-08-12T14:00:00.000Z".into()),
                until: Some("2026-08-12T23:59:59.999Z".into()),
                ..Filters::default()
            },
        )
        .unwrap(),
    );
    assert!(!afternoon.is_empty());
    assert!(afternoon
        .iter()
        .all(|ts| ts.as_str() >= "2026-08-12T14:00:00.000Z" && ts.starts_with("2026-08-12")));
    assert!(
        afternoon.len() < until_day.len(),
        "the morning turns should have dropped out: {afternoon:?}"
    );

    // Both ends, one day.
    let one_day = stamps(
        &narrowed(
            &conn,
            "cargo",
            Filters {
                since: Some("2026-08-12".into()),
                until: Some("2026-08-12".into()),
                ..Filters::default()
            },
        )
        .unwrap(),
    );
    assert_eq!(one_day, until_day);
}

/// A time of any other shape, or a well-shaped one no calendar or clock has, is
/// a caller error, not an empty result.
///
/// Every string compares cleanly against every other, so a malformed bound
/// would return a plausible wrong answer and nothing would say so.
#[test]
fn a_malformed_time_is_a_caller_error() {
    let bench = bench();
    let conn = bench.conn();

    for raw in [
        "2026-8-1",
        "12/08/2026",
        "yesterday",
        "2026-08-12T14:00:00Z",
        "2026-08-12 14:00:00.000Z",
        "",
        // Well shaped, and still no day or time anyone lived through (#24).
        "2026-02-30",
        "2025-02-29",
        "1900-02-29",
        "2026-13-01",
        "2026-00-10",
        "2026-04-31",
        "2026-08-00",
        "2026-08-32",
        "2026-08-12T24:00:00.000Z",
        "2026-08-12T25:00:00.000Z",
        "2026-08-12T23:60:00.000Z",
        "2026-08-12T23:59:60.000Z",
        "2026-02-30T00:00:00.000Z",
    ] {
        for (field, filters) in [
            (
                "since",
                Filters {
                    since: Some(raw.into()),
                    ..Filters::default()
                },
            ),
            (
                "until",
                Filters {
                    until: Some(raw.into()),
                    ..Filters::default()
                },
            ),
        ] {
            match narrowed(&conn, "cargo", filters) {
                Err(terminus_core::Error::InvalidTimeFilter { field: got, value }) => {
                    assert_eq!(got, field);
                    assert_eq!(value, raw);
                }
                other => panic!("`{raw}` as {field} was not a caller error: {other:?}"),
            }
        }
    }
}

/// #24: the real edges of the calendar and the clock still pass as both bounds,
/// and the refusal of an impossible day names the field and the value.
///
/// Leap years are the Gregorian rule, so 2024 and 2000 have a 29 February and
/// the check is not just refusing every day 29 of every February.
#[test]
fn a_real_edge_date_passes_and_an_impossible_one_says_which_bound() {
    let bench = bench();
    let conn = bench.conn();

    for raw in [
        "2024-02-29",
        "2000-02-29",
        "2026-12-31",
        "2026-08-12T00:00:00.000Z",
        "2026-08-12T23:59:59.999Z",
    ] {
        for filters in [
            Filters {
                since: Some(raw.into()),
                ..Filters::default()
            },
            Filters {
                until: Some(raw.into()),
                ..Filters::default()
            },
        ] {
            if let Err(error) = narrowed(&conn, "cargo", filters.clone()) {
                panic!("`{raw}` in {filters:?} was refused: {error}");
            }
        }
    }

    for field in ["since", "until"] {
        let filters = match field {
            "since" => Filters {
                since: Some("2026-02-30".into()),
                ..Filters::default()
            },
            _ => Filters {
                until: Some("2026-02-30".into()),
                ..Filters::default()
            },
        };
        let message = narrowed(&conn, "cargo", filters)
            .expect_err("30 February is not a day")
            .to_string();
        assert!(message.starts_with(field), "{message}");
        assert!(message.contains("2026-02-30"), "{message}");
        assert!(message.contains("not a real date or time"), "{message}");
    }
}

/// #24: a bad date is the caller's error wherever the caller stands.
///
/// The dates are checked before the scope is resolved, so no scope answer - a
/// directory no project covers, a config excluding everything - can turn a
/// bound that names no instant into an empty result that looks like an answer.
#[test]
fn a_bad_date_is_refused_before_any_scope_answer() {
    let bench = bench();
    let conn = bench.conn();
    let uncovered = bench.root.join("no-project-here");

    let run = |exclusions: &[&str], scope: Scope, filters: Filters| {
        search::run(
            &conn,
            &config(exclusions),
            &Request::new(Query::parse("the"), scope).filters(filters),
        )
    };

    for (field, raw, filters) in [
        (
            "since",
            "2026-02-30",
            Filters {
                since: Some("2026-02-30".into()),
                ..Filters::default()
            },
        ),
        (
            "until",
            "last tuesday",
            Filters {
                until: Some("last tuesday".into()),
                ..Filters::default()
            },
        ),
    ] {
        match run(&[], Scope::Directory(uncovered.clone()), filters) {
            Err(terminus_core::Error::InvalidTimeFilter { field: got, value }) => {
                assert_eq!(got, field);
                assert_eq!(value, raw);
            }
            other => panic!("`{raw}` as {field} was not a caller error: {other:?}"),
        }
    }

    let bad_since = Filters {
        since: Some("2026-02-30".into()),
        ..Filters::default()
    };
    assert!(matches!(
        run(&["/"], Scope::Everything, bad_since),
        Err(terminus_core::Error::InvalidTimeFilter { field: "since", .. })
    ));

    // The control: a real date from the same directory gets the scope's answer.
    let real = Filters {
        since: Some("2026-02-28".into()),
        ..Filters::default()
    };
    let response = run(&[], Scope::Directory(uncovered.clone()), real).unwrap();
    assert!(response.hits.is_empty());
    assert_eq!(
        response.reason,
        Some(Reason::UnknownProject {
            named: uncovered.to_string_lossy().into_owned()
        })
    );
}

/// An entity match is a whole stored value, never one query token against one.
///
/// `path` and `error` values are multi-token by construction, so a
/// token-equality rule could never fire for the two kinds search headlines.
#[test]
fn an_entity_match_is_against_the_whole_stored_value() {
    let path = "src/worker/S.ts";

    assert_eq!(
        Query::parse(path).matches_entity(path),
        Some(EntityMatch::Exact)
    );
    // Spelling that survives the tokenizer is the same value.
    assert_eq!(
        Query::parse("SRC worker s TS").matches_entity(path),
        Some(EntityMatch::Exact)
    );
    // The query asks for more than the value, so the value is covered.
    assert_eq!(
        Query::parse("who edited src/worker/S.ts today").matches_entity(path),
        Some(EntityMatch::Covered)
    );
    // One token of a multi-token value is not that value.
    assert_eq!(Query::parse("worker").matches_entity(path), None);
    assert_eq!(Query::parse("").matches_entity(path), None);
    // A value that tokenizes to nothing cannot be asked for.
    assert_eq!(Query::parse("anything").matches_entity("///"), None);
}

/// The point of entity matching: an exact structural match outranks a free-text
/// one.
///
/// The assertion is the reordering itself. `cargo` reaches turns that ran it as
/// a command and turns that merely say the word, and among them is a pair the
/// text score ranks the wrong way round - which is what makes this a test of
/// the entity weight rather than of bm25 agreeing with it.
#[test]
fn an_exact_entity_match_outranks_a_free_text_match() {
    let bench = bench();
    let conn = bench.conn();

    let hits = ranked(&conn, "cargo", MAX_RESULTS);
    let structural: Vec<&Hit> = hits.iter().filter(|h| h.entity_score > 0.0).collect();
    let textual: Vec<&Hit> = hits.iter().filter(|h| h.entity_score == 0.0).collect();
    assert!(!structural.is_empty() && !textual.is_empty(), "{hits:?}");

    // The text score alone, which is what the relevance was before weighting.
    let text_only = |hit: &Hit| hit.relevance - hit.entity_score;

    let flipped = structural.iter().any(|entity_hit| {
        textual.iter().any(|text_hit| {
            text_only(text_hit) > text_only(entity_hit) && entity_hit.relevance > text_hit.relevance
        })
    });
    assert!(
        flipped,
        "no turn carrying the exact command climbed past a turn that only says it: {hits:?}"
    );
}

/// The same rule for a path: the tool call that opened the file outranks the
/// sentence about what was in it.
#[test]
fn a_path_in_a_tool_call_outranks_the_same_path_in_prose() {
    let bench = bench();
    let conn = bench.conn();

    let hits = ranked(&conn, "docs/RETRY.md", MAX_RESULTS);
    assert_eq!(hits.len(), 2, "{hits:?}");

    assert_eq!(
        tool_of(&conn, hits[0].turn_id).as_deref(),
        Some("Read"),
        "the tool call should rank first: {hits:?}"
    );
    assert!(hits[0].entity_score > 0.0);
    assert_eq!(
        hits[1].entity_score, 0.0,
        "a path named in prose emits no entity, so it earns no structural weight"
    );
}

/// A value half the corpus carries moves a hit far less than a rare one.
///
/// Nothing is rejected and there is no stop-list: the common value still
/// matches, and the judgement sits at query time precisely because "too common"
/// changes as the archive grows.
#[test]
fn a_rare_entity_value_moves_a_hit_more_than_a_common_one() {
    let bench = bench();
    let common = "src/common/everywhere.rs";
    let rare = "src/rare/once.rs";
    let mut paths: Vec<&str> = vec![common; 30];
    paths.push(rare);
    bench.reads("entities.jsonl", &paths);
    let conn = bench.conn();

    let common_hits = ranked(&conn, common, MAX_RESULTS);
    let rare_hits = ranked(&conn, rare, MAX_RESULTS);
    assert_eq!(rare_hits.len(), 1, "{rare_hits:?}");
    assert!(common_hits.len() > 10, "{}", common_hits.len());

    let common_score = common_hits[0].entity_score;
    let rare_score = rare_hits[0].entity_score;
    assert!(common_score > 0.0, "the common value still matches");
    assert!(
        rare_score > common_score,
        "rare {rare_score} should outweigh common {common_score}"
    );

    // Deterministic: the same store answers the same way twice.
    assert_eq!(ranked(&conn, rare, MAX_RESULTS), rare_hits);
    assert_eq!(ranked(&conn, common, MAX_RESULTS), common_hits);
}

/// The stored `path` entity of `session-recall.jsonl`, which is the file its
/// `Read` tool call opened.
///
/// **Not `src/worker/S.ts`.** That path is in the fixture too, and it is in
/// prose only - entities come from structured tool records and never from a
/// sentence - so it is the free-text control below rather than a stored
/// value anything can match structurally.
const STORED_PATH: &str = "docs/RETRY.md";

/// The hit on the turn that made the `Read` call, out of a ranked set.
fn read_hit<'a>(conn: &Connection, hits: &'a [Hit]) -> &'a Hit {
    hits.iter()
        .find(|hit| tool_of(conn, hit.turn_id).as_deref() == Some("Read"))
        .unwrap_or_else(|| panic!("no Read turn among {hits:?}"))
}

/// A hit says HOW its entities matched, not just how much they scored.
///
/// The kind is what injection's structural threshold reads. `entity_score`
/// collapses it - an IDF times a weight cannot say which of the two weights
/// produced it - and approximating the threshold with a score cutoff instead is
/// ruled out, since bm25 scores are not comparable across queries.
#[test]
fn a_hit_reports_whether_the_query_asked_for_the_whole_stored_value() {
    let bench = bench();
    let conn = bench.conn();

    // The query IS the stored value: it asked for that path and nothing else.
    let exact = ranked(&conn, STORED_PATH, MAX_RESULTS);
    assert_eq!(
        read_hit(&conn, &exact).entity_match,
        Some(EntityMatch::Exact)
    );

    // The same path inside a longer query: it asks for more besides, so the
    // stored value is covered rather than asked for.
    //
    // The extra token is one the turn itself carries, because a search query
    // is conjunctive: "who edited docs/RETRY.md yesterday" reports no
    // kind on that turn for the plainer reason that it returns no hits at all.
    let covered = ranked(&conn, &format!("Read {STORED_PATH}"), MAX_RESULTS);
    assert_eq!(
        read_hit(&conn, &covered).entity_match,
        Some(EntityMatch::Covered)
    );
}

/// The other half: how many DISTINCT entities of that turn the query matched.
///
/// One turn naming one file three times is one piece of evidence, and
/// injection's co-occurrence condition is about two independent facts - so the
/// count is over distinct `(kind, value_norm)` pairs and never over rows.
#[test]
fn a_hit_counts_distinct_matched_entities_and_not_repeats() {
    let bench = bench();

    // One turn, one path, named three times: as the tool's own `file_path`,
    // again in its result's `filePath`, and again in the nested `file` object
    // every real `Read` result carries.
    let repeated = "src/repeat/thrice.rs";
    bench.archive(
        "repeats.jsonl",
        &format!(
            "{}\n",
            serde_json::json!({
                "parentUuid": null,
                "isSidechain": false,
                "cwd": bench.work.join("repeats").to_string_lossy(),
                "sessionId": "66666666-6666-4666-8666-666666666666",
                "type": "assistant",
                "uuid": "cccccccc-0000-4000-8000-000000000001",
                "timestamp": "2026-08-12T23:00:00.000Z",
                "message": {
                    "role": "assistant",
                    "model": "claude-opus-5",
                    "content": [{
                        "type": "tool_use",
                        "id": "toolu_r1",
                        "name": "Read",
                        "input": {"file_path": repeated},
                    }],
                },
                "toolUseResult": {
                    "filePath": repeated,
                    "file": {"filePath": repeated},
                    "stdout": "",
                    "stderr": "",
                    "interrupted": false,
                },
            })
        ),
    );
    let conn = bench.conn();

    let once = ranked(&conn, repeated, MAX_RESULTS);
    assert_eq!(once.len(), 1, "{once:?}");
    assert_eq!(
        once[0].entity_count, 1,
        "three mentions of one path are one matched entity: {once:?}"
    );

    // Two different facts on one turn: the file the call opened and the tool
    // that opened it. The query names both, so both are matched.
    let both = ranked(&conn, &format!("Read {STORED_PATH}"), MAX_RESULTS);
    let hit = read_hit(&conn, &both);
    assert_eq!(hit.entity_count, 2, "{both:?}");
    assert!(hit.entity_match.is_some());
}

/// A turn the query reached only through its text reports no kind and no count.
///
/// This is the weakest signal in injection's hierarchy and the one
/// injection never fires on, so it has to be distinguishable from a weak entity
/// match rather than a small `entity_score`.
#[test]
fn a_free_text_only_hit_reports_no_entity_match_at_all() {
    let bench = bench();
    let conn = bench.conn();

    let prose = "src/worker/S.ts";
    let hits = ranked(&conn, prose, MAX_RESULTS);
    assert!(!hits.is_empty(), "the fixture names {prose} in prose");
    for hit in &hits {
        assert_eq!(hit.entity_match, None, "{hit:?}");
        assert_eq!(hit.entity_count, 0, "{hit:?}");
        assert_eq!(hit.entity_score, 0.0, "{hit:?}");
    }
}

/// Every hit carries an excerpt cut from the archive, showing the text that
/// matched.
///
/// `snippet()` over the contentless FTS table returns an empty string with exit
/// 0, so an excerpt built from it would validate against the documented shape
/// and say nothing. The assertion is therefore on the content: the queried word
/// is in it, and the JSON the record is written in is not.
#[test]
fn every_hit_carries_an_excerpt_from_the_blob() {
    let bench = bench();
    let conn = bench.conn();

    for raw in [
        "cargo",
        "docs/RETRY.md",
        "the echo agent repeats this line exactly",
    ] {
        let hits = ranked(&conn, raw, MAX_RESULTS);
        assert!(!hits.is_empty(), "`{raw}` matched nothing");
        for hit in &hits {
            assert!(
                !hit.excerpt.is_empty(),
                "turn {} came back with no excerpt for `{raw}`",
                hit.turn_id
            );
            let folded = hit.excerpt.to_lowercase();
            assert!(
                Query::parse(raw)
                    .tokens()
                    .iter()
                    .any(|token| folded.contains(&token.to_lowercase())),
                "excerpt for turn {} shows none of `{raw}`: {:?}",
                hit.turn_id,
                hit.excerpt
            );
            for key in ["\"type\"", "\"message\"", "\"content\"", "\"tool_use\""] {
                assert!(
                    !hit.excerpt.contains(key),
                    "excerpt for turn {} is JSON, not prose: {:?}",
                    hit.turn_id,
                    hit.excerpt
                );
            }
        }
    }
}

/// Several hits from one session fetch and decompress each block row they
/// cover once, not once per hit.
#[test]
fn one_session_is_read_once_however_many_hits_it_answered() {
    let bench = bench();
    let conn = bench.conn();

    let (response, read) = read_by(&conn, || {
        answer(&conn, &[], Scope::Everything, "retry budget")
    });
    let mut sessions: Vec<&str> = response
        .hits
        .iter()
        .map(|hit| hit.session_key.as_str())
        .collect();
    sessions.sort_unstable();
    sessions.dedup();

    assert!(
        response.hits.len() > sessions.len(),
        "this query needs several hits in one session to be about anything: {:?}",
        response.hits
    );
    let ids: Vec<i64> = response.hits.iter().map(|hit| hit.turn_id).collect();
    let covered = testkit::covered_blocks(&conn, &ids);
    assert!(covered < response.hits.len(), "no two hits share a row");
    assert_eq!(read.block_rows, covered, "{read:?}");
    assert_eq!(read.blocks_decompressed, covered);
}

/// The read log is keyed by database file, so two stores read at the same
/// moment each see only their own reads.
#[test]
fn two_stores_read_at_once_each_see_only_their_own_reads() {
    const TIMES: usize = 8;
    let plain = bench();
    let spanning = bench();
    spanning.spanning();

    // What one read of each costs, from a first read of its own.
    let covered = |bench: &Bench, raw: &str| {
        let conn = bench.conn();
        let ids: Vec<i64> = answer(&conn, &[], Scope::Everything, raw)
            .hits
            .iter()
            .map(|hit| hit.turn_id)
            .collect();
        testkit::covered_blocks(&conn, &ids)
    };
    let plain_cost = covered(&plain, "retry budget");
    let spanning_cost = covered(&spanning, SPANNING_WORD);
    assert_ne!(plain_cost, spanning_cost, "the two stores must differ");

    let totals = |bench: &Bench| read_log::totals(&bench.conn());
    let (plain_before, spanning_before) = (totals(&plain), totals(&spanning));
    std::thread::scope(|scope| {
        for (bench, raw) in [(&plain, "retry budget"), (&spanning, SPANNING_WORD)] {
            scope.spawn(move || {
                let conn = bench.conn();
                for _ in 0..TIMES {
                    answer(&conn, &[], Scope::Everything, raw);
                }
            });
        }
    });

    let plain_moved = totals(&plain).since(plain_before);
    let spanning_moved = totals(&spanning).since(spanning_before);
    assert_eq!(
        plain_moved.block_rows,
        plain_cost * TIMES,
        "{plain_moved:?}"
    );
    assert_eq!(plain_moved.blocks_decompressed, plain_cost * TIMES);
    assert_eq!(
        spanning_moved.block_rows,
        spanning_cost * TIMES,
        "{spanning_moved:?}"
    );
    assert_eq!(spanning_moved.blocks_decompressed, spanning_cost * TIMES);
}

/// Block reads for excerpts: a turn inside one block of a session of three or
/// more fetches that one row and decompresses that one block.
#[test]
fn an_excerpt_of_a_turn_inside_one_block_reads_one_row() {
    let bench = bench();
    bench.spanning();
    let conn = bench.conn();

    let (response, read) = read_by(&conn, || answer(&conn, &[], Scope::Everything, INSIDE_WORD));
    assert_eq!(response.hits.len(), 1, "{:?}", response.hits);
    assert!(!response.hits[0].excerpt.is_empty());
    assert_eq!(
        testkit::covered_blocks(&conn, &[response.hits[0].turn_id]),
        1
    );
    assert_eq!(read.block_rows, 1, "{read:?}");
    assert_eq!(read.blocks_decompressed, 1);
}

/// Block reads for excerpts: a turn spanning k blocks fetches k rows and
/// decompresses k blocks, and no other row of its session.
#[test]
fn an_excerpt_of_a_turn_spanning_k_blocks_reads_k_rows() {
    let bench = bench();
    bench.spanning();
    let conn = bench.conn();

    let (response, read) = read_by(&conn, || {
        answer(&conn, &[], Scope::Everything, SPANNING_WORD)
    });
    assert_eq!(response.hits.len(), 1, "{:?}", response.hits);
    assert!(response.hits[0].excerpt.contains(SPANNING_WORD));
    let k = testkit::covered_blocks(&conn, &[response.hits[0].turn_id]);
    assert!(k >= 3, "the turn must span three or more blocks: {k}");
    assert_eq!(read.block_rows, k, "{read:?}");
    assert_eq!(read.blocks_decompressed, k);
}

/// A long turn is cut down, with the cut marked and the match inside the
/// window.
#[test]
fn a_long_excerpt_is_a_window_around_the_match() {
    let bench = bench();
    let filler = "padding ".repeat(200);
    bench.flood("long.jsonl", &format!("{filler} needleword"), 1);
    let conn = bench.conn();

    let hits = ranked(&conn, "needleword", MAX_RESULTS);
    assert_eq!(hits.len(), 1, "{hits:?}");
    let excerpt = &hits[0].excerpt;

    assert!(excerpt.contains("needleword"), "{excerpt:?}");
    assert!(excerpt.starts_with("..."), "the cut is marked: {excerpt:?}");
    assert!(
        excerpt.chars().count() <= terminus_core::recall::EXCERPT_CHARS + 2 * "...".len(),
        "excerpt is {} chars",
        excerpt.chars().count()
    );
}

/// A blob that will not decompress costs that hit its excerpt and nothing else.
///
/// `terminus verify` is the command that reports archive damage; a search that
/// failed outright would take every undamaged session's results down with it.
#[test]
fn a_damaged_blob_leaves_an_empty_excerpt_and_a_whole_hit() {
    let bench = bench();
    let conn = bench.conn();

    let before = ranked(&conn, "cargo", MAX_RESULTS);
    let damaged = before
        .iter()
        .find(|hit| hit.session_key.ends_with("session-errors-a.jsonl"))
        .expect("the errors fixture answers this query")
        .session_key
        .clone();
    testkit::damage(&conn, &damaged);

    let after = ranked(&conn, "cargo", MAX_RESULTS);
    assert_eq!(after.len(), before.len(), "the search still answered");
    for hit in &after {
        if hit.session_key == damaged {
            assert!(hit.excerpt.is_empty());
            // Everything else survived: the damage is one field wide.
            assert!(!hit.record_type.is_empty());
            assert!(hit.relevance > 0.0);
        } else {
            assert!(!hit.excerpt.is_empty(), "{hit:?}");
        }
    }
}

/// The turn at `seq` of the fixture whose file name ends with `fixture`.
fn turn_at(conn: &Connection, fixture: &str, seq: i64) -> i64 {
    conn.query_row(
        "SELECT id FROM turns WHERE session_key LIKE '%' || ?1 AND turn_seq = ?2",
        rusqlite::params![fixture, seq],
        |r| r.get(0),
    )
    .unwrap_or_else(|e| panic!("{fixture} turn {seq}: {e}"))
}

/// Block reads for context windows: a window of one turn inside one block of
/// a session of three or more fetches that one row and decompresses that block.
#[test]
fn a_context_window_of_a_turn_inside_one_block_reads_one_row() {
    let bench = bench();
    bench.spanning();
    let conn = bench.conn();

    let anchor = turn_at(&conn, SPANNING, 1);
    assert_eq!(testkit::covered_blocks(&conn, &[anchor]), 1);
    let (window, read) = read_by(&conn, || around(&conn, &[], anchor, 0, 0));
    assert_eq!(window.turns.len(), 1, "{window:?}");
    assert!(window.turns[0].text.contains(INSIDE_WORD), "{window:?}");
    assert_eq!(read.block_rows, 1, "{read:?}");
    assert_eq!(read.blocks_decompressed, 1);
}

/// Block reads for context windows: a window whose turns span k blocks fetches
/// k rows and decompresses k blocks, each once though two turns share one.
#[test]
fn a_context_window_spanning_k_blocks_reads_k_rows() {
    let bench = bench();
    bench.spanning();
    let conn = bench.conn();

    let ids = [turn_at(&conn, SPANNING, 0), turn_at(&conn, SPANNING, 1)];
    let k = testkit::covered_blocks(&conn, &ids);
    assert!(k >= 3, "the window must span three or more blocks: {k}");
    let (window, read) = read_by(&conn, || around(&conn, &[], ids[1], 1, 0));
    assert_eq!(window.turns.len(), 2, "{window:?}");
    assert_eq!(read.block_rows, k, "{read:?}");
    assert_eq!(read.blocks_decompressed, k);
}

fn around(
    conn: &Connection,
    exclusions: &[&str],
    anchor: i64,
    before: usize,
    after: usize,
) -> Window {
    scoped_around(conn, exclusions, &Scope::Everything, anchor, before, after)
}

/// The same window, scoped, which is what an MCP client's default reaches.
fn scoped_around(
    conn: &Connection,
    exclusions: &[&str],
    scope: &Scope,
    anchor: i64,
    before: usize,
    after: usize,
) -> Window {
    context::window(conn, &config(exclusions), scope, anchor, before, after).unwrap()
}

/// The turns on either side of a hit, in `turn_seq` order.
#[test]
fn a_window_returns_the_requested_turns_in_turn_seq_order() {
    let bench = bench();
    let conn = bench.conn();

    let anchor = turn_at(&conn, "session-recall.jsonl", 2);
    let window = around(&conn, &[], anchor, 2, 2);

    assert_eq!(window.reason, None);
    let seqs: Vec<i64> = window.turns.iter().map(|turn| turn.turn_seq).collect();
    assert_eq!(seqs, vec![0, 1, 2, 3, 4]);
    assert_eq!(window.turns.iter().filter(|turn| turn.is_anchor).count(), 1);
    assert_eq!(window.turns[2].turn_id, anchor);
    assert!(window.at_session_start, "seq 0 is the session's first turn");
    assert!(!window.at_session_end, "seq 5 is still ahead");

    // The text comes with them, projected the way the index projected it.
    assert!(window
        .turns
        .iter()
        .all(|turn| !turn.text.is_empty() && !turn.text.contains("\"type\"")));

    // Asking for more than the session holds is a short window, not an error.
    let whole = around(&conn, &[], anchor, MAX_CONTEXT_SIDE, MAX_CONTEXT_SIDE);
    assert!(whole.at_session_start && whole.at_session_end);
    assert_eq!(whole.turns.len(), 6);
}

/// `turn_seq` order, never timestamp order.
///
/// Half of all real sessions carry a record whose timestamp goes backwards, so
/// a timestamp sort would show a reply before the prompt it answers in half the
/// archive. This session's clock runs backwards on purpose.
#[test]
fn a_window_is_ordered_by_turn_seq_and_not_by_timestamp() {
    let bench = bench();
    bench.timeline(
        "backwards.jsonl",
        &[
            "2026-08-12T23:00:04.000Z",
            "2026-08-12T23:00:03.000Z",
            "2026-08-12T23:00:02.000Z",
            "2026-08-12T23:00:01.000Z",
            "2026-08-12T23:00:00.000Z",
        ],
    );
    let conn = bench.conn();

    let anchor = turn_at(&conn, "backwards.jsonl", 2);
    let window = around(&conn, &[], anchor, 2, 2);

    let seqs: Vec<i64> = window.turns.iter().map(|turn| turn.turn_seq).collect();
    assert_eq!(seqs, vec![0, 1, 2, 3, 4]);

    let stamps: Vec<&str> = window
        .turns
        .iter()
        .map(|turn| turn.ts.as_deref().unwrap())
        .collect();
    let mut sorted = stamps.clone();
    sorted.sort_unstable();
    assert_ne!(
        stamps, sorted,
        "the fixture's clock must go backwards or this asserts nothing"
    );
}

/// The window stops at the session and hands back the link it did not follow.
#[test]
fn a_window_stops_at_the_session_boundary() {
    let bench = bench();
    let conn = bench.conn();

    let first = turn_at(&conn, "session-continuation.jsonl", 0);
    let window = around(&conn, &[], first, 5, 1);

    assert!(window.at_session_start);
    assert_eq!(window.turns[0].turn_id, first);
    assert!(
        window.turns[0].is_anchor,
        "nothing before the first turn of the file, however much was asked for"
    );
    assert!(
        window.turns.iter().all(|turn| turn.turn_seq >= 0),
        "{:?}",
        window.turns
    );
    assert!(
        window.continues_from.is_some(),
        "this fixture continues another session, and the window returns the link \
         rather than walking it"
    );
    // Every returned turn belongs to the one session.
    let ids: Vec<i64> = window.turns.iter().map(|turn| turn.turn_id).collect();
    for id in ids {
        let key: String = conn
            .query_row("SELECT session_key FROM turns WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(key.ends_with("session-continuation.jsonl"), "{key}");
    }
}

/// A turn of an excluded project has no window, and at `*` its reason is the
/// one an unarchived turn gets: naming the project would confirm the turn
/// exists and say what the excluded project is called.
#[test]
fn a_window_into_an_excluded_project_is_empty_with_a_reason() {
    let bench = bench();
    let conn = bench.conn();

    let alpha = testkit::fixture_project("session-recall.jsonl", &bench.root);
    let alpha_key = alpha.to_string_lossy().into_owned();
    let anchor = turn_at(&conn, "session-recall.jsonl", 2);

    assert!(!around(&conn, &[], anchor, 1, 1).turns.is_empty());

    let (hidden, read) = read_by(&conn, || around(&conn, &[&alpha_key], anchor, 1, 1));
    assert!(hidden.turns.is_empty());
    assert_eq!(hidden.reason, Some(Reason::NoSuchTurn { turn_id: anchor }));
    assert_eq!(read, Default::default(), "an excluded anchor read a row");

    // And a turn that is not archived at all is a reason too, not a panic.
    let missing = around(&conn, &[], -1, 1, 1);
    assert!(missing.turns.is_empty());
    assert_eq!(missing.reason, Some(Reason::NoSuchTurn { turn_id: -1 }));
}

/// One directory is routinely both one row's `project` and another row's
/// `project_pre_worktree`, and the caller standing in it must be scoped to the
/// row that names it directly.
///
/// This is the ordinary state of a machine that ingested from a worktree before
/// ingest folded the two keys together and again after, not a contrived store.
/// Both hits cover the directory at the same depth, so before the folded key
/// outranked the pre-folding one the tie fell to the projection's `ORDER BY`:
/// `/home/u/main` sorts before `/home/u/proj`, so a user standing in
/// `/home/u/proj` was scoped to `/home/u/main` - handed another project's turns
/// while their own stayed invisible.
#[test]
fn a_directory_that_is_also_another_rows_pre_worktree_key_scopes_to_itself() {
    use terminus_core::recall::scope::{self, Scope};

    let dir = tempfile::tempdir().unwrap();
    let store = terminus_core::Store::open(dir.path()).unwrap();
    let conn = store.conn();

    let insert = |key: &str, no: i64, project: &str, pre: Option<&str>| {
        testkit::plant_session(conn, key, no, &[0]);
        conn.execute(
            "INSERT INTO session_meta
                 (session_key, transcript_path, checksum, uncompressed_len,
                  project, project_pre_worktree)
             VALUES (?1, ?1, x'00', 0, ?2, ?3)",
            rusqlite::params![key, project, pre],
        )
        .unwrap();
    };
    // Written by a pre-folding binary run from the worktree itself.
    insert("a", 0, "/home/u/proj", None);
    // Written after folding, which maps that same worktree onto the repository.
    insert("b", 1, "/home/u/main", Some("/home/u/proj"));

    let scoped = scope::resolve(
        conn,
        &config(&[]),
        &Scope::Directory(std::path::PathBuf::from("/home/u/proj")),
    )
    .unwrap();
    assert_eq!(
        scoped.project(),
        Some("/home/u/proj"),
        "scoped to another project's key"
    );

    // A subdirectory resolves the same way, and so does the trailing-slash
    // spelling a shell completion produces.
    for spelling in ["/home/u/proj/src", "/home/u/proj/"] {
        let scoped = scope::resolve(
            conn,
            &config(&[]),
            &Scope::Directory(std::path::PathBuf::from(spelling)),
        )
        .unwrap();
        assert_eq!(scoped.project(), Some("/home/u/proj"), "{spelling}");
    }

    // The control: the folded key still resolves to itself, so ranking the
    // direct hit up did not break the case worktree folding exists for.
    let scoped = scope::resolve(
        conn,
        &config(&[]),
        &Scope::Directory(std::path::PathBuf::from("/home/u/main")),
    )
    .unwrap();
    assert_eq!(scoped.project(), Some("/home/u/main"));
}

/// All three MCP tools scope to the caller's project, and the context window is
/// the one that takes an id instead of a query.
///
/// Turn ids are densely enumerable - `session_no << 24 | turn_seq` - so a
/// window that scoped nothing walks out of the caller's project one id at a
/// time, no search required. The search half of the same layer refuses those
/// rows with `AND m.project = ?`; this is the second door.
#[test]
fn a_context_window_is_scoped_like_a_search_is() {
    let bench = bench();
    let conn = bench.conn();

    let anchor = turn_at(&conn, "session-recall.jsonl", 2);
    let mine: String = conn
        .query_row(
            "SELECT m.project FROM turns t
               JOIN session_meta m USING (session_key) WHERE t.id = ?1",
            [anchor],
            |r| r.get(0),
        )
        .unwrap();

    // A project the archive holds that is not the anchor's.
    let other: String = conn
        .query_row(
            "SELECT DISTINCT project FROM session_meta
              WHERE project IS NOT NULL AND project <> ?1 ORDER BY project LIMIT 1",
            [&mine],
            |r| r.get(0),
        )
        .expect("the corpus must span more than one project for this to mean anything");

    // The control: unscoped, and scoped to its own project, the window answers.
    assert!(!around(&conn, &[], anchor, 2, 2).turns.is_empty());
    let own = scoped_around(&conn, &[], &Scope::parse(&mine), anchor, 2, 2);
    assert!(!own.turns.is_empty(), "{own:?}");
    assert_eq!(own.reason, None);

    // Standing in another project, that id is not the caller's to read.
    let (across, read) = read_by(&conn, || {
        scoped_around(&conn, &[], &Scope::parse(&other), anchor, 2, 2)
    });
    assert_eq!(
        read,
        Default::default(),
        "an out-of-scope anchor read a row"
    );
    assert!(
        across.turns.is_empty(),
        "a context window read across a project boundary: {across:?}"
    );
    // Reported as absent rather than as somebody else's, so the answer does not
    // confirm that another project holds the id.
    assert_eq!(across.reason, Some(Reason::NoSuchTurn { turn_id: anchor }));
}

/// The `Authorization: Bearer` value planted in `session-secrets.jsonl`.
const AUTHZ_SENTINEL: &str = "sk-VBEGRESS-authz-9f2";

/// The fragment every planted sentinel of that fixture shares.
///
/// Asserted on rather than the one value under test because a window returns a
/// run of neighbouring turns at once, several of which carry a secret of some
/// other shape: one survivor of any shape is a leak, and naming only the
/// `Authorization` one would miss it.
const SENTINEL_MARK: &str = "VBEGRESS";

/// The whole of `session-secrets.jsonl` as one window, anchored on the turn
/// that quotes an `Authorization` header.
fn secrets_window(bench: &Bench, conn: &Connection, on: bool) -> Window {
    let anchors = turns_whose_record_contains(conn, AUTHZ_SENTINEL);
    assert_eq!(anchors.len(), 1, "one planted authz turn: {anchors:?}");
    context::window(
        conn,
        &bench.redacting(on),
        &Scope::Everything,
        anchors[0],
        MAX_CONTEXT_SIDE,
        MAX_CONTEXT_SIDE,
    )
    .unwrap()
}

/// Every turn's text of a window, joined - which is the whole of what the tool
/// hands the model as prose.
fn window_text(window: &Window) -> String {
    assert!(!window.turns.is_empty(), "{window:?}");
    window
        .turns
        .iter()
        .map(|turn| turn.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The default, stated as an assertion: with the knob absent a window says
/// exactly what the archive holds.
#[test]
fn an_unfiltered_context_window_returns_the_planted_credentials_whole() {
    let bench = bench();
    let conn = bench.conn();
    let text = window_text(&secrets_window(&bench, &conn, false));

    assert!(text.contains(AUTHZ_SENTINEL), "{text}");
}

/// `redact_recall` over `recall_context`: a window is hook and MCP output, so
/// the knob filters it.
///
/// The filter is applied by the same `excerpt::of_record_with` argument the
/// search path passes, so it runs over the full projection before any window is
/// cut - and nothing scrubs `ContextTurn::text` afterwards, which is why the
/// marker below survives into the assertion intact rather than being re-read as
/// a value by a second pass.
#[test]
fn the_knob_takes_every_planted_credential_out_of_a_context_window() {
    let bench = bench();
    let conn = bench.conn();

    let raw = secrets_window(&bench, &conn, false);
    let filtered = secrets_window(&bench, &conn, true);
    let (raw_text, filtered_text) = (window_text(&raw), window_text(&filtered));

    // The premise: this window really does carry credential-bearing text, so
    // what follows is about the filter and not about a window that moved.
    assert!(raw_text.contains(AUTHZ_SENTINEL), "{raw_text}");

    assert!(
        filtered_text.contains(REDACTED),
        "a filtered window names what went:\n{filtered_text}"
    );
    for absent in [AUTHZ_SENTINEL, SENTINEL_MARK, "authz"] {
        assert!(
            !filtered_text.contains(absent),
            "{absent:?} survived into the window:\n{filtered_text}"
        );
    }

    // Only the text changes. Which turns came back, in which order, and every
    // fact about where the window stopped are the same in both settings: this
    // is a filter on what a turn says, never on which turns answered.
    assert_eq!(
        filtered
            .turns
            .iter()
            .map(|turn| (turn.turn_id, turn.turn_seq, turn.is_anchor))
            .collect::<Vec<_>>(),
        raw.turns
            .iter()
            .map(|turn| (turn.turn_id, turn.turn_seq, turn.is_anchor))
            .collect::<Vec<_>>(),
    );
    assert_eq!(filtered.at_session_start, raw.at_session_start);
    assert_eq!(filtered.at_session_end, raw.at_session_end);
    assert_eq!(filtered.continues_from, raw.continues_from);
    assert_eq!(filtered.reason, raw.reason);
}

/// The control: a window over a project with nothing credential-shaped in it is
/// the same text in both settings.
///
/// Here because the tolerated failure direction of the rule set is
/// over-matching, and this is where a length floor low enough to fire on
/// ordinary English would show.
#[test]
fn the_knob_leaves_an_ordinary_context_window_exactly_as_it_was() {
    let bench = bench();
    let conn = bench.conn();
    let anchor = turn_at(&conn, "session-recall.jsonl", 2);

    let text = |on: bool| {
        window_text(
            &context::window(
                &conn,
                &bench.redacting(on),
                &Scope::Everything,
                anchor,
                MAX_CONTEXT_SIDE,
                MAX_CONTEXT_SIDE,
            )
            .unwrap(),
        )
    };

    assert_eq!(text(true), text(false));
}

// ---------------------------------------------------------------------------
// The verbatim record behind a turn id
// ---------------------------------------------------------------------------

/// The records for a list of ids, over every project.
fn fetch(conn: &Connection, exclusions: &[&str], ids: &[i64]) -> get::Fetched {
    scoped_fetch(conn, exclusions, &Scope::Everything, ids)
}

fn scoped_fetch(
    conn: &Connection,
    exclusions: &[&str],
    scope: &Scope,
    ids: &[i64],
) -> get::Fetched {
    get::records(conn, &config(exclusions), scope, ids).unwrap()
}

/// Ids across three sessions fetch each covering row once, not once per
/// id. Two ids are taken from one session and one block precisely so "one
/// fetch per row" and "one fetch per id" give different numbers.
#[test]
fn ids_across_three_sessions_fetch_each_covering_row_once() {
    let bench = bench();
    let conn = bench.conn();

    let ids = [
        turn_at(&conn, "session-recall.jsonl", 0),
        turn_at(&conn, "session-recall.jsonl", 3),
        turn_at(&conn, "session-basic.jsonl", 0),
        turn_at(&conn, "session-errors-a.jsonl", 0),
    ];
    let (fetched, read) = read_by(&conn, || fetch(&conn, &[], &ids));

    assert_eq!(fetched.records.len(), 4, "{fetched:?}");
    assert!(fetched.absent.is_empty(), "{fetched:?}");
    let covered = testkit::covered_blocks(&conn, &ids);
    assert_eq!(covered, 3, "the two session-recall ids must share a row");
    assert_eq!(
        read.block_rows, covered,
        "four ids over three rows must fetch three rows: {fetched:?}"
    );
    assert_eq!(read.blocks_decompressed, covered);

    // Answered in the order they were asked for, which is what makes the output
    // of `terminus show a b c` readable.
    let returned: Vec<i64> = fetched.records.iter().map(|r| r.turn_id).collect();
    assert_eq!(returned, ids.to_vec());
}

/// The bytes handed back are the record's own line, not a projection of it.
///
/// This is the read that answers "what exactly was said", so the comparison is
/// against the fixture file's own bytes and not against anything the store
/// derived. A projection would still be prose about the right turn and would
/// pass any test that only checked the turn was found.
#[test]
fn the_returned_bytes_are_the_records_own_line() {
    let bench = bench();
    let conn = bench.conn();

    let id = turn_at(&conn, "session-recall.jsonl", 1);
    let fetched = fetch(&conn, &[], &[id]);
    let body = fetched.records[0]
        .body
        .as_ref()
        .expect("an archived turn has a body");

    // The fixture's own second line, rooted the way the bench ingested it.
    let text = String::from_utf8(testkit::fixture_bytes("session-recall.jsonl")).unwrap();
    let expected = text
        .replace(
            testkit::FIXTURE_ROOT_TOKEN,
            &bench.root.to_string_lossy().replace('\\', "\\\\"),
        )
        .lines()
        .nth(1)
        .expect("the fixture has a second line")
        .to_owned();

    assert_eq!(
        String::from_utf8(body.clone()).unwrap(),
        expected,
        "the body is not the transcript's own line"
    );
    // And it really is the raw record rather than the projection: the JSON
    // scaffolding is in it, which is exactly what an excerpt strips.
    assert!(body.starts_with(b"{\""), "{:?}", &body[..8.min(body.len())]);
    assert!(!fetched.records[0].body_evicted);
}

/// The one turn of `session-secrets.jsonl` that quotes an `Authorization`
/// header, paired with the fixture's own line for it - rooted the way the bench
/// ingested it, so the comparison is against the bytes that were archived.
fn authz_turn(bench: &Bench, conn: &Connection) -> (i64, String) {
    let ids = turns_whose_record_contains(conn, AUTHZ_SENTINEL);
    assert_eq!(ids.len(), 1, "one planted authz turn: {ids:?}");

    let text = String::from_utf8(testkit::fixture_bytes("session-secrets.jsonl")).unwrap();
    let line = text
        .replace(
            testkit::FIXTURE_ROOT_TOKEN,
            &bench.root.to_string_lossy().replace('\\', "\\\\"),
        )
        .lines()
        .find(|line| line.contains(AUTHZ_SENTINEL))
        .expect("the fixture plants an Authorization header")
        .to_owned();

    (ids[0], line)
}

/// One id's body, read under a config that has been through a real
/// `terminus.toml`.
fn body_under(bench: &Bench, conn: &Connection, id: i64, on: bool) -> Vec<u8> {
    get::records(conn, &bench.redacting(on), &Scope::Everything, &[id])
        .unwrap()
        .records
        .first()
        .and_then(|record| record.body.clone())
        .expect("an archived turn has a body")
}

/// Byte-exactness, restated against the knob: absent, this read is still
/// the archived line and nothing else.
///
/// Separate from `the_returned_bytes_are_the_records_own_line` on purpose. That
/// test reads through a `Config::from_parts`; this one reads through a config
/// loaded from a `terminus.toml` that spells the key out as `false`, which is
/// the shape a user who once turned the knob on and then off again leaves
/// behind.
#[test]
fn an_unfiltered_get_returns_the_archived_line_byte_for_byte() {
    let bench = bench();
    let conn = bench.conn();
    let (id, line) = authz_turn(&bench, &conn);

    assert_eq!(body_under(&bench, &conn, id, false), line.as_bytes());
}

/// `redact_recall` over `recall_get`: the body is model-facing too, so the knob
/// filters it - and filters the copy, never the archive.
///
/// The `"uuid"` and `"type"` assertions are what separate a filtered line from a
/// stub: this is still the archived record with its JSON scaffolding intact, and
/// only the credential inside it went.
#[test]
fn the_knob_filters_the_body_and_leaves_the_archived_line_alone() {
    let bench = bench();
    let conn = bench.conn();
    let (id, line) = authz_turn(&bench, &conn);

    let filtered = String::from_utf8(body_under(&bench, &conn, id, true)).unwrap();

    // The premise: the line really does carry the credential, so what follows is
    // about the filter and not about a turn that moved.
    assert!(line.contains(AUTHZ_SENTINEL), "{line}");

    assert!(
        filtered.contains(REDACTED),
        "a filtered body names what went:\n{filtered}"
    );
    for absent in [AUTHZ_SENTINEL, SENTINEL_MARK, "authz"] {
        assert!(
            !filtered.contains(absent),
            "{absent:?} survived into the body:\n{filtered}"
        );
    }
    for present in ["\"uuid\"", "\"type\""] {
        assert!(
            filtered.contains(present),
            "the body is no longer the archived line, it is a stub:\n{filtered}"
        );
    }

    // And the archive is untouched: the same id read again with the knob absent
    // is the fixture's own line, byte for byte.
    assert_eq!(body_under(&bench, &conn, id, false), line.as_bytes());
}

/// `body_evicted` comes off `session_meta.is_evicted` and nowhere else, and the
/// record still comes back.
///
/// The test sets the column directly rather than running retention, so the
/// blob stays intact and the flag is read off the column alone. The half that
/// matters is the blob read that does NOT happen: a corrupt blob is what
/// `terminus verify` reports, and a failed read allowed to look like an
/// eviction would report silent data loss as retention working correctly.
#[test]
fn an_evicted_session_returns_the_record_flagged_and_reads_none_of_its_rows() {
    let bench = bench();
    let conn = bench.conn();

    let evicted = turn_at(&conn, "session-basic.jsonl", 0);
    let intact = turn_at(&conn, "session-recall.jsonl", 0);
    conn.execute(
        "UPDATE session_meta SET is_evicted = 1
          WHERE session_key = (SELECT session_key FROM turns WHERE id = ?1)",
        [evicted],
    )
    .unwrap();

    let (fetched, read) = read_by(&conn, || fetch(&conn, &[], &[evicted, intact]));
    assert_eq!(fetched.records.len(), 2, "{fetched:?}");

    let gone = &fetched.records[0];
    assert_eq!(gone.turn_id, evicted);
    assert!(gone.body_evicted, "{gone:?}");
    assert_eq!(gone.body, None, "an evicted record carries no body");
    // Every other field is still there: the turn is known, only its bytes are
    // not, which is what makes this a retention answer rather than an error.
    assert!(!gone.session_key.is_empty());
    assert_eq!(gone.record_type, "user");

    let kept = &fetched.records[1];
    assert!(!kept.body_evicted, "{kept:?}");
    assert!(kept.body.is_some());

    // Only the intact record's rows, for the one session that still has a
    // body to read.
    assert_eq!(
        read.block_rows,
        testkit::covered_blocks(&conn, &[intact]),
        "the evicted session's rows were read anyway: {fetched:?}"
    );
}

/// An id the archive does not hold is a reason, never an error.
///
/// Asking for four ids of which one is unknown returns the three records and
/// says what happened to the fourth; failing the call would lose the three.
#[test]
fn an_unknown_id_is_a_reason_and_not_an_error() {
    let bench = bench();
    let conn = bench.conn();

    let known = turn_at(&conn, "session-recall.jsonl", 0);
    let unknown: i64 = conn
        .query_row("SELECT max(id) + 1000 FROM turns", [], |r| r.get(0))
        .unwrap();

    let (fetched, read) = read_by(&conn, || fetch(&conn, &[], &[known, unknown]));
    assert_eq!(fetched.records.len(), 1, "{fetched:?}");
    assert_eq!(fetched.records[0].turn_id, known);
    assert_eq!(
        fetched.absent,
        vec![get::Absent {
            turn_id: unknown,
            reason: Reason::NoSuchTurn { turn_id: unknown },
        }],
        "{fetched:?}"
    );
    // No row was read for it either.
    assert_eq!(read.block_rows, testkit::covered_blocks(&conn, &[known]));
}

/// The same id twice is answered once.
#[test]
fn a_repeated_id_is_answered_once() {
    let bench = bench();
    let conn = bench.conn();
    let id = turn_at(&conn, "session-recall.jsonl", 0);

    let (fetched, read) = read_by(&conn, || fetch(&conn, &[], &[id, id, id]));
    assert_eq!(fetched.records.len(), 1, "{fetched:?}");
    assert_eq!(read.block_rows, testkit::covered_blocks(&conn, &[id]));
}

/// Block reads for `recall_get`: a record inside one block of a session of
/// three or more fetches that one row and decompresses that one block.
#[test]
fn a_get_of_a_turn_inside_one_block_reads_one_row() {
    let bench = bench();
    bench.spanning();
    let conn = bench.conn();

    let id = turn_at(&conn, SPANNING, 1);
    assert_eq!(testkit::covered_blocks(&conn, &[id]), 1);
    let (fetched, read) = read_by(&conn, || fetch(&conn, &[], &[id]));
    assert!(fetched.records[0].body.is_some(), "{fetched:?}");
    assert_eq!(read.block_rows, 1, "{read:?}");
    assert_eq!(read.blocks_decompressed, 1);
}

/// Block reads for `recall_get`: a record spanning k blocks fetches k rows and
/// decompresses k blocks.
#[test]
fn a_get_of_a_turn_spanning_k_blocks_reads_k_rows() {
    let bench = bench();
    bench.spanning();
    let conn = bench.conn();

    let id = turn_at(&conn, SPANNING, 0);
    let k = testkit::covered_blocks(&conn, &[id]);
    assert!(k >= 3, "the turn must span three or more blocks: {k}");
    let (fetched, read) = read_by(&conn, || fetch(&conn, &[], &[id]));
    assert!(fetched.records[0].body.is_some(), "{fetched:?}");
    assert_eq!(read.block_rows, k, "{read:?}");
    assert_eq!(read.blocks_decompressed, k);
}

/// All three tools scope to the caller's project, and ids are densely
/// enumerable, so a get standing in another project may not read this one's
/// turns.
///
/// Reported as absent rather than as somebody else's, for the reason
/// `a_context_window_is_scoped_like_a_search_is` gives: a distinct reason would
/// confirm that another project holds that id.
#[test]
fn a_get_is_scoped_like_a_search_is() {
    let bench = bench();
    let conn = bench.conn();

    let id = turn_at(&conn, "session-recall.jsonl", 0);
    let mine: String = conn
        .query_row(
            "SELECT m.project FROM turns t
               JOIN session_meta m USING (session_key) WHERE t.id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    let other: String = conn
        .query_row(
            "SELECT DISTINCT project FROM session_meta
              WHERE project IS NOT NULL AND project <> ?1 ORDER BY project LIMIT 1",
            [&mine],
            |r| r.get(0),
        )
        .expect("the corpus must span more than one project");

    let own = scoped_fetch(&conn, &[], &Scope::parse(&mine), &[id]);
    assert_eq!(own.records.len(), 1, "{own:?}");

    let (across, read) = read_by(&conn, || {
        scoped_fetch(&conn, &[], &Scope::parse(&other), &[id])
    });
    assert!(across.records.is_empty(), "{across:?}");
    assert_eq!(
        across.absent,
        vec![get::Absent {
            turn_id: id,
            reason: Reason::NoSuchTurn { turn_id: id },
        }]
    );
    assert_eq!(read, Default::default(), "an out-of-scope id read a row");
}

/// A turn of an excluded project is absent, and at `*` its reason is the one an
/// unarchived id gets, so the answer neither confirms the id nor names the
/// project.
///
/// Exclusion holds through this door too: it applies on every read path, and
/// `recall_get` is the one that would hand back the whole record rather than a
/// snippet of it.
#[test]
fn a_get_of_an_excluded_projects_turn_is_absent_with_a_reason() {
    let bench = bench();
    let conn = bench.conn();

    let id = turn_at(&conn, "session-recall.jsonl", 0);
    let project = testkit::fixture_project("session-recall.jsonl", &bench.root);
    let excluded = project.to_string_lossy().into_owned();

    let (fetched, read) = read_by(&conn, || {
        scoped_fetch(&conn, &[&excluded], &Scope::Everything, &[id])
    });
    assert!(fetched.records.is_empty(), "{fetched:?}");
    assert_eq!(fetched.absent.len(), 1, "{fetched:?}");
    assert_eq!(
        fetched.absent[0].reason,
        Reason::NoSuchTurn { turn_id: id },
        "{fetched:?}"
    );
    assert_eq!(read, Default::default(), "an excluded turn read a row");
}

/// A turn excluded only by its worktree key is `NoSuchTurn` to get and to
/// context, at `*` and at its own repository's scope.
///
/// Ingest folds a worktree session into its repository, so at the repository's
/// scope the scope check passes and only the pre-worktree check refuses the
/// turn. The other exclusion tests for both doors exclude a whole project,
/// which the `project` check alone refuses.
#[test]
fn a_turn_excluded_only_by_its_worktree_key_is_refused_by_get_and_context() {
    let bench = bench();
    // Directories nothing creates, so project identity degrades to the path.
    let repo = bench.work.join("zeta");
    let worktree = repo.join(".claude/worktrees/wt-a");
    let session = |cwd: &std::path::Path, id: &str, token: &str| {
        let mut body = String::new();
        for n in 0..3 {
            let line = serde_json::json!({
                "parentUuid": null,
                "isSidechain": false,
                "cwd": cwd.to_string_lossy(),
                "sessionId": id,
                "type": "user",
                "uuid": format!("{}-0000-4000-8000-{n:012}", &id[..8]),
                "timestamp": format!("2026-08-12T22:00:{n:02}.000Z"),
                "message": {
                    "role": "user",
                    "content": [{"type": "text", "text": format!("{token} line {n}")}],
                },
            });
            body.push_str(&line.to_string());
            body.push('\n');
        }
        body
    };
    bench.archive(
        "zeta-repo.jsonl",
        &session(&repo, "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "repoword"),
    );
    bench.archive(
        "zeta-forked.jsonl",
        &session(
            &worktree,
            "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
            "forkword",
        ),
    );

    let conn = bench.conn();
    let repo_key = repo.to_string_lossy().into_owned();
    let worktree_key = worktree.to_string_lossy().into_owned();
    let forked = turn_at(&conn, "zeta-forked.jsonl", 1);
    let plain = turn_at(&conn, "zeta-repo.jsonl", 1);

    // The premise: ingest folded the worktree session into the repository.
    let (project, pre): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT m.project, m.project_pre_worktree FROM turns t
               JOIN session_meta m USING (session_key) WHERE t.id = ?1",
            [forked],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(project.as_deref(), Some(repo_key.as_str()), "it folded");
    assert_eq!(pre.as_deref(), Some(worktree_key.as_str()));

    let excluded: &[&str] = &[&worktree_key];
    for scope in [Scope::Everything, Scope::parse(&repo_key)] {
        let fetched = scoped_fetch(&conn, excluded, &scope, &[forked]);
        assert!(fetched.records.is_empty(), "{scope:?}: {fetched:?}");
        assert_eq!(
            fetched.absent,
            vec![get::Absent {
                turn_id: forked,
                reason: Reason::NoSuchTurn { turn_id: forked },
            }],
            "{scope:?}"
        );

        let window = scoped_around(&conn, excluded, &scope, forked, 1, 1);
        assert!(window.turns.is_empty(), "{scope:?}: {window:?}");
        assert_eq!(
            window.reason,
            Some(Reason::NoSuchTurn { turn_id: forked }),
            "{scope:?}"
        );

        // The controls: under the same exclusion the repository's own turn is
        // served, and with nothing excluded so is the worktree turn.
        let own = scoped_fetch(&conn, excluded, &scope, &[plain]);
        assert_eq!(own.records.len(), 1, "{scope:?}: {own:?}");
        let own = scoped_around(&conn, excluded, &scope, plain, 1, 1);
        assert!(!own.turns.is_empty(), "{scope:?}: {own:?}");

        let open = scoped_fetch(&conn, &[], &scope, &[forked]);
        assert_eq!(open.records.len(), 1, "{scope:?}: {open:?}");
        let open = scoped_around(&conn, &[], &scope, forked, 1, 1);
        assert!(!open.turns.is_empty(), "{scope:?}: {open:?}");
    }
}

/// Excluding the filesystem root reads nothing through either turn-id door, and
/// each answers with the reason a search gets.
#[test]
fn excluding_the_root_is_answered_by_get_and_context_and_reads_nothing() {
    let bench = bench();
    let conn = bench.conn();
    let id = turn_at(&conn, "session-recall.jsonl", 2);

    let (fetched, read) = read_by(&conn, || fetch(&conn, &["/"], &[id]));
    assert_eq!(
        fetched.reason,
        Some(Reason::EverythingExcluded),
        "{fetched:?}"
    );
    assert!(fetched.records.is_empty(), "{fetched:?}");
    assert_eq!(read, Default::default(), "get read under /");

    let (window, read) = read_by(&conn, || around(&conn, &["/"], id, 1, 1));
    assert_eq!(
        window.reason,
        Some(Reason::EverythingExcluded),
        "{window:?}"
    );
    assert!(window.turns.is_empty(), "{window:?}");
    assert_eq!(read, Default::default(), "context read under /");
}

/// A session with no `session_meta` row is served at `*` and refused under a
/// named project, by get and by context: the LEFT join admits it and the
/// project clause cannot match a null.
#[test]
fn a_turn_with_no_meta_row_is_served_at_star_and_refused_under_a_name() {
    let bench = bench();
    let conn = bench.conn();
    let id = turn_at(&conn, "session-recall.jsonl", 2);
    let key: String = conn
        .query_row("SELECT session_key FROM turns WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap();
    conn.execute("DELETE FROM session_meta WHERE session_key = ?1", [&key])
        .unwrap();
    // A project another session still holds, or the scope resolves to
    // `UnknownProject` and says nothing about the join.
    let named: String = conn
        .query_row(
            "SELECT project FROM session_meta WHERE project IS NOT NULL
              ORDER BY project LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();

    let fetched = fetch(&conn, &[], &[id]);
    assert_eq!(fetched.records.len(), 1, "{fetched:?}");
    assert_eq!(fetched.records[0].project, None);
    let window = around(&conn, &[], id, 1, 1);
    assert_eq!(window.reason, None, "{window:?}");
    assert!(window.turns.iter().any(|turn| turn.is_anchor), "{window:?}");

    let scope = Scope::parse(&named);
    let fetched = scoped_fetch(&conn, &[], &scope, &[id]);
    assert!(fetched.records.is_empty(), "{fetched:?}");
    assert_eq!(
        fetched.reason, None,
        "the scope itself resolved: {fetched:?}"
    );
    assert_eq!(
        fetched.absent,
        vec![get::Absent {
            turn_id: id,
            reason: Reason::NoSuchTurn { turn_id: id },
        }]
    );
    let window = scoped_around(&conn, &[], &scope, id, 1, 1);
    assert!(window.turns.is_empty(), "{window:?}");
    assert_eq!(window.reason, Some(Reason::NoSuchTurn { turn_id: id }));
}
