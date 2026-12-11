//! Shared harness for CLI tests: runs `agentbar` against the synthetic logs
//! under `fixtures/` with a temp home and database, UTC, no color.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Run {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

pub struct Fixture {
    pub home: tempfile::TempDir,
    pub db: PathBuf,
}

pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .canonicalize()
        .unwrap()
}

impl Fixture {
    pub fn new() -> Fixture {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("agentbar.sqlite");
        Fixture { home, db }
    }

    /// `agentbar --db <temp> --tz UTC <args>` with only the fixtures as logs.
    pub fn run(&self, args: &[&str]) -> Run {
        let f = fixtures();
        let out = Command::new(env!("CARGO_BIN_EXE_agentbar"))
            .arg("--db")
            .arg(&self.db)
            .args(["--tz", "UTC"])
            .args(args)
            .env("HOME", self.home.path())
            .env("CLAUDE_CONFIG_DIR", f.join("claude"))
            .env("CODEX_HOME", f.join("codex"))
            .env("GEMINI_CLI_HOME", f.join("antigravity"))
            .env("NO_COLOR", "1")
            .env_remove("FORCE_COLOR")
            .env_remove("CLICOLOR_FORCE")
            .output()
            .unwrap();
        Run {
            ok: out.status.success(),
            stdout: String::from_utf8(out.stdout).unwrap(),
            stderr: String::from_utf8(out.stderr).unwrap(),
        }
    }

    /// Like [`Fixture::run`], asserting success.
    pub fn stdout(&self, args: &[&str]) -> String {
        let r = self.run(args);
        assert!(r.ok, "agentbar {args:?} failed: {}", r.stderr);
        r.stdout
    }
}

/// Compare `actual` with `tests/golden/<name>`; `UPDATE_GOLDEN=1` rewrites
/// the file instead.
pub fn assert_golden(name: &str, actual: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e} (run with UPDATE_GOLDEN=1)", path.display()));
    assert!(
        expected == actual,
        "{name} differs from {} (UPDATE_GOLDEN=1 to accept):\n--- expected\n{expected}\n--- actual\n{actual}",
        path.display()
    );
}
