//! Helpers shared by the parsers: line reading, file walking, timestamps.

use crate::parser::ParseError;
use serde_json::Value;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub(crate) fn io_err(path: &Path, source: std::io::Error) -> ParseError {
    ParseError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Open `path` read-only, positioned at `offset`.
pub(crate) fn open_at(path: &Path, offset: u64) -> Result<BufReader<File>, ParseError> {
    let mut file = File::open(path).map_err(|e| io_err(path, e))?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| io_err(path, e))?;
    }
    Ok(BufReader::with_capacity(64 * 1024, file))
}

/// Call `f` with every line of `reader` (without its `\n`), and return the
/// offset just past the last line consumed, starting from `start`.
///
/// When `consume_partial` is false, a trailing line without a newline is
/// neither passed to `f` nor counted: an append-only file may still be in the
/// middle of writing it. Immutable inputs pass `true`.
pub(crate) fn for_each_line<R: BufRead>(
    mut reader: R,
    start: u64,
    consume_partial: bool,
    mut f: impl FnMut(&[u8]),
) -> std::io::Result<u64> {
    let mut offset = start;
    let mut buf = Vec::with_capacity(8 * 1024);
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let line = match buf.strip_suffix(b"\n") {
            Some(line) => line,
            None if consume_partial => &buf[..],
            None => break,
        };
        offset += n as u64;
        f(line);
    }
    Ok(offset)
}

/// All regular files under `root` accepted by `keep`, without following
/// symlinks. A missing root yields nothing.
pub(crate) fn walk_files(root: &Path, keep: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file() && keep(e.path()))
        .map(walkdir::DirEntry::into_path)
        .collect()
}

pub(crate) fn file_name_ends_with(path: &Path, suffix: &str) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(suffix))
}

/// RFC 3339 timestamp → unix ms.
pub(crate) fn parse_rfc3339_ms(ts: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// File mtime as unix ms (0 if unavailable). Only a last-resort timestamp.
pub(crate) fn mtime_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .map(|t| chrono::DateTime::<chrono::Utc>::from(t).timestamp_millis())
        .unwrap_or(0)
}

/// A JSON number as a non-negative count; strings, negatives and other types
/// count as absent. Floats are truncated.
pub(crate) fn json_count(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    v.as_u64()
        .or_else(|| v.as_i64().map(|i| i.max(0) as u64))
        .or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.max(0.0) as u64)
        })
}

/// Remove duplicate paths while keeping the first occurrence's order.
pub(crate) fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

/// Test helper for the `#[ignore]`d real-data checks: per-month event counts
/// and token sums (no content, paths or ids).
#[cfg(test)]
pub(crate) fn print_monthly<'a>(events: impl IntoIterator<Item = &'a crate::UsageEvent>) {
    use std::collections::BTreeMap;
    let mut months: BTreeMap<String, (u64, crate::TokenBreakdown)> = BTreeMap::new();
    for e in events {
        let month = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(e.ts_ms)
            .map(|d| d.format("%Y-%m").to_string())
            .unwrap_or_default();
        let m = months.entry(month).or_default();
        m.0 += 1;
        m.1 += e.tokens;
    }
    println!(
        "month    events        input       output    reasoning     cache_rd      cw_5m      cw_1h        total"
    );
    for (month, (n, t)) in months {
        println!(
            "{month} {n:>7} {:>12} {:>12} {:>12} {:>12} {:>10} {:>10} {:>12}",
            t.input,
            t.output,
            t.reasoning,
            t.cache_read,
            t.cache_write_5m,
            t.cache_write_1h,
            t.total()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(input: &[u8], start: u64, partial: bool) -> (Vec<String>, u64) {
        let mut out = Vec::new();
        let end = for_each_line(input, start, partial, |l| {
            out.push(String::from_utf8_lossy(l).into_owned())
        })
        .unwrap();
        (out, end)
    }

    #[test]
    fn trailing_partial_line_is_not_consumed() {
        let (got, end) = lines(b"a\nbb\nccc", 0, false);
        assert_eq!(got, ["a", "bb"]);
        assert_eq!(end, 5);
    }

    #[test]
    fn trailing_partial_line_is_consumed_when_allowed() {
        let (got, end) = lines(b"a\nbb\nccc", 0, true);
        assert_eq!(got, ["a", "bb", "ccc"]);
        assert_eq!(end, 8);
    }

    #[test]
    fn offsets_are_relative_to_start() {
        let (got, end) = lines(b"x\n", 10, false);
        assert_eq!(got, ["x"]);
        assert_eq!(end, 12);
    }

    #[test]
    fn json_count_is_lenient() {
        use serde_json::json;
        assert_eq!(json_count(Some(&json!(5))), Some(5));
        assert_eq!(json_count(Some(&json!(-5))), Some(0));
        assert_eq!(json_count(Some(&json!(2.9))), Some(2));
        assert_eq!(json_count(Some(&json!("5"))), None);
        assert_eq!(json_count(None), None);
    }
}
