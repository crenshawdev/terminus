//! The text a turn contributes to `turns_fts.body`.
//!
//! A per-record-type projection of what the turn actually *said*, never the raw
//! transcript line. Indexing the whole line, `String::from_utf8_lossy(record)`,
//! would put every JSON key and every record-type literal in the index, so
//! `MATCH 'assistant'` would return every assistant record on the strength of
//! `"type":"assistant"`, and BM25 would rank turns by how much scaffolding they
//! carry. The injection's structural rank-1..3 threshold reads those ranks, so
//! the noise would not stay in search.
//!
//! Four subtrees are read and nothing else:
//!
//! - `message.content` - a plain string, or an array whose `text` blocks give
//!   their text, whose `tool_use` blocks give the tool name and the string
//!   leaves of `input`, and whose `tool_result` blocks give their content.
//! - the top-level `content`, when it is a string: the `system` record type
//!   carries its text there rather than under `message`.
//! - the top-level `toolUseResult` - `stdout`, `stderr` and whatever else the
//!   tool put in it - which is 41% of the corpus by bytes and the half of a
//!   tool call that says what happened.
//! - the top-level `attachment` object's string leaves.
//!
//! Keys are never emitted, which is the whole of "a search for `toolUseResult`
//! returns nothing". Neither are numbers or booleans: an attachment's byte count
//! is not a word anybody searches for, and every digit run in the index costs
//! FTS bytes.
//!
//! The projection takes a [`KeyPolicy`]. [`project`] is the no-policy case and
//! the one the index is built from. Under a policy, a string held directly
//! under a key the policy takes, inside the three subtrees `leaves` walks (a
//! `tool_use` input, `toolUseResult` and `attachment`), comes out as the
//! policy's text. Keys are still never emitted, and the policy is the caller's:
//! this module knows no more of what it stands for than a test and a string.

use serde_json::Value;

/// How deep the projection follows a nested value before it stops.
///
/// A bound rather than a measurement: `input` and `toolUseResult` are
/// tool-authored JSON of no fixed shape, so the depth is upstream's to choose
/// and a recursive walk with no floor is a stack overflow one malformed tool
/// away. Eight clears every shape measured (`toolUseResult.structuredPatch` is
/// the deepest at three).
pub const MAX_DEPTH: usize = 8;

/// How many bytes of projected text one turn may contribute.
///
/// One FTS row per turn is the schema, so an unbounded projection makes one row
/// as large as its record - and records measure up to 205 KB, with a whole
/// session reaching 10.1 MB. The blob still holds every byte; this bounds only
/// what is *searchable*, and a turn that needs 256 KB of matching text to be
/// found is not a turn recall was going to find.
pub const MAX_BODY_BYTES: usize = 256 * 1024;

/// What a caller does about the key a string is held under.
///
/// A key's name is put to `is_key`, and a string held directly under a key that
/// passes comes out as `replacement` in place of its own text. The projection
/// drops every key, so this is the one place a caller can act on a name (#62).
#[derive(Clone, Copy)]
pub struct KeyPolicy {
    is_key: fn(&str) -> bool,
    replacement: &'static str,
}

impl KeyPolicy {
    /// Replace a string held under any key `is_key` accepts with `replacement`.
    pub const fn new(is_key: fn(&str) -> bool, replacement: &'static str) -> KeyPolicy {
        KeyPolicy {
            is_key,
            replacement,
        }
    }

    /// Replace nothing: every string comes out as it is.
    pub const fn none() -> KeyPolicy {
        KeyPolicy::new(|_| false, "")
    }

    fn replacement(&self, key: &str) -> Option<&'static str> {
        (self.is_key)(key).then_some(self.replacement)
    }
}

/// The searchable text of one turn record, with no key policy.
///
/// The input is the record's parsed JSON. A caller with only bytes parses once
/// and passes the value in: `derive_turn` needs the same value for entity
/// extraction, and `parse::Record` deliberately keeps no parsed value, because a
/// `Scan` holds every record of a session and one `Value` each would hold the
/// session's whole JSON tree in memory.
pub fn project(record: &Value) -> String {
    project_with(record, KeyPolicy::none())
}

/// [`project`], with `policy` applied to the strings held under keys.
pub fn project_with(record: &Value, policy: KeyPolicy) -> String {
    let mut out = Projector {
        policy,
        ..Projector::default()
    };
    if let Some(message) = record.get("message") {
        out.message(message);
    }
    if let Some(content) = record.get("content").and_then(Value::as_str) {
        out.push(content);
    }
    if let Some(result) = record.get("toolUseResult") {
        out.leaves(result, 0);
    }
    if let Some(attachment) = record.get("attachment") {
        out.leaves(attachment, 0);
    }
    out.text
}

/// Accumulates projected text under [`MAX_BODY_BYTES`].
struct Projector {
    text: String,
    remaining: usize,
    policy: KeyPolicy,
    /// Set once a piece is cut short or nothing more can fit. Later pieces add
    /// nothing, so the body ends on the cut and never on a gap.
    full: bool,
}

impl Default for Projector {
    fn default() -> Projector {
        Projector {
            text: String::new(),
            remaining: MAX_BODY_BYTES,
            policy: KeyPolicy::none(),
            full: false,
        }
    }
}

impl Projector {
    /// One string leaf, newline-separated from what came before.
    ///
    /// The separator matters: `unicode61` splits on it, so two leaves that
    /// happened to be `"cargo"` and `"build"` cannot run together into a token
    /// neither one is.
    ///
    /// The separator is charged to the budget, and written only when at least
    /// one character of the piece fits after it. Left uncharged, a full body
    /// ran past the cap by a byte per piece, and once `remaining` fell below
    /// the next piece's first character every later piece still added a bare
    /// newline. After the first cut nothing more is appended.
    fn push(&mut self, value: &str) {
        if value.is_empty() || self.full {
            return;
        }
        let separator = usize::from(!self.text.is_empty());
        let take = floor_char_boundary(value, self.remaining.saturating_sub(separator));
        if take == 0 {
            self.full = true;
            return;
        }
        if separator == 1 {
            self.text.push('\n');
        }
        self.text.push_str(&value[..take]);
        self.remaining -= separator + take;
        self.full = take < value.len() || self.remaining == 0;
    }

    /// `message.content`, per the block rules in the module doc.
    fn message(&mut self, message: &Value) {
        match message.get("content") {
            Some(Value::String(text)) => self.push(text),
            Some(Value::Array(blocks)) => {
                for block in blocks {
                    self.block(block);
                }
            }
            _ => {}
        }
    }

    /// One `message.content` block.
    ///
    /// A block whose `type` is none of the three contributes nothing. That is a
    /// deliberate allowlist and not an oversight: the block vocabulary is
    /// upstream's and grows, and a fallback that projected any unknown block's
    /// string leaves would be exactly the "index whatever is there" rule this
    /// module exists to replace.
    fn block(&mut self, block: &Value) {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    self.push(text);
                }
            }
            Some("tool_use") => {
                // The name is a word a user searches with ("what did Grep
                // find"), and `turns.tool_name` holds it too - one for the
                // filter, one for the free-text query.
                if let Some(name) = block.get("name").and_then(Value::as_str) {
                    self.push(name);
                }
                if let Some(input) = block.get("input") {
                    self.leaves(input, 0);
                }
            }
            Some("tool_result") => match block.get("content") {
                Some(Value::String(text)) => self.push(text),
                Some(Value::Array(parts)) => {
                    for part in parts {
                        if part.get("type").and_then(Value::as_str) == Some("text") {
                            if let Some(text) = part.get("text").and_then(Value::as_str) {
                                self.push(text);
                            }
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// Every string leaf of an arbitrary value, keys excluded.
    fn leaves(&mut self, value: &Value, depth: usize) {
        if depth >= MAX_DEPTH || self.full {
            return;
        }
        match value {
            Value::String(text) => self.push(text),
            Value::Array(items) => {
                for item in items {
                    self.leaves(item, depth + 1);
                }
            }
            Value::Object(map) => {
                for (key, item) in map {
                    match (item, self.policy.replacement(key)) {
                        // Only where `leaves` would have emitted the string
                        // itself: at the depth limit it emits nothing.
                        (Value::String(_), Some(text)) => {
                            if depth + 1 < MAX_DEPTH {
                                self.push(text);
                            }
                        }
                        _ => self.leaves(item, depth + 1),
                    }
                }
            }
            _ => {}
        }
    }
}

/// The largest index at or below `at` that is a UTF-8 character boundary.
///
/// `str::floor_char_boundary` is unstable, and slicing a multi-byte character
/// in half panics - so a turn whose text runs past the budget mid-emoji would
/// take the ingest of the whole session with it.
pub(super) fn floor_char_boundary(text: &str, at: usize) -> usize {
    if at >= text.len() {
        return text.len();
    }
    let mut at = at;
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn budget(remaining: usize) -> Projector {
        Projector {
            remaining,
            ..Projector::default()
        }
    }

    #[test]
    fn the_separator_is_charged_to_the_budget() {
        let mut out = budget(10);
        for piece in ["aaaa", "bbbb", "cccc"] {
            out.push(piece);
        }
        assert!(out.text.len() <= 10, "{:?}", out.text);
        assert!(!out.text.ends_with('\n'), "{:?}", out.text);
    }

    #[test]
    fn a_piece_that_cannot_fit_stops_every_later_piece() {
        let mut out = budget(6);
        out.push("aaaa");
        out.push("\u{1F600}");
        out.push("x");
        assert_eq!(out.text, "aaaa");
    }

    #[test]
    fn a_record_that_fills_the_cap_only_with_separators_stays_under_it() {
        let half = "a".repeat(MAX_BODY_BYTES / 2);
        let record = json!({"type": "attachment", "attachment": {"items": [half, half]}});
        let body = project(&record);
        assert!(body.len() <= MAX_BODY_BYTES, "{}", body.len());
        assert!(!body.ends_with('\n'));
    }

    #[test]
    fn a_piece_cut_partway_through_ends_the_record() {
        let mut out = budget(7);
        out.push("a\u{1F600}\u{1F600}");
        out.push("x");
        assert_eq!(out.text, "a\u{1F600}");
    }
}
