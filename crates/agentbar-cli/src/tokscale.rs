//! `agentbar tokscale`: write the JSON body tokscale's `POST /api/submit`
//! expects, built from this Mac's usage. Nothing is sent; this is a dry run
//! to inspect or compare with `tokscale submit`'s numbers.

use crate::Ctx;
use agentbar_core::Queries;
use agentbar_core::tokscale::{self, Device};
use clap::Args;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Args)]
pub struct TokscaleArgs {
    /// Write the JSON here instead of stdout
    #[arg(long, short, value_name = "PATH")]
    out: Option<PathBuf>,
    /// Device id to submit as [default: the id in tokscale's
    /// ~/.config/tokscale/device.json, else this Mac's AgentBar id]
    #[arg(long, value_name = "ID")]
    device_id: Option<String>,
}

/// Where the device id comes from, for the note on stderr.
#[derive(Debug, PartialEq)]
enum DeviceSource {
    Flag,
    Tokscale,
    AgentBar,
}

fn device_id(
    flag: Option<String>,
    home: &Path,
    machine_id: &str,
) -> Result<(String, DeviceSource), String> {
    if let Some(id) = flag {
        let id = id.trim().to_string();
        if !Device::is_valid_id(&id) {
            return Err(format!(
                "--device-id must be 1-96 characters of A-Z a-z 0-9 . _ : - (got {id:?})"
            ));
        }
        return Ok((id, DeviceSource::Flag));
    }
    if let Some(id) = tokscale::read_device_id(home) {
        return Ok((id, DeviceSource::Tokscale));
    }
    Ok((machine_id.to_string(), DeviceSource::AgentBar))
}

pub fn run(ctx: &Ctx, home: &Path, args: &TokscaleArgs) -> Result<(), String> {
    let reader = ctx.reader()?;
    let sources = reader.enabled_sources().map_err(|e| e.to_string())?;
    let (id, from) = device_id(
        args.device_id.clone(),
        home,
        ctx.engine.store().machine_id(),
    )?;
    let payload = tokscale::payload(
        &reader,
        &sources,
        ctx.boundary.tz,
        ctx.now_ms,
        &tokscale::version_label(env!("CARGO_PKG_VERSION")),
        Some(Device { id, name: None }),
    )
    .map_err(|e| e.to_string())?;

    let note = match from {
        DeviceSource::Flag => "from --device-id",
        DeviceSource::Tokscale => {
            "tokscale's own id on this Mac: replaces, not adds to, `tokscale submit`"
        }
        DeviceSource::AgentBar => {
            "AgentBar's id: adds to anything `tokscale submit` sends from this Mac"
        }
    };
    eprintln!(
        "{}",
        ctx.style.dim(&format!(
            "agentbar: {} day(s), {} tokens, ${:.2}; device {} ({note}). Nothing was sent.",
            payload.summary.total_days,
            payload.summary.total_tokens,
            payload.summary.total_cost,
            payload.device.as_ref().map_or("", |d| d.id.as_str()),
        ))
    );

    match &args.out {
        None => ctx.emit_json(&payload),
        Some(path) => {
            let mut s = serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?;
            s.push('\n');
            std::fs::write(path, s).map_err(|e| format!("{}: {e}", path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_id_prefers_flag_then_tokscale_then_agentbar() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            device_id(None, home.path(), "mac-1").unwrap(),
            ("mac-1".into(), DeviceSource::AgentBar)
        );
        let dir = home.path().join(".config/tokscale");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("device.json"),
            r#"{"id":"ts-device","createdAt":"x"}"#,
        )
        .unwrap();
        assert_eq!(
            device_id(None, home.path(), "mac-1").unwrap(),
            ("ts-device".into(), DeviceSource::Tokscale)
        );
        assert_eq!(
            device_id(Some("mine".into()), home.path(), "mac-1").unwrap(),
            ("mine".into(), DeviceSource::Flag)
        );
        assert!(device_id(Some("bad id".into()), home.path(), "mac-1").is_err());
    }
}
