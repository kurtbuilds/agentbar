//! `agentbar`: the AgentBar CLI (SPEC §8). It shares the app's database.

mod archive;

use agentbar_core::{Engine, Env, Store};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(name = "agentbar", version, about = "AI coding-agent token usage")]
struct Cli {
    /// Database path [default: ~/Library/Application Support/AgentBar/agentbar.sqlite]
    #[arg(long, global = true, value_name = "PATH")]
    db: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Durable history archive (iCloud Drive or a folder)
    Archive {
        #[command(subcommand)]
        action: archive::Action,
    },
}

fn default_db(env: &Env) -> PathBuf {
    env.home
        .join("Library/Application Support/AgentBar/agentbar.sqlite")
}

/// The writer engine on the CLI's database. Source parsers are registered
/// by the integration step (I1); archive commands do not need them.
fn open_engine(db: Option<PathBuf>, env: &Env) -> Result<Engine, String> {
    let path = db.unwrap_or_else(|| default_db(env));
    let store = Store::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    Engine::new(store, Vec::new(), env.clone()).map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let env = Env::from_process();
    let result = match cli.command {
        None => {
            println!("agentbar {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(Command::Archive { action }) => {
            open_engine(cli.db, &env).and_then(|engine| archive::run(&engine, &env, action))
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("agentbar: {e}");
            ExitCode::FAILURE
        }
    }
}
