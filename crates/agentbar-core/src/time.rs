//! Logical-day bucketing. A "day" runs from `rollover_hour` local time to
//! `rollover_hour` the next day (default 04:00), so late-night sessions count
//! toward the previous day. Timestamps are stored in UTC; bucketing happens at
//! query time with the *current* timezone.

use chrono::{DateTime, Datelike, Duration, LocalResult, NaiveDate, TimeZone, Utc, Weekday};
use chrono_tz::Tz;

pub const DEFAULT_ROLLOVER_HOUR: u8 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayBoundary {
    pub tz: Tz,
    /// 0..=23
    pub rollover_hour: u8,
}

impl DayBoundary {
    pub fn new(tz: Tz, rollover_hour: u8) -> DayBoundary {
        assert!(rollover_hour < 24, "rollover_hour must be 0..=23");
        DayBoundary { tz, rollover_hour }
    }

    /// The logical day containing `ts_ms` (unix ms, UTC).
    pub fn logical_day(&self, ts_ms: i64) -> NaiveDate {
        let utc = DateTime::<Utc>::from_timestamp_millis(ts_ms).expect("timestamp in range");
        let local = utc.with_timezone(&self.tz).naive_local();
        (local - Duration::hours(i64::from(self.rollover_hour))).date()
    }

    /// UTC ms at which logical day `day` begins.
    ///
    /// If the rollover wall-clock time does not exist on that date (DST
    /// spring-forward gap) the first valid instant after it is used; if it is
    /// ambiguous (fall-back) the earlier instant is used.
    pub fn day_start_ms(&self, day: NaiveDate) -> i64 {
        let mut naive = day
            .and_hms_opt(u32::from(self.rollover_hour), 0, 0)
            .expect("valid hour");
        loop {
            match self.tz.from_local_datetime(&naive) {
                LocalResult::Single(t) => return t.timestamp_millis(),
                LocalResult::Ambiguous(a, b) => {
                    return a.timestamp_millis().min(b.timestamp_millis());
                }
                LocalResult::None => naive += Duration::minutes(15),
            }
        }
    }

    /// Half-open UTC range `[start, end)` of logical day `day`. Not always
    /// 24h long (DST).
    pub fn day_range_ms(&self, day: NaiveDate) -> (i64, i64) {
        (
            self.day_start_ms(day),
            self.day_start_ms(day + Duration::days(1)),
        )
    }

    /// Fraction (0.0..=1.0) of logical day elapsed at `now_ms`. Used by the
    /// gauge's time-of-day fallback: 1.0 at the next rollover.
    pub fn elapsed_fraction(&self, now_ms: i64) -> f64 {
        let (start, end) = self.day_range_ms(self.logical_day(now_ms));
        ((now_ms - start) as f64 / (end - start) as f64).clamp(0.0, 1.0)
    }
}

/// Monday of the ISO week containing `day`. Weeks start on Monday everywhere.
pub fn week_start(day: NaiveDate) -> NaiveDate {
    day - Duration::days(i64::from(day.weekday().num_days_from_monday()))
}

/// 0 = Monday … 6 = Sunday.
pub fn weekday_index(day: NaiveDate) -> u8 {
    day.weekday().num_days_from_monday() as u8
}

pub fn weekday_from_index(i: u8) -> Weekday {
    Weekday::try_from(i).expect("0..=6")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::America::Los_Angeles;

    fn la(y: i32, m: u32, d: u32, h: u32, mi: u32) -> i64 {
        Los_Angeles
            .with_ymd_and_hms(y, m, d, h, mi, 0)
            .single()
            .unwrap()
            .timestamp_millis()
    }

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn rollover_assigns_late_night_to_previous_day() {
        let b = DayBoundary::new(Los_Angeles, 4);
        assert_eq!(b.logical_day(la(2026, 12, 9, 3, 59)), date(2026, 12, 8));
        assert_eq!(b.logical_day(la(2026, 12, 9, 4, 0)), date(2026, 12, 9));
        assert_eq!(b.logical_day(la(2026, 12, 9, 23, 30)), date(2026, 12, 9));
    }

    #[test]
    fn midnight_rollover_is_calendar_day() {
        let b = DayBoundary::new(Los_Angeles, 0);
        assert_eq!(b.logical_day(la(2026, 12, 9, 0, 0)), date(2026, 12, 9));
        assert_eq!(b.logical_day(la(2026, 12, 8, 23, 59)), date(2026, 12, 8));
    }

    #[test]
    fn day_range_is_24h_normally_and_23_25_around_dst() {
        let b = DayBoundary::new(Los_Angeles, 4);
        let (s, e) = b.day_range_ms(date(2026, 12, 9));
        assert_eq!(s, la(2026, 12, 9, 4, 0));
        assert_eq!(e - s, 24 * 3_600_000);
        // US DST 2026: starts Mar 8, ends Nov 1 (transitions at 02:00).
        let (s, e) = b.day_range_ms(date(2026, 3, 7));
        assert_eq!(e - s, 23 * 3_600_000);
        let (s, e) = b.day_range_ms(date(2026, 10, 31));
        assert_eq!(e - s, 25 * 3_600_000);
    }

    #[test]
    fn rollover_inside_dst_gap_moves_forward() {
        // 02:00 does not exist on 2026-03-08 in LA.
        let b = DayBoundary::new(Los_Angeles, 2);
        assert_eq!(b.day_start_ms(date(2026, 3, 8)), la(2026, 3, 8, 3, 0));
    }

    #[test]
    fn elapsed_fraction_bounds() {
        let b = DayBoundary::new(Los_Angeles, 4);
        assert_eq!(b.elapsed_fraction(la(2026, 12, 9, 4, 0)), 0.0);
        assert!((b.elapsed_fraction(la(2026, 12, 9, 16, 0)) - 0.5).abs() < 1e-9);
        assert!(b.elapsed_fraction(la(2026, 12, 10, 3, 59)) > 0.99);
    }

    #[test]
    fn weeks_start_monday() {
        // 2026-12-09 is a Wednesday.
        assert_eq!(week_start(date(2026, 12, 9)), date(2026, 12, 7));
        assert_eq!(week_start(date(2026, 12, 7)), date(2026, 12, 7));
        assert_eq!(weekday_index(date(2026, 12, 13)), 6);
        assert_eq!(weekday_from_index(2), Weekday::Wed);
    }
}
