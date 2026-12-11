//! Archive destinations: the [`ArchiveSink`] blob interface and the
//! [`FolderSink`] used for iCloud Drive and any other folder.

use super::{ArchiveError, Result};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

/// One stored object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMeta {
    /// `/`-separated key relative to the archive root, e.g.
    /// `machines/<id>/events-2026-11.sqlite`.
    pub key: String,
    pub size: u64,
    /// Last modification, unix ms.
    pub modified_ms: i64,
    /// Opaque version tag, if the destination has one (a web service would).
    pub etag: Option<String>,
    /// `false` if the content is not on this Mac (an iCloud placeholder);
    /// `size` and `modified_ms` then describe the placeholder.
    pub local: bool,
}

/// Result of [`ArchiveSink::get`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GetOutcome {
    /// `dest` now holds a complete copy of the object.
    Downloaded,
    /// The object exists but its content is not on this Mac (iCloud evicted
    /// it to a `.icloud` placeholder). Nothing was written; retry later.
    NotLocal,
}

/// A destination for archive files (SPEC §4.1). Keys are `/`-separated paths
/// relative to the archive root. Every implementation must guarantee that a
/// reader never observes a partially written object.
pub trait ArchiveSink: Send + Sync {
    /// Human-readable location (a path or URL), for status output.
    fn describe(&self) -> String;

    /// Whether the destination can be used right now (e.g. iCloud Drive is
    /// on, the folder's volume is mounted).
    fn available(&self) -> bool;

    /// Every object whose key starts with `prefix`, sorted by key.
    fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>>;

    /// Copy object `key` to the local file `dest` (overwritten). A missing key
    /// is [`ArchiveError::NotFound`].
    fn get(&self, key: &str, dest: &Path) -> Result<GetOutcome>;

    /// Store the content of the local file `src` as `key`, replacing any
    /// previous object atomically.
    fn put_atomic(&self, key: &str, src: &Path) -> Result<()>;

    /// Remove object `key` (whether its content is local or not). A missing
    /// key is not an error. A machine only ever deletes keys in its own
    /// folder.
    fn delete(&self, key: &str) -> Result<()>;
}

/// The iCloud placeholder name of `name`: `.<name>.icloud`.
fn placeholder_name(name: &str) -> String {
    format!(".{name}.icloud")
}

/// The real name behind an iCloud placeholder name.
fn from_placeholder(name: &str) -> Option<&str> {
    name.strip_prefix('.')?
        .strip_suffix(".icloud")
        .filter(|n| !n.is_empty())
}

/// Prefix of in-flight temp files; never listed.
const TMP_PREFIX: &str = ".tmp-";

/// An archive in a local folder (`…/AgentBar`). Used for iCloud Drive (a
/// plain folder in `~/Library/Mobile Documents/com~apple~CloudDocs`) and for
/// any folder the user picks (external disk, NAS, Dropbox, Syncthing).
///
/// The folder itself is created on the first write, but its **parent** must
/// exist: a missing parent means the destination is unavailable (iCloud
/// Drive off, disk not mounted).
#[derive(Debug, Clone)]
pub struct FolderSink {
    root: PathBuf,
}

impl FolderSink {
    pub fn new(root: impl Into<PathBuf>) -> FolderSink {
        FolderSink { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The local path of `key`, rejecting keys that would escape the root.
    fn path(&self, key: &str) -> Result<PathBuf> {
        let rel = Path::new(key);
        let ok = !key.is_empty() && rel.components().all(|c| matches!(c, Component::Normal(_)));
        if !ok {
            return Err(ArchiveError::Format(format!("invalid archive key {key:?}")));
        }
        Ok(self.root.join(rel))
    }

    fn ensure_available(&self) -> Result<()> {
        if self.available() {
            Ok(())
        } else {
            Err(ArchiveError::Unavailable(self.root.clone()))
        }
    }

    fn walk(&self, dir: &Path, key_prefix: &str, out: &mut Vec<ObjectMeta>) -> Result<()> {
        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io_err(dir, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| io_err(dir, e))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if name.starts_with(TMP_PREFIX) {
                continue;
            }
            let meta = match entry.metadata() {
                Ok(m) => m,
                // Renamed or removed by a concurrent push since read_dir.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_err(&path, e)),
            };
            if meta.is_dir() {
                self.walk(&path, &format!("{key_prefix}{name}/"), out)?;
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as i64);
            let (name, local) = match from_placeholder(&name) {
                Some(real) => (real.to_string(), false),
                None => (name, true),
            };
            out.push(ObjectMeta {
                key: format!("{key_prefix}{name}"),
                size: meta.len(),
                modified_ms,
                etag: None,
                local,
            });
        }
        Ok(())
    }
}

fn io_err(path: &Path, source: std::io::Error) -> ArchiveError {
    ArchiveError::Io {
        path: path.to_path_buf(),
        source,
    }
}

impl ArchiveSink for FolderSink {
    fn describe(&self) -> String {
        self.root.display().to_string()
    }

    fn available(&self) -> bool {
        self.root.parent().is_some_and(Path::is_dir) && !self.root.is_file()
    }

    fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.ensure_available()?;
        let mut all = Vec::new();
        self.walk(&self.root, "", &mut all)?;
        all.retain(|o| o.key.starts_with(prefix));
        // A local copy wins over a leftover placeholder of the same key.
        all.sort_by(|a, b| a.key.cmp(&b.key).then(b.local.cmp(&a.local)));
        all.dedup_by(|later, first| later.key == first.key);
        Ok(all)
    }

    fn get(&self, key: &str, dest: &Path) -> Result<GetOutcome> {
        self.ensure_available()?;
        let path = self.path(key)?;
        // Copying reads one inode from start to end; an atomic rename that
        // replaces `path` meanwhile does not affect the open file.
        match fs::copy(&path, dest) {
            Ok(_) => Ok(GetOutcome::Downloaded),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if path.with_file_name(placeholder_name(&name)).is_file() {
                    Ok(GetOutcome::NotLocal)
                } else {
                    Err(ArchiveError::NotFound(key.to_string()))
                }
            }
            Err(e) => Err(io_err(&path, e)),
        }
    }

    fn put_atomic(&self, key: &str, src: &Path) -> Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        self.ensure_available()?;
        let path = self.path(key)?;
        let dir = path.parent().unwrap_or(&self.root);
        fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let tmp = dir.join(format!(
            "{TMP_PREFIX}{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let write = || -> std::io::Result<()> {
            fs::copy(src, &tmp)?;
            fs::File::open(&tmp)?.sync_all()?;
            fs::rename(&tmp, &path)
        };
        write().map_err(|e| {
            let _ = fs::remove_file(&tmp);
            io_err(&path, e)
        })
    }

    fn delete(&self, key: &str) -> Result<()> {
        self.ensure_available()?;
        let path = self.path(key)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let placeholder = path.with_file_name(placeholder_name(&name));
        for p in [&path, &placeholder] {
            match fs::remove_file(p) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err(p, e)),
            }
        }
        // Drop the folder once it is empty (best effort: never the root).
        if let Some(dir) = path.parent().filter(|d| *d != self.root) {
            let _ = fs::remove_dir(dir);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink() -> (tempfile::TempDir, FolderSink) {
        let dir = tempfile::tempdir().unwrap();
        let sink = FolderSink::new(dir.path().join("AgentBar"));
        (dir, sink)
    }

    fn src(dir: &tempfile::TempDir, content: &str) -> PathBuf {
        let p = dir.path().join(format!("src-{content}"));
        fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn put_list_get_roundtrip() {
        let (dir, sink) = sink();
        assert!(sink.available());
        assert_eq!(sink.list("").unwrap(), vec![]);
        sink.put_atomic("machines/m1/a.sqlite", &src(&dir, "one"))
            .unwrap();
        sink.put_atomic("archive.json", &src(&dir, "{}")).unwrap();
        sink.put_atomic("machines/m1/a.sqlite", &src(&dir, "two!"))
            .unwrap();
        let all = sink.list("").unwrap();
        let keys: Vec<&str> = all.iter().map(|o| o.key.as_str()).collect();
        assert_eq!(keys, ["archive.json", "machines/m1/a.sqlite"]);
        assert_eq!(all[1].size, 4);
        assert!(all[1].local && all[1].modified_ms > 0);
        assert_eq!(sink.list("machines/").unwrap().len(), 1);
        let out = dir.path().join("out");
        let got = sink.get("machines/m1/a.sqlite", &out).unwrap();
        assert_eq!(got, GetOutcome::Downloaded);
        assert_eq!(fs::read_to_string(&out).unwrap(), "two!");
        // No temp files are left behind.
        let names: Vec<_> = fs::read_dir(sink.root().join("machines/m1"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["a.sqlite"]);
    }

    #[test]
    fn icloud_placeholders_are_listed_but_not_local() {
        let (dir, sink) = sink();
        let m = sink.root().join("machines/m1");
        fs::create_dir_all(&m).unwrap();
        fs::write(m.join(".events-2026-01.sqlite.icloud"), "plist").unwrap();
        fs::write(m.join(".tmp-events-2026-02.sqlite-1-1"), "partial").unwrap();
        let all = sink.list("machines/").unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].key, "machines/m1/events-2026-01.sqlite");
        assert!(!all[0].local);
        let out = dir.path().join("out");
        let got = sink.get("machines/m1/events-2026-01.sqlite", &out).unwrap();
        assert_eq!(got, GetOutcome::NotLocal);
        assert!(!out.exists());
        // Once downloaded, the real file wins over a stale placeholder.
        fs::write(m.join("events-2026-01.sqlite"), "data").unwrap();
        let all = sink.list("machines/").unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].local);
        assert!(matches!(
            sink.get("machines/m1/missing.sqlite", &out),
            Err(ArchiveError::NotFound(_))
        ));
    }

    #[test]
    fn delete_removes_files_placeholders_and_the_empty_folder() {
        let (dir, sink) = sink();
        sink.put_atomic("machines/m1/a.sqlite", &src(&dir, "a"))
            .unwrap();
        sink.put_atomic("machines/m1/machine.json", &src(&dir, "{}"))
            .unwrap();
        let m = sink.root().join("machines/m1");
        fs::write(m.join(".b.sqlite.icloud"), "plist").unwrap();
        sink.delete("machines/m1/a.sqlite").unwrap();
        sink.delete("machines/m1/b.sqlite").unwrap();
        sink.delete("machines/m1/missing.sqlite").unwrap();
        let keys: Vec<_> = sink.list("").unwrap().into_iter().map(|o| o.key).collect();
        assert_eq!(keys, ["machines/m1/machine.json"]);
        sink.delete("machines/m1/machine.json").unwrap();
        assert!(!m.exists());
        assert!(sink.root().join("machines").is_dir());
        assert!(matches!(
            sink.delete("../escape"),
            Err(ArchiveError::Format(_))
        ));
    }

    #[test]
    fn missing_parent_is_unavailable_and_bad_keys_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let off = FolderSink::new(dir.path().join("no-icloud/AgentBar"));
        assert!(!off.available());
        assert!(matches!(off.list(""), Err(ArchiveError::Unavailable(_))));
        let (dir, sink) = sink();
        let s = src(&dir, "x");
        for key in ["", "../escape", "/abs", "a/../../b"] {
            assert!(
                matches!(sink.put_atomic(key, &s), Err(ArchiveError::Format(_))),
                "{key}"
            );
        }
    }
}
