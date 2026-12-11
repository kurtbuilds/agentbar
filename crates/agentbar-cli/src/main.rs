//! `agentbar`: the AgentBar CLI (SPEC §8). It shares the app's database.

mod archive;
mod ingest;
mod sources;
mod style;
mod summary;

use agentbar_core::{DateRange, DayBoundary, Engine, Env, Filter, IngestError, SourceKind, Store};
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;
use style::Style;

#[derive(Debug, Parser)]
#[command(name = "agentbar", version, about = "AI coding-agent token usage")]
struct Cli {
    /// Database path [default: ~/Library/Application Support/AgentBar/agentbar.sqlite]
    #[arg(long, global = true, value_name = "PATH")]
    db: Option<PathBuf>,
    /// Report what is stored without scanning the logs first
    #[arg(long, global = true)]
    no_ingest: bool,
    /// IANA timezone for day boundaries [default: $TZ, else the system's]
    #[arg(long, global = true, value_name = "ZONE")]
    tz: Option<Tz>,
    /// Local hour (0-23) at which a new day starts
    #[arg(long, global = true, value_name = "HOUR", default_value_t = 4,
          value_parser = clap::value_parser!(u8).range(0..24))]
    rollover_hour: u8,
    /// Pretend the current time is this (RFC 3339 or unix ms); for tests
    #[arg(long, global = true, hide = true, value_parser = parse_timestamp)]
    now: Option<i64>,
    #[command(subcommand)]
    command: Option<Command>,
    /// `agentbar [--since --until --source]` = `agentbar summary ...`
    #[command(flatten)]
    summary: RangeArgs,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Tokens and cost per source and model (the default command)
    Summary(RangeArgs),
    /// Detected log roots, file counts and event ranges per source
    Sources(sources::SourcesArgs),
    /// Scan the logs now
    Ingest(ingest::IngestArgs),
    /// Durable history archive (iCloud Drive or a folder)
    Archive {
        #[command(subcommand)]
        action: archive::Action,
    },
}

/// Date range and source filter shared by the report commands.
#[derive(Debug, Clone, Default, PartialEq, Args)]
pub struct RangeArgs {
    /// First day to include (YYYY-MM-DD, logical days)
    #[arg(long, value_name = "DATE")]
    since: Option<NaiveDate>,
    /// Last day to include (YYYY-MM-DD, logical days)
    #[arg(long, value_name = "DATE")]
    until: Option<NaiveDate>,
    /// Only this source (claude, codex, antigravity)
    #[arg(long, value_name = "ID", value_parser = parse_source)]
    source: Option<SourceKind>,
}

impl RangeArgs {
    pub fn filter(&self) -> Filter {
        Filter {
            range: DateRange {
                since: self.since,
                until: self.until,
            },
            source: self.source,
        }
    }
}

pub fn parse_source(s: &str) -> Result<SourceKind, String> {
    SourceKind::from_id(s).ok_or_else(|| {
        let ids: Vec<_> = SourceKind::ALL.iter().map(|k| k.id()).collect();
        format!("unknown source `{s}` (expected one of: {})", ids.join(", "))
    })
}

/// RFC 3339 (`2026-12-11T09:30:00-08:00`) or unix milliseconds.
pub fn parse_timestamp(s: &str) -> Result<i64, String> {
    if let Ok(ms) = s.parse::<i64>() {
        return Ok(ms);
    }
    DateTime::parse_from_rfc3339(s)
        .map(|t| t.timestamp_millis())
        .map_err(|e| format!("expected RFC 3339 or unix ms: {e}"))
}

/// Write to stdout; a closed pipe (`agentbar daily | head`) ends the
/// process quietly instead of panicking like `print!`.
pub fn emit(s: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    if let Err(e) = out.write_all(s.as_bytes()).and_then(|()| out.flush()) {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        eprintln!("agentbar: {e}");
        std::process::exit(1);
    }
}

/// Everything a command needs.
pub struct Ctx {
    pub engine: Engine,
    pub boundary: DayBoundary,
    pub now_ms: i64,
    pub style: Style,
}

impl Ctx {
    /// Scan the logs (unless `--no-ingest`), warning instead of failing:
    /// a report on stored data is still useful.
    fn ingest_first(&self, no_ingest: bool) {
        if no_ingest {
            return;
        }
        match self.engine.try_ingest() {
            Ok(r) => {
                let n = r.errors().count();
                if n > 0 {
                    eprintln!(
                        "{}",
                        self.style.warn(&format!(
                            "agentbar: {n} log file(s) could not be read; \
                             run `agentbar ingest` for details"
                        ))
                    );
                }
            }
            Err(IngestError::Busy) => eprintln!(
                "{}",
                self.style
                    .warn("agentbar: another ingest is running; showing stored data")
            ),
            Err(e) => eprintln!(
                "{}",
                self.style.warn(&format!(
                    "agentbar: ingest failed ({e}); showing stored data"
                ))
            ),
        }
    }
}

fn default_db(env: &Env) -> PathBuf {
    env.home
        .join("Library/Application Support/AgentBar/agentbar.sqlite")
}

/// The writer engine on the CLI's database, with every built-in parser.
fn open_engine(db: Option<PathBuf>, env: &Env) -> Result<Engine, String> {
    let path = db.unwrap_or_else(|| default_db(env));
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let store = Store::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    Engine::with_builtin_parsers(store, env.clone()).map_err(|e| e.to_string())
}

/// `--tz`, else `$TZ`, else the system timezone, else UTC.
fn timezone(flag: Option<Tz>, env: &Env) -> Tz {
    flag.or_else(|| {
        env.var("TZ")
            .and_then(|s| s.trim_start_matches(':').parse().ok())
    })
    .or_else(|| {
        iana_time_zone::get_timezone()
            .ok()
            .and_then(|s| s.parse().ok())
    })
    .unwrap_or(Tz::UTC)
}

fn run(cli: Cli, env: Env) -> Result<(), String> {
    let command = match cli.command {
        None => Command::Summary(cli.summary),
        Some(_) if cli.summary != RangeArgs::default() => {
            return Err("--since/--until/--source go after the subcommand".into());
        }
        Some(c) => c,
    };
    let engine = open_engine(cli.db, &env)?;
    if let Command::Archive { action } = command {
        return archive::run(&engine, &env, action);
    }
    let ctx = Ctx {
        boundary: DayBoundary::new(timezone(cli.tz, &env), cli.rollover_hour),
        now_ms: cli.now.unwrap_or_else(|| Utc::now().timestamp_millis()),
        style: Style::detect(),
        engine,
    };
    match command {
        Command::Ingest(args) => ingest::run(&ctx, args),
        Command::Sources(args) => {
            sources::apply(&ctx, &args)?;
            ctx.ingest_first(cli.no_ingest);
            sources::run(&ctx)
        }
        Command::Summary(args) => {
            ctx.ingest_first(cli.no_ingest);
            summary::run(&ctx, &args)
        }
        Command::Archive { .. } => unreachable!("handled above"),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli, Env::from_process()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("agentbar: {e}");
            ExitCode::FAILURE
        }
    }
}
