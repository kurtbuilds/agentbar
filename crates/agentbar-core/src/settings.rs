//! User settings shared by the app and the CLI, stored in the
//! `setting` table so both agree on them.

use crate::store::{Reader, Result, Store};
use crate::time::{DEFAULT_ROLLOVER_HOUR, DayBoundary};
use chrono_tz::Tz;

/// `setting` keys.
pub mod keys {
    /// Hour (0–23) at which a logical day starts.
    pub const ROLLOVER_HOUR: &str = "rollover_hour";
    /// Unix ms when the first-launch source opt-in finished.
    pub const ONBOARDING_COMPLETED_MS: &str = "onboarding_completed_ms";
    /// `"1"`/`"0"`: refresh prices from models.dev about once a day.
    pub const PRICE_REFRESH_ENABLED: &str = "price_refresh_enabled";
    /// Unix ms of the last successful price refresh. Written by the core only.
    pub const LAST_PRICE_REFRESH_MS: &str = "prices.last_refresh_ms";
    /// `"1"`/`"0"`: show "includes N unpriced tokens" warnings.
    pub const SHOW_UNPRICED_WARNINGS: &str = "show_unpriced_warnings";
    /// `"1"`/`"0"`: submit this machine's usage to tokscale in the
    /// background (see [`crate::tokscale`]). Off unless turned on.
    pub const TOKSCALE_SUBMIT_ENABLED: &str = "tokscale.submit_enabled";
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub rollover_hour: u8,
    /// `None` until the first-launch source opt-in finished. The app ingests
    /// nothing before then.
    pub onboarding_completed_ms: Option<i64>,
    pub price_refresh_enabled: bool,
    /// Read-only for callers: [`Settings::save`] never writes it.
    pub last_price_refresh_ms: Option<i64>,
    pub show_unpriced_warnings: bool,
    pub tokscale_submit_enabled: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            rollover_hour: DEFAULT_ROLLOVER_HOUR,
            onboarding_completed_ms: None,
            price_refresh_enabled: true,
            last_price_refresh_ms: None,
            show_unpriced_warnings: true,
            tokscale_submit_enabled: false,
        }
    }
}

fn flag(v: Option<String>, default: bool) -> bool {
    match v.as_deref() {
        Some("1") | Some("true") => true,
        Some("0") | Some("false") => false,
        _ => default,
    }
}

fn flag_str(b: bool) -> &'static str {
    if b { "1" } else { "0" }
}

impl Settings {
    /// Read settings with `get` (a `setting` lookup); missing or malformed
    /// values fall back to the defaults.
    pub fn load(get: impl Fn(&str) -> Result<Option<String>>) -> Result<Settings> {
        let d = Settings::default();
        Ok(Settings {
            rollover_hour: get(keys::ROLLOVER_HOUR)?
                .and_then(|v| v.parse::<u8>().ok())
                .filter(|h| *h < 24)
                .unwrap_or(d.rollover_hour),
            onboarding_completed_ms: get(keys::ONBOARDING_COMPLETED_MS)?
                .and_then(|v| v.parse().ok()),
            price_refresh_enabled: flag(get(keys::PRICE_REFRESH_ENABLED)?, d.price_refresh_enabled),
            last_price_refresh_ms: get(keys::LAST_PRICE_REFRESH_MS)?.and_then(|v| v.parse().ok()),
            show_unpriced_warnings: flag(
                get(keys::SHOW_UNPRICED_WARNINGS)?,
                d.show_unpriced_warnings,
            ),
            tokscale_submit_enabled: flag(
                get(keys::TOKSCALE_SUBMIT_ENABLED)?,
                d.tokscale_submit_enabled,
            ),
        })
    }

    /// Write every user-editable setting. `last_price_refresh_ms` belongs to
    /// the price refresh and is left alone; an onboarding completion time
    /// already stored is kept.
    pub fn save(&self, store: &Store) -> Result<()> {
        store.set_setting(keys::ROLLOVER_HOUR, &self.rollover_hour.min(23).to_string())?;
        match self.onboarding_completed_ms {
            Some(ms) => {
                if store.setting(keys::ONBOARDING_COMPLETED_MS)?.is_none() {
                    store.set_setting(keys::ONBOARDING_COMPLETED_MS, &ms.to_string())?;
                }
            }
            None => store.delete_setting(keys::ONBOARDING_COMPLETED_MS)?,
        }
        store.set_setting(
            keys::PRICE_REFRESH_ENABLED,
            flag_str(self.price_refresh_enabled),
        )?;
        store.set_setting(
            keys::SHOW_UNPRICED_WARNINGS,
            flag_str(self.show_unpriced_warnings),
        )?;
        store.set_setting(
            keys::TOKSCALE_SUBMIT_ENABLED,
            flag_str(self.tokscale_submit_enabled),
        )
    }

    pub fn onboarding_completed(&self) -> bool {
        self.onboarding_completed_ms.is_some()
    }

    /// The day boundary in `tz` with this rollover hour.
    pub fn day_boundary(&self, tz: Tz) -> DayBoundary {
        DayBoundary::new(tz, self.rollover_hour.min(23))
    }

    /// The day boundary the app and the CLI both use: the stored rollover
    /// hour (or `rollover_override`, e.g. the CLI's `--rollover-hour`) in
    /// `tz`, the machine's time zone unless overridden.
    pub fn day_boundary_with(&self, tz: Tz, rollover_override: Option<u8>) -> DayBoundary {
        match rollover_override {
            Some(h) => DayBoundary::new(tz, h.min(23)),
            None => self.day_boundary(tz),
        }
    }
}

impl Store {
    pub fn settings(&self) -> Result<Settings> {
        Settings::load(|k| self.setting(k))
    }

    /// See [`Settings::day_boundary_with`].
    pub fn day_boundary(&self, tz: Tz, rollover_override: Option<u8>) -> Result<DayBoundary> {
        Ok(self.settings()?.day_boundary_with(tz, rollover_override))
    }
}

impl Reader {
    /// Settings as last committed; never waits for the writer.
    pub fn settings(&self) -> Result<Settings> {
        Settings::load(|k| self.setting(k))
    }

    /// See [`Settings::day_boundary_with`].
    pub fn day_boundary(&self, tz: Tz, rollover_override: Option<u8>) -> Result<DayBoundary> {
        Ok(self.settings()?.day_boundary_with(tz, rollover_override))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_boundary_from_setting_or_override() {
        let store = Store::open_in_memory().unwrap();
        let reader = store.reader().unwrap();
        let tz: Tz = "Europe/Berlin".parse().unwrap();
        assert_eq!(
            store.day_boundary(tz, None).unwrap(),
            DayBoundary::new(tz, DEFAULT_ROLLOVER_HOUR)
        );
        store.set_setting(keys::ROLLOVER_HOUR, "7").unwrap();
        assert_eq!(
            store.day_boundary(tz, None).unwrap(),
            DayBoundary::new(tz, 7)
        );
        assert_eq!(
            reader.day_boundary(tz, None).unwrap(),
            DayBoundary::new(tz, 7)
        );
        assert_eq!(
            store.day_boundary(tz, Some(0)).unwrap(),
            DayBoundary::new(tz, 0)
        );
    }

    #[test]
    fn defaults_then_roundtrip() {
        let store = Store::open_in_memory().unwrap();
        let reader = store.reader().unwrap();
        assert_eq!(store.settings().unwrap(), Settings::default());
        let s = Settings {
            rollover_hour: 6,
            onboarding_completed_ms: Some(42),
            price_refresh_enabled: false,
            last_price_refresh_ms: Some(7),
            show_unpriced_warnings: false,
            tokscale_submit_enabled: true,
        };
        s.save(&store).unwrap();
        let back = reader.settings().unwrap();
        // The refresh time is owned by the price refresh, not the caller.
        assert_eq!(
            back,
            Settings {
                last_price_refresh_ms: None,
                ..s
            }
        );
        assert!(back.onboarding_completed());
    }

    #[test]
    fn onboarding_time_is_kept_and_bad_values_fall_back() {
        let store = Store::open_in_memory().unwrap();
        let mut s = Settings {
            onboarding_completed_ms: Some(1),
            ..Settings::default()
        };
        s.save(&store).unwrap();
        s.onboarding_completed_ms = Some(2);
        s.save(&store).unwrap();
        assert_eq!(store.settings().unwrap().onboarding_completed_ms, Some(1));
        store.set_setting(keys::ROLLOVER_HOUR, "99").unwrap();
        store
            .set_setting(keys::PRICE_REFRESH_ENABLED, "maybe")
            .unwrap();
        let back = store.settings().unwrap();
        assert_eq!(back.rollover_hour, DEFAULT_ROLLOVER_HOUR);
        assert!(back.price_refresh_enabled);
    }
}
