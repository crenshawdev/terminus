//! Reading and writing a session's archived bytes.
//!
//! Every product read of the archive goes through here, so the readers never
//! name how a session is stored. A session is numbered rows in `blocks`, one
//! per block of its stream, cut at the block size `session_meta` records for
//! it. Ranges and offsets are in the uncompressed session stream, and nothing
//! here checks a hash: `verify` and append are the checkers.

use std::collections::BTreeMap;
use std::ops::Range;

use rusqlite::{Connection, OptionalExtension};

use crate::blob::{Block, BlockReader};
use crate::error::{Error, Result};

/// What came back for one session's ranges.
#[derive(Debug)]
pub struct Ranges {
    /// One entry per range asked for, in the same order. A range that would
    /// not read fails alone.
    pub bytes: Vec<Result<Vec<u8>>>,
    /// Block rows fetched from the database, each once however many ranges
    /// need it.
    pub rows_fetched: usize,
    /// Blocks decompressed to cut every range, each once however many ranges
    /// need it.
    pub blocks_decompressed: usize,
}

/// Read `(stream_offset, byte_len)` ranges out of one session, fetching and
/// decompressing only the block rows those ranges cover, each row once however
/// many ranges need it.
///
/// `None` when the session has no `sessions` row. A session whose layout will
/// not read fails every range rather than the call, and a missing row or a
/// block that will not decode fails only the ranges that need it.
pub fn ranges(
    conn: &Connection,
    session_key: &str,
    wanted: &[(u64, u64)],
) -> Result<Option<Ranges>> {
    let Some((session_no, layout)) = layout(conn, session_key)? else {
        return Ok(None);
    };
    let (block_size, reader) = match layout {
        Ok(reader) => reader,
        Err(e) => {
            let detail = e.to_string();
            let bytes = wanted
                .iter()
                .map(|_| {
                    Err(Error::BlobFormat {
                        detail: detail.clone(),
                    })
                })
                .collect();
            return Ok(Some(Ranges {
                bytes,
                rows_fetched: 0,
                blocks_decompressed: 0,
            }));
        }
    };

    // Merged before fetching, so a row two ranges share is fetched once, and
    // asked for by span rather than one number at a time: a corrupt
    // `uncompressed_len` can make a span enormous, and a span query returns
    // only the rows that exist.
    let mut spans: Vec<Range<u64>> = wanted
        .iter()
        .filter_map(|&(offset, len)| reader.blocks(offset, len).ok())
        .filter(|span| !span.is_empty())
        .collect();
    spans.sort_by_key(|span| span.start);
    let mut merged: Vec<Range<u64>> = Vec::with_capacity(spans.len());
    for span in spans {
        match merged.last_mut() {
            Some(last) if span.start <= last.end => last.end = last.end.max(span.end),
            _ => merged.push(span),
        }
    }

    let mut rows: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let mut statement = conn.prepare_cached(
        "SELECT block_no, bytes FROM blocks
          WHERE session_no = ?1 AND block_no >= ?2 AND block_no < ?3
          ORDER BY block_no",
    )?;
    for span in merged {
        block_reads::record(conn, session_no);
        let mut cursor = statement.query(rusqlite::params![
            session_no,
            span.start as i64,
            span.end as i64
        ])?;
        while let Some(row) = cursor.next()? {
            rows.insert(row.get::<_, i64>(0)? as u64, row.get(1)?);
        }
    }

    // Decompressed on first use and kept, so hits that share a block cost one
    // decompression. A failure is kept as its message and fails every range
    // that needs that block.
    let mut plain: BTreeMap<u64, std::result::Result<Vec<u8>, String>> = BTreeMap::new();
    let bytes = wanted
        .iter()
        .map(|&(offset, len)| {
            let end = offset + len;
            let mut out = Vec::new();
            for block_no in reader.blocks(offset, len)? {
                let block = plain.entry(block_no).or_insert_with(|| {
                    let compressed = rows
                        .get(&block_no)
                        .ok_or_else(|| format!("block {block_no} is missing"))?;
                    reader
                        .decompress(block_no, compressed)
                        .map_err(|e| match e {
                            Error::BlobFormat { detail } => detail,
                            other => other.to_string(),
                        })
                });
                let block = block.as_deref().map_err(|detail| Error::BlobFormat {
                    detail: detail.to_owned(),
                })?;
                let start = block_no * block_size;
                let from = offset.saturating_sub(start) as usize;
                let to = (end - start).min(block.len() as u64) as usize;
                out.extend_from_slice(&block[from..to]);
            }
            Ok(out)
        })
        .collect();
    #[cfg(feature = "testkit")]
    read_log::record(conn, rows.len(), reader.blocks_decompressed());
    Ok(Some(Ranges {
        bytes,
        rows_fetched: rows.len(),
        blocks_decompressed: reader.blocks_decompressed(),
    }))
}

/// One session's whole uncompressed stream, from every row in `block_no`
/// order.
///
/// The outer error is the database's, and a session with no `sessions` row is
/// one of them. The inner one is the stored bytes failing to read - a missing
/// row, a block that will not decode, no recorded layout - which callers report
/// against that session and keep going.
pub fn stream(conn: &Connection, session_key: &str) -> Result<Result<Vec<u8>>> {
    let (session_no, layout) =
        layout(conn, session_key)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    let reader = match layout {
        Ok((_, reader)) => reader,
        Err(e) => return Ok(Err(e)),
    };
    let rows = numbered_rows(conn, session_no)?;
    Ok(decode_rows(&reader, &rows))
}

/// Decode a whole stream from rows already fetched, in `block_no` order.
pub(crate) fn whole(
    block_size: Option<i64>,
    uncompressed_len: u64,
    rows: &[(i64, Vec<u8>)],
) -> Result<Vec<u8>> {
    let reader = BlockReader::new(self::block_size(block_size)?, uncompressed_len)?;
    decode_rows(&reader, rows)
}

/// A recorded `session_meta.block_size`, or why it will not serve.
pub(crate) fn block_size(stored: Option<i64>) -> Result<u32> {
    let Some(size) = stored else {
        return Err(Error::BlobFormat {
            detail: "no block size recorded".into(),
        });
    };
    let size = u32::try_from(size).map_err(|_| Error::BlobFormat {
        detail: format!("block size {size} is out of range"),
    })?;
    crate::blob::block::check_block_size(size)?;
    Ok(size)
}

fn decode_rows(reader: &BlockReader, rows: &[(i64, Vec<u8>)]) -> Result<Vec<u8>> {
    // Positional, and checked: a row out of place is a gap, never a stand-in.
    reader.read_range(0, reader.uncompressed_len(), |block_no| {
        rows.get(block_no as usize)
            .filter(|(no, _)| *no == block_no as i64)
            .map(|(_, bytes)| bytes.as_slice())
    })
}

/// One block row as stored, unchecked.
#[derive(Debug)]
pub struct Row {
    pub block_no: i64,
    pub bytes: Vec<u8>,
    pub hash: Vec<u8>,
}

/// Every block row of one session as stored, in `block_no` order, with nothing
/// checked. `verify` reads through this, because checking the rows is its job.
pub fn rows(conn: &Connection, session_key: &str) -> Result<Vec<Row>> {
    let mut statement = conn.prepare_cached(
        "SELECT b.block_no, b.bytes, b.hash
           FROM blocks b JOIN sessions s USING (session_no)
          WHERE s.session_key = ?1
          ORDER BY b.block_no",
    )?;
    let rows = statement.query_map([session_key], |r| {
        Ok(Row {
            block_no: r.get(0)?,
            bytes: r.get(1)?,
            hash: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Every session's stored archive bytes, by `session_key`: the sum of its
/// block rows' lengths.
pub fn stored_bytes(conn: &Connection) -> Result<BTreeMap<String, i64>> {
    let mut statement = conn.prepare(
        "SELECT s.session_key, coalesce(sum(length(b.bytes)), 0)
           FROM sessions s LEFT JOIN blocks b USING (session_no)
          GROUP BY s.session_key",
    )?;
    let rows = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// What an append needs from one session's rows.
pub(crate) struct AppendState {
    /// Every stored hash in `block_no` order, or why the list will not serve:
    /// a gap in the numbering or a hash that is not 32 bytes. Kept rather than
    /// raised, so a session with nothing new to append is not failed for it.
    pub hashes: std::result::Result<Vec<[u8; 32]>, String>,
    /// The last row's bytes, when the stream ends mid-block.
    pub tail: Option<Vec<u8>>,
    /// Every row's bytes in `block_no` order, only when asked for.
    pub every_row: Option<Vec<(i64, Vec<u8>)>>,
    /// Rows whose bytes were fetched.
    #[cfg(feature = "testkit")]
    pub rows_read: usize,
}

impl AppendState {
    /// Nothing read: what a session never archived gets, since it has no rows.
    pub(crate) fn empty() -> Self {
        AppendState {
            hashes: Ok(Vec::new()),
            tail: None,
            every_row: None,
            #[cfg(feature = "testkit")]
            rows_read: 0,
        }
    }
}

/// Read what an append to `session_no` needs: every hash, and the bytes of at
/// most the tail row. With `every_row` it fetches every row's bytes instead,
/// which only a session flagged diverged asks for.
pub(crate) fn append_state(
    conn: &Connection,
    session_no: i64,
    block_size: Option<i64>,
    uncompressed_len: u64,
    every_row: bool,
) -> Result<AppendState> {
    // The tail is the block a partial stream ends in. No usable block size
    // means no tail is fetched, and the append refuses the size itself.
    let tail_no = block_size
        .filter(|size| *size > 0)
        .map(|size| size as u64)
        .filter(|size| !uncompressed_len.is_multiple_of(*size))
        .map(|size| (uncompressed_len / size) as i64);

    block_reads::record(conn, session_no);
    if every_row {
        let mut statement = conn.prepare_cached(
            "SELECT block_no, bytes, hash FROM blocks WHERE session_no = ?1 ORDER BY block_no",
        )?;
        let rows: Vec<(i64, Vec<u8>, Vec<u8>)> = statement
            .query_map([session_no], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?;
        let hashes = hash_list(rows.iter().map(|(no, _, hash)| (*no, hash.as_slice())));
        let tail = tail_no.and_then(|n| {
            rows.iter()
                .find(|(no, _, _)| *no == n)
                .map(|(_, bytes, _)| bytes.clone())
        });
        #[cfg(feature = "testkit")]
        let rows_read = rows.len();
        return Ok(AppendState {
            hashes,
            tail,
            every_row: Some(rows.into_iter().map(|(no, bytes, _)| (no, bytes)).collect()),
            #[cfg(feature = "testkit")]
            rows_read,
        });
    }

    let mut statement = conn.prepare_cached(
        "SELECT block_no, hash FROM blocks WHERE session_no = ?1 ORDER BY block_no",
    )?;
    let rows: Vec<(i64, Vec<u8>)> = statement
        .query_map([session_no], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let hashes = hash_list(rows.iter().map(|(no, hash)| (*no, hash.as_slice())));
    let tail: Option<Vec<u8>> = match tail_no {
        Some(n) => {
            block_reads::record(conn, session_no);
            conn.prepare_cached("SELECT bytes FROM blocks WHERE session_no = ?1 AND block_no = ?2")?
                .query_row(rusqlite::params![session_no, n], |r| r.get(0))
                .optional()?
        }
        None => None,
    };
    Ok(AppendState {
        hashes,
        #[cfg(feature = "testkit")]
        rows_read: usize::from(tail.is_some()),
        tail,
        every_row: None,
    })
}

/// Write block rows for `session_no`. A row already at a number is replaced,
/// which an append does to the tail and to nothing else.
pub(crate) fn write(conn: &Connection, session_no: i64, blocks: &[Block]) -> Result<()> {
    let mut statement = conn.prepare_cached(
        "INSERT INTO blocks (session_no, block_no, bytes, hash) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(session_no, block_no) DO UPDATE SET
            bytes = excluded.bytes, hash = excluded.hash",
    )?;
    for block in blocks {
        statement.execute(rusqlite::params![
            session_no,
            block.block_no as i64,
            block.bytes,
            block.hash.as_slice()
        ])?;
    }
    Ok(())
}

/// Delete every block row of one session, answering how many went.
pub(crate) fn remove(conn: &Connection, session_key: &str) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM blocks
          WHERE session_no = (SELECT session_no FROM sessions WHERE session_key = ?1)",
        [session_key],
    )?)
}

/// A session's block size and a reader over its stream, or why its recorded
/// layout will not read.
type Layout = Result<(u64, BlockReader)>;

/// A session's number and its [`Layout`], or `None` when there is no
/// `sessions` row.
fn layout(conn: &Connection, session_key: &str) -> Result<Option<(i64, Layout)>> {
    let row: Option<(i64, Option<i64>, Option<i64>)> = conn
        .prepare_cached(
            "SELECT s.session_no, m.block_size, m.uncompressed_len
               FROM sessions s LEFT JOIN session_meta m USING (session_key)
              WHERE s.session_key = ?1",
        )?
        .query_row([session_key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    Ok(row.map(|(session_no, block_size, len)| (session_no, reader(block_size, len))))
}

fn reader(block_size: Option<i64>, uncompressed_len: Option<i64>) -> Layout {
    let Some(len) = uncompressed_len else {
        return Err(Error::BlobFormat {
            detail: "no session_meta row, so no stream length".into(),
        });
    };
    let block_size = self::block_size(block_size)?;
    let len = u64::try_from(len).map_err(|_| Error::BlobFormat {
        detail: format!("stream length {len} is negative"),
    })?;
    Ok((u64::from(block_size), BlockReader::new(block_size, len)?))
}

/// Every row's bytes for one session, in `block_no` order.
fn numbered_rows(conn: &Connection, session_no: i64) -> Result<Vec<(i64, Vec<u8>)>> {
    block_reads::record(conn, session_no);
    let mut statement = conn.prepare_cached(
        "SELECT block_no, bytes FROM blocks WHERE session_no = ?1 ORDER BY block_no",
    )?;
    let rows = statement.query_map([session_no], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// The block-read log: one entry per query that reads one session's `blocks`
/// rows, the hash list included.
///
/// Each entry names the database file the reading connection is on as well as
/// the `session_no`, because every temp store numbers its sessions from 0 and
/// the tests in one binary run in parallel. Tests count one session's entries
/// before and after a pass, and the log is never cleared.
/// Without the `testkit` feature [`block_reads::record`] compiles to nothing.
#[cfg(feature = "testkit")]
pub mod block_reads {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use rusqlite::Connection;

    static LOG: Mutex<Vec<(PathBuf, i64)>> = Mutex::new(Vec::new());

    fn log() -> std::sync::MutexGuard<'static, Vec<(PathBuf, i64)>> {
        // A test that panicked while holding the lock must not fail every
        // test after it.
        LOG.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn record(conn: &Connection, session_no: i64) {
        let db = conn.path().map(PathBuf::from).unwrap_or_default();
        log().push((db, session_no));
    }

    /// Every entry the binary has logged, `(database file, session_no)`, in
    /// order. The log is never cleared.
    pub fn entries() -> Vec<(PathBuf, i64)> {
        log().clone()
    }
}

#[cfg(not(feature = "testkit"))]
pub mod block_reads {
    use rusqlite::Connection;

    #[inline(always)]
    pub(super) fn record(_conn: &Connection, _session_no: i64) {}
}

/// What [`ranges`] read, per database file: one entry per call that reads.
///
/// Keyed by database file like [`block_reads`], because the tests in one binary
/// run in parallel against stores that all number their sessions from 0. The
/// log is never cleared: a test takes its own database's totals before and
/// after the call it measures.
#[cfg(feature = "testkit")]
pub mod read_log {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use rusqlite::Connection;

    static LOG: Mutex<Vec<(PathBuf, Totals)>> = Mutex::new(Vec::new());

    /// Block rows fetched and blocks decompressed.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Totals {
        pub block_rows: usize,
        pub blocks_decompressed: usize,
    }

    impl Totals {
        /// What was read after `earlier` was taken.
        pub fn since(self, earlier: Totals) -> Totals {
            Totals {
                block_rows: self.block_rows - earlier.block_rows,
                blocks_decompressed: self.blocks_decompressed - earlier.blocks_decompressed,
            }
        }
    }

    fn log() -> std::sync::MutexGuard<'static, Vec<(PathBuf, Totals)>> {
        // A test that panicked while holding the lock must not fail every
        // test after it.
        LOG.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn db_of(conn: &Connection) -> PathBuf {
        let path = conn.path().map(PathBuf::from).unwrap_or_default();
        path.canonicalize().unwrap_or(path)
    }

    pub(super) fn record(conn: &Connection, block_rows: usize, blocks_decompressed: usize) {
        let totals = Totals {
            block_rows,
            blocks_decompressed,
        };
        log().push((db_of(conn), totals));
    }

    /// Everything read so far through connections on `conn`'s database file.
    pub fn totals(conn: &Connection) -> Totals {
        let db = db_of(conn);
        log()
            .iter()
            .filter(|(path, _)| *path == db)
            .fold(Totals::default(), |sum, (_, t)| Totals {
                block_rows: sum.block_rows + t.block_rows,
                blocks_decompressed: sum.blocks_decompressed + t.blocks_decompressed,
            })
    }
}

/// Hashes numbered `0..n` with no gap, each 32 bytes.
fn hash_list<'a>(
    rows: impl Iterator<Item = (i64, &'a [u8])>,
) -> std::result::Result<Vec<[u8; 32]>, String> {
    let mut hashes = Vec::new();
    for (i, (block_no, hash)) in rows.enumerate() {
        if block_no != i as i64 {
            return Err(format!("block {i} is missing"));
        }
        hashes.push(
            hash.try_into()
                .map_err(|_| format!("block {i} has a {}-byte hash", hash.len()))?,
        );
    }
    Ok(hashes)
}
