//! `agentbar sync`: what the app's iCloud sync has sent and
//! received. Only the app talks to iCloud; this reads the database.

use agentbar_core::{Engine, SyncStatus};
use chrono::{Local, TimeZone};

fn when(ms: Option<i64>) -> String {
    match ms.and_then(|ms| Local.timestamp_millis_opt(ms).single()) {
        Some(t) => t.format("%Y-%m-%d %H:%M").to_string(),
        None => "never".into(),
    }
}

pub fn format_status(s: &SyncStatus) -> String {
    let mut out = String::new();
    out.push_str(&format!("This Mac:      {}\n", s.machine_id));
    out.push_str(&format!("Last upload:   {}\n", when(s.last_send_ms)));
    out.push_str(&format!("Last download: {}\n", when(s.last_fetch_ms)));
    if let Some(e) = &s.last_error {
        out.push_str(&format!("Last error:    {e} ({})\n", when(s.last_error_ms)));
    }
    out.push_str(&format!(
        "Not uploaded:  {} hourly rollup(s)\n",
        s.pending_rollups
    ));
    out.push_str(&format!("Local events:  {}\n", s.local_events));
    if s.machines.is_empty() {
        out.push_str("Other Macs:    none\n");
    } else {
        out.push_str("Other Macs:\n");
        for m in &s.machines {
            let name = m
                .info
                .as_ref()
                .map(|i| i.name.as_str())
                .filter(|n| !n.is_empty())
                .unwrap_or(&m.machine_id);
            out.push_str(&format!(
                "  {name}: {} event(s) in {} hour(s), {} to {}\n",
                m.events,
                m.rollups,
                when(Some(m.first_hour_ms)),
                when(Some(m.last_hour_ms)),
            ));
        }
    }
    out
}

pub fn run(engine: &Engine) -> Result<(), String> {
    let status = engine.sync_status().map_err(|e| e.to_string())?;
    print!("{}", format_status(&status));
    Ok(())
}
