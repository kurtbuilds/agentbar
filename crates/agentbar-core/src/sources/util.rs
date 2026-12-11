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

/// File birth (creation) time as unix ms, falling back to the mtime where
/// the platform or filesystem doesn't record it. Unlike the mtime, it does
/// not move when a file is rewritten in place. Only a last-resort timestamp.
pub(crate) fn birth_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.created())
        .ok()
        .map(|t| chrono::DateTime::<chrono::Utc>::from(t).timestamp_millis())
        .unwrap_or_else(|| mtime_ms(path))
}

/// Largest token count accepted for a single counter of a single record.
///
/// 10^12 tokens is far beyond any real call or session (the largest context
/// windows are ~10^6), yet small enough that sums over millions of events stay
/// far below both `u64::MAX` and SQLite's signed 64-bit INTEGER. A record with
/// any counter above it is corrupt (or a saturated float, or a `-1` varint)
/// and is counted in [`crate::ParseOutput::skipped`] instead of being emitted.
pub(crate) const MAX_TOKEN_COUNT: u64 = 1_000_000_000_000;

/// True if every count is at most [`MAX_TOKEN_COUNT`].
pub(crate) fn counts_plausible(counts: &[u64]) -> bool {
    counts.iter().all(|&c| c <= MAX_TOKEN_COUNT)
}

/// Byte-substring search, used as a cheap pre-filter before JSON decoding.
pub(crate) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// A JSON number as a non-negative count; strings, negatives and other types
/// count as absent. Floats are truncated, and huge ones saturate to
/// `u64::MAX`, so callers must check [`counts_plausible`].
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

/// A directory named by an environment variable, with a leading `~`
/// expanded against `home` (shells expand it, config files and launchd
/// plists don't).
pub(crate) fn env_dir(home: &Path, value: &str) -> PathBuf {
    match value.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(value),
    }
}

/// Canonical form of a root that may not exist yet: the longest existing
/// ancestor is resolved (symlinks, `.`, `..`), the rest is appended as is.
/// Redundant separators and trailing slashes disappear either way.
pub(crate) fn canonical_root(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            return rest.iter().rev().fold(c, |acc, name| acc.join(name));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent;
            }
            _ => return path.components().collect(),
        }
    }
}

/// [`canonical_root`] every root and drop duplicates, so that e.g.
/// `CLAUDE_CONFIG_DIR=~/.claude/` or a symlinked home doesn't make a parser
/// walk (and emit) the same files twice under two spellings.
pub(crate) fn canonical_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    dedup_paths(roots.iter().map(|r| canonical_root(r)).collect())
}

/// Remove duplicate paths while keeping the first occurrence's order.
pub(crate) fn dedup_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    paths
        .into_iter()
        .filter(|p| seen.insert(p.clone()))
        .collect()
}

/// Test-only reimplementation of the store's merge of duplicate rows
/// (`(source, dedup_key)` collisions across parses): per-field max, earliest
/// timestamp, and split-aware cache writes (`total = max(totals)`,
/// `1h = max(1h)`, `5m = total - 1h`). Kept independent of the parsers' own
/// merge code so tests can check that the two agree.
#[cfg(test)]
pub(crate) fn store_merge<'a>(
    events: impl IntoIterator<Item = &'a crate::UsageEvent>,
) -> std::collections::BTreeMap<String, crate::UsageEvent> {
    let mut rows = std::collections::BTreeMap::new();
    for e in events {
        rows.entry(e.dedup_key.clone())
            .and_modify(|row: &mut crate::UsageEvent| {
                let (a, b) = (row.tokens, e.tokens);
                let total_w =
                    (a.cache_write_5m + a.cache_write_1h).max(b.cache_write_5m + b.cache_write_1h);
                let w1h = a.cache_write_1h.max(b.cache_write_1h);
                row.tokens = crate::TokenBreakdown {
                    input: a.input.max(b.input),
                    output: a.output.max(b.output),
                    reasoning: a.reasoning.max(b.reasoning),
                    cache_read: a.cache_read.max(b.cache_read),
                    cache_write_5m: total_w - w1h,
                    cache_write_1h: w1h,
                };
                row.ts_ms = row.ts_ms.min(e.ts_ms);
            })
            .or_insert_with(|| e.clone());
    }
    rows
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
        assert_eq!(json_count(Some(&json!(1e300))), Some(u64::MAX));
    }

    #[test]
    fn plausibility_bound() {
        assert!(counts_plausible(&[]));
        assert!(counts_plausible(&[0, MAX_TOKEN_COUNT]));
        assert!(!counts_plausible(&[1, MAX_TOKEN_COUNT + 1]));
        assert!(!counts_plausible(&[u64::MAX]));
    }

    #[test]
    #[cfg(unix)]
    fn roots_are_canonicalized_and_deduped() {
        let tmp = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(tmp.path()).unwrap().join("real");
        std::fs::create_dir_all(real.join(".claude/projects")).unwrap();
        std::os::unix::fs::symlink(&real, tmp.path().join("link")).unwrap();
        let roots = canonical_roots(vec![
            tmp.path().join("link/.claude/projects"),
            PathBuf::from(format!("{}/.claude//projects/", real.display())),
            real.join(".claude/./projects"),
            // Missing leaf under a symlinked, existing parent.
            tmp.path().join("link/.config/claude/projects"),
            real.join(".config/claude/projects"),
        ]);
        assert_eq!(
            roots,
            [
                real.join(".claude/projects"),
                real.join(".config/claude/projects")
            ]
        );
        assert_eq!(
            canonical_root(Path::new("/nonexistent-root/a//b/")),
            PathBuf::from("/nonexistent-root/a/b")
        );
    }

    #[test]
    fn env_dirs_expand_the_home_tilde() {
        let home = Path::new("/h");
        assert_eq!(env_dir(home, "~"), PathBuf::from("/h"));
        assert_eq!(env_dir(home, "~/.claude/"), PathBuf::from("/h/.claude/"));
        assert_eq!(env_dir(home, "~other/x"), PathBuf::from("~other/x"));
        assert_eq!(env_dir(home, "/abs"), PathBuf::from("/abs"));
    }

    #[test]
    fn contains_finds_substrings() {
        assert!(contains(b"abc", b"bc"));
        assert!(!contains(b"abc", b"cd"));
        assert!(!contains(b"", b"a"));
    }
}
