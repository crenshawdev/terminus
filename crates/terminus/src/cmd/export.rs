//! `terminus export <dir>`: the archive in a portable form, and a manifest that
//! says what that is.
//!
//! **The portable form is the transcript.** One `.jsonl` file per session,
//! holding that session's uncompressed stream exactly as the archive stores it.
//! It is the form the data arrived in and the form any future importer would
//! read, and it needs no terminus build to open. A copy of the store file is
//! deliberately NOT what this is - that is a snapshot, and it carries the
//! derived tables, the decision log and the observations along with it.
//!
//! **Nothing is redacted on the way out, and that is why the notice exists.**
//! Redaction is keyed on destination, never on operation, and a
//! directory the user named is not egress - the bytes are already on this
//! machine and the user asked for them here. What that leaves is a directory of
//! plaintext transcripts somewhere a user may not have thought about, so
//! [`NOTICE`] is written into the manifest AND printed, in words, before the
//! counts. Saying it is the mitigation; filtering would be a different product.
//!
//! **It refuses rather than merges.** A destination that already holds anything
//! is left exactly as it is. An export interleaved with an older one is a
//! manifest that describes some of the files beside it, and overwriting a file
//! this command did not write is not a thing it may do at all.
//!
//! Sessions come from core listing statements that carry the scope predicate.
//! Export is a read path and exclusion binds every read path alike: a project
//! the user excluded is not written out to a directory they may hand to someone
//! else.
//!
//! **`--stdout` is the same bytes for a reader that keeps none of them.** A tool
//! that recomputes something from the archive on every run wants only the
//! sessions that changed, piped, with nothing landing on disk. Keys come on
//! stdin and each session's lines follow one header line naming it.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use terminus_core::recall::listing;
use terminus_core::recall::scope::{self, Scope};
use terminus_core::store::{archive, ARCHIVE_FORMAT, META_ARCHIVE_FORMAT};

use super::json::Document;
use super::read::{self, Opened, Reader};
use super::{human, Failure};

/// The command name, which is also what the `--json` envelope reports.
const COMMAND: &str = "export";

/// The manifest's file name, which is also how a destination is recognized as
/// already holding an export.
const MANIFEST: &str = "manifest.json";

/// What this export is, said in the manifest and on the terminal both.
///
/// The export states in words what it contains. It is prose rather than a flag
/// because the reader who needs it is a person looking at a directory they just
/// created, and "unredacted: true" is not a sentence anyone reads as a warning.
const NOTICE: &str = "\
This export is the verbatim, unredacted transcripts: every prompt, tool call, tool result and \
assistant turn exactly as terminus archived them, with nothing removed and nothing masked. \
Terminus redacts at egress and keys that on the destination, and a directory you named is not \
egress - so nothing was filtered on the way out, and these files deserve the care you would give \
~/.claude/projects itself.
Not in this export: the derived tables and the search index, which rebuild from these bytes; the \
injection decision log; and the observations. A session marked evicted here has had its archived \
bytes reclaimed by retention, so its file is present and empty.";

/// [`NOTICE`] for `--stdout`, where there is no directory and no file.
const STREAM_NOTICE: &str = "\
This stream is the verbatim, unredacted transcripts: every prompt, tool call, tool result and \
assistant turn exactly as terminus archived them, with nothing removed and nothing masked. \
Terminus redacts at egress and keys that on the destination, and a pipe you set up is not \
egress - so nothing was filtered on the way out, and whatever reads it deserves the care you \
would give ~/.claude/projects itself.
Not in this stream: the derived tables and the search index, which rebuild from these bytes; the \
injection decision log; and the observations. A session marked evicted here has had its archived \
bytes reclaimed by retention, so its header line carries \"evicted\": true and no lines follow it.";

pub struct Args {
    pub target: Target,
    pub json: bool,
}

pub enum Target {
    Directory(PathBuf),
    Stdout,
}

pub fn run(args: Args) -> Result<(), Failure> {
    let reader = match read::open()? {
        Opened::Ready(reader) => reader,
        // Before the destination is touched: a machine that has never ingested
        // must not acquire an empty export directory by being asked a question.
        Opened::Nothing(reason) => {
            return read::empty(empty(&args), &reason, args.json)
        }
    };
    let destination = match args.target {
        Target::Directory(destination) => destination,
        Target::Stdout => return stream_out(&reader),
    };

    // Every refusal happens before one byte is written. A half-written export
    // beside a manifest that does not describe it is worse than no export.
    refuse_if_occupied(&destination)?;

    let written = write_export(&reader, &destination)?;

    if args.json {
        document(&destination, &written).emit();
        return Ok(());
    }

    // The notice first and the counts after it, so a user who reads one line
    // reads the one that matters.
    for line in NOTICE.lines() {
        outln!("{line}");
    }
    outln!();
    outln!("wrote          {}", destination.display());
    outln!("sessions       {}", written.sessions);
    outln!(
        "  evicted      {} (written as empty files, no body to write)",
        written.evicted
    );
    outln!("turns          {}", written.turns);
    outln!(
        "bytes          {} byte(s) ({})",
        written.bytes,
        human(written.bytes)
    );
    outln!("manifest       {}", destination.join(MANIFEST).display());
    Ok(())
}

/// `--stdout`: the requested sessions, each behind its header line.
fn stream_out(reader: &Reader) -> Result<(), Failure> {
    for line in STREAM_NOTICE.lines() {
        errln!("terminus: {line}");
    }
    let conn = reader.store().conn();
    let scoped = scope::resolve(conn, reader.config(), &Scope::Everything).map_err(op)?;
    let requested = requested_keys()?;

    let sessions: Vec<listing::Session> = match requested.is_empty() {
        true => listing::sessions(conn, &scoped).map_err(op)?,
        false => {
            let found = listing::sessions_by_key(conn, &scoped, &requested).map_err(op)?;
            let by_key: HashMap<&str, &listing::Session> = found
                .iter()
                .map(|session| (session.session_key.as_str(), session))
                .collect();
            requested
                .iter()
                .filter_map(|key| {
                    let session = by_key.get(key.as_str()).copied();
                    if session.is_none() {
                        not_found(key);
                    }
                    session.cloned()
                })
                .collect()
        }
    };

    for session in &sessions {
        let Some(Streamed { header, body }) = read_one(reader, session)? else {
            not_found(&session.session_key);
            continue;
        };
        let written =
            crate::out::try_write_raw(&header).and_then(|()| crate::out::try_write_raw(&body));
        match written {
            Ok(()) => {}
            // The reader stopped reading, so there is no one left to decode for.
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            Err(e) => return Err(Failure::Operational(format!("stdout: {e}"))),
        }
    }
    Ok(())
}

/// The session keys on stdin, one per line. None means every session.
fn requested_keys() -> Result<Vec<String>, Failure> {
    let text = io::read_to_string(io::stdin()).map_err(|e| {
        Failure::Misuse(format!("the session keys on stdin could not be read: {e}"))
    })?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
        .collect())
}

/// An excluded project's key lands here too, so it reads like one that isn't there.
fn not_found(key: &str) {
    errln!("terminus: {key}: not found");
}

/// One session's header line and bytes, read under one snapshot so the
/// watermark is the one those bytes were read under. `None` when retention
/// deleted the session after it was listed.
fn read_one(reader: &Reader, session: &listing::Session) -> Result<Option<Streamed>, Failure> {
    let key = &session.session_key;
    let fail = |e: &dyn std::fmt::Display| Failure::Operational(format!("{key}: {e}"));
    let tx = reader
        .store()
        .conn()
        .unchecked_transaction()
        .map_err(|e| fail(&e))?;
    let (exists, evicted, watermark): (bool, bool, Option<i64>) = tx
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sessions WHERE session_key = ?1),
                    coalesce((SELECT is_evicted FROM session_meta WHERE session_key = ?1), 0) <> 0,
                    (SELECT byte_offset FROM watermarks WHERE transcript_path = ?1)",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|e| fail(&e))?;
    if !exists {
        return Ok(None);
    }

    let mut fields = json!({
        "session_key": key,
        "project": session.project,
        "watermark": watermark,
    });
    let body = match evicted {
        true => {
            fields["evicted"] = true.into();
            Vec::new()
        }
        false => archive::stream(&tx, key)
            .map_err(|e| fail(&e))?
            .map_err(|e| fail(&format!("could not be read out of the archive: {e}")))?,
    };
    let mut header = json!({ "terminus": fields }).to_string().into_bytes();
    header.push(b'\n');
    Ok(Some(Streamed { header, body }))
}

/// One session as `--stdout` writes it.
struct Streamed {
    header: Vec<u8>,
    body: Vec<u8>,
}

/// What one export put on disk.
#[derive(Debug, Default)]
struct Written {
    sessions: i64,
    turns: i64,
    evicted: i64,
    bytes: u64,
}

/// A destination that already holds anything is refused, not merged into.
///
/// Stricter than "already holds an export" on purpose. Recognizing an export by
/// its manifest alone would let a second run overwrite same-named files in a
/// directory this command did not create - and a `.jsonl` a user put there
/// themselves is exactly the file that must not be silently replaced. Naming
/// the manifest when it is there is what tells the two cases apart for the
/// reader.
fn refuse_if_occupied(destination: &Path) -> Result<(), Failure> {
    let Ok(mut entries) = std::fs::read_dir(destination) else {
        // Missing is the ordinary case, and anything else - a file where the
        // directory should be, a permission error - surfaces from the create
        // below with the operating system's own words.
        return Ok(());
    };
    if entries.next().is_none() {
        return Ok(());
    }
    let already = destination.join(MANIFEST).exists();
    Err(Failure::Operational(format!(
        "{} {}; nothing was written. export writes a whole directory and never merges into one, \
         so name a directory that does not exist yet",
        destination.display(),
        match already {
            true => format!("already holds an export ({MANIFEST} is there)"),
            false => "is not empty".to_owned(),
        }
    )))
}

fn write_export(reader: &Reader, destination: &Path) -> Result<Written, Failure> {
    let conn = reader.store().conn();
    let scoped = scope::resolve(conn, reader.config(), &Scope::Everything).map_err(op)?;
    let sessions = listing::sessions(conn, &scoped).map_err(op)?;

    // Owner-only, and the leaf alone. An export is a directory of
    // plaintext transcripts, so it is terminus's own output even though the
    // user named the path - the mode rides the `mkdir` rather than a `chmod`
    // after it, and there is no instant at which the directory about to hold
    // every prompt anyone typed is readable by the rest of the machine. A
    // destination that already exists and is empty is accepted by
    // `refuse_if_occupied` above and keeps the mode its creator gave it: this
    // command narrows what it creates and nothing it merely found.
    terminus_core::owner_only::create_dir_all(destination).map_err(|e| {
        Failure::Operational(format!(
            "{} could not be created: {e}",
            destination.display()
        ))
    })?;

    let mut written = Written::default();
    let mut files: Vec<Value> = Vec::new();
    let mut projects: BTreeSet<Option<String>> = BTreeSet::new();
    let mut first: Option<String> = None;
    let mut last: Option<String> = None;

    for session in &sessions {
        // The flag is read again under the same snapshot as the stream: the
        // listing was read before the loop, and retention can evict a session
        // between that read and this one.
        let key = &session.session_key;
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| Failure::Operational(format!("{key}: {e}")))?;
        let evicted: bool = tx
            .query_row(
                "SELECT coalesce((SELECT is_evicted FROM session_meta WHERE session_key = ?1), 0) <> 0",
                [key],
                |r| r.get(0),
            )
            .map_err(|e| Failure::Operational(format!("{key}: {e}")))?;

        // An evicted session has no block rows, on purpose, so there is no
        // stream to read out of it. Its file is written empty rather than
        // skipped: the manifest names it either way, and a missing
        // file would read as an export that lost something.
        let stream = match evicted {
            true => Vec::new(),
            false => archive::stream(&tx, key)
                .map_err(|e| Failure::Operational(format!("{key}: {e}")))?
                .map_err(|e| {
                    Failure::Operational(format!("{key} could not be read out of the archive: {e}"))
                })?,
        };
        drop(tx);
        let name = file_name(session.session_no, &session.session_key);
        write_owner_only(&destination.join(&name), &stream)
            .map_err(|e| Failure::Operational(format!("{name} could not be written: {e}")))?;

        written.sessions += 1;
        written.turns += session.turns;
        written.evicted += i64::from(evicted);
        written.bytes += stream.len() as u64;
        projects.insert(session.project.clone());
        extend(&mut first, &session.first_turn_at, |a, b| b < a);
        extend(&mut last, &session.last_turn_at, |a, b| b > a);
        files.push(json!({
            "file": name,
            "session_key": session.session_key,
            "session_id": session.session_id,
            "project": session.project,
            "turns": session.turns,
            "bytes": stream.len(),
            "evicted": evicted,
            "first_turn_at": session.first_turn_at,
            "last_turn_at": session.last_turn_at,
        }));
    }

    // The archive format the STORE reports, not the constant this build was
    // compiled with. Every store this build opens answers 2, since any other
    // format is refused at open, and the manifest is read by whatever opens it
    // later, for which the store's own answer is the honest one.
    let archive_format = reader
        .store()
        .meta_int(META_ARCHIVE_FORMAT)
        .map_err(op)?
        .unwrap_or(ARCHIVE_FORMAT);

    let manifest = json!({
        "notice": NOTICE,
        "archive_format": archive_format,
        "sessions": written.sessions,
        "turns": written.turns,
        "evicted": written.evicted,
        "bytes": written.bytes,
        "projects": projects.into_iter().collect::<Vec<_>>(),
        "first_turn_at": first,
        "last_turn_at": last,
        "files": files,
    });
    let path = destination.join(MANIFEST);
    // Pretty-printed, unlike every other JSON this binary writes. The `--json`
    // envelope is one line because it is piped; a manifest is opened and read.
    let text = serde_json::to_string_pretty(&manifest)
        .map_err(|e| Failure::Operational(format!("the manifest could not be built: {e}")))?;
    write_owner_only(&path, format!("{text}\n").as_bytes()).map_err(|e| {
        Failure::Operational(format!("{} could not be written: {e}", path.display()))
    })?;
    Ok(written)
}

/// One export file, created 0600 and never overwritten.
///
/// Exclusive rather than the truncating create `std::fs::write` performs:
/// [`refuse_if_occupied`] has already established that the destination was
/// empty or absent, so a name that is already taken by the time this runs is
/// something else writing into the directory mid-export, and truncating that
/// file would be the one thing this command says it never does. The file holds
/// a whole session's unredacted transcript, so the mode has to ride the create.
fn write_owner_only(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    terminus_core::owner_only::create_new(path)?.write_all(bytes)
}

/// Widen a date range by one session's bound.
fn extend(bound: &mut Option<String>, candidate: &Option<String>, wider: fn(&str, &str) -> bool) {
    let Some(candidate) = candidate else { return };
    match bound {
        Some(current) if !wider(current, candidate) => {}
        _ => *bound = Some(candidate.clone()),
    }
}

/// The file one session is written to.
///
/// `session_no` first, so two sidecars that share the name `agent-alpha.jsonl`
/// under different parents cannot collide - the number is unique per store by
/// declaration. The transcript's own name follows it because that is what makes
/// a directory listing recognizable, reduced to the characters a filename may
/// safely carry: the source is a path off the user's filesystem, and nothing
/// about a name that arrived from outside gets to decide where a byte lands.
fn file_name(session_no: i64, session_key: &str) -> String {
    let stem: String = Path::new(session_key)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(
            |c| match c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                true => c,
                false => '_',
            },
        )
        .collect();
    let stem = stem.trim_start_matches('.').trim_end_matches(".jsonl");
    match stem.is_empty() {
        true => format!("{session_no:06}.jsonl"),
        false => format!("{session_no:06}-{stem}.jsonl"),
    }
}

/// The envelope for this command.
fn document(destination: &Path, written: &Written) -> Document {
    Document::new(COMMAND)
        .field("destination", destination.display().to_string())
        .field("manifest", destination.join(MANIFEST).display().to_string())
        .field("sessions", written.sessions)
        .field("turns", written.turns)
        .field("evicted", written.evicted)
        .field("bytes", written.bytes)
        // In the document as well as in the manifest, because a caller that
        // scripts this never sees the terminal output and is exactly the caller
        // most likely to be writing somewhere shared.
        .field("notice", NOTICE)
}

fn op(error: terminus_core::Error) -> Failure {
    Failure::Operational(error.to_string())
}

/// The document for an export that wrote nothing, naming the destination it was
/// given. The no-store answer, and what `main` writes when the command fails,
/// a destination that already holds something included.
pub(crate) fn empty(args: &Args) -> Document {
    match &args.target {
        Target::Directory(destination) => document(destination, &Written::default()),
        // Never emitted: `--json` with `--stdout` is refused at parse.
        Target::Stdout => Document::new(COMMAND),
    }
}

/// One positional destination or `--stdout`, and `--json`, so the loop rather
/// than `super::json_flag`.
///
/// A missing destination is misuse and not a default. There is no sensible
/// place to put an unredacted copy of every transcript that a user did not
/// name.
pub fn parse(parser: &mut lexopt::Parser) -> Result<Args, Failure> {
    use lexopt::prelude::*;

    let mut destination: Option<PathBuf> = None;
    let mut json = false;
    let mut stdout = false;
    while let Some(arg) = parser.next().map_err(|e| Failure::Misuse(e.to_string()))? {
        match arg {
            Long(super::JSON_FLAG) => json = true,
            Long("stdout") => stdout = true,
            Value(value) if destination.is_none() => destination = Some(PathBuf::from(value)),
            other => return Err(Failure::Misuse(crate::unexpected(other))),
        }
    }
    let target = match (stdout, destination) {
        (true, Some(_)) => {
            return Err(Failure::Misuse(
                "--stdout takes no <dir>: the transcripts go to stdout".to_owned(),
            ))
        }
        (true, None) if json => {
            return Err(Failure::Misuse(
                "--json can't be used with --stdout, because stdout is the stream".to_owned(),
            ))
        }
        (true, None) => Target::Stdout,
        (false, Some(destination)) => Target::Directory(destination),
        (false, None) => {
            return Err(Failure::Misuse(
                "export needs a destination directory: terminus export <dir>".to_owned(),
            ))
        }
    };
    Ok(Args { target, json })
}
