use std::{
    fmt,
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use cortana_core::{BoxError, Hook, LlmRequest, RunContext};

pub(super) const MINUTE_MS: i64 = 60_000;
const DAY_MINUTES: i64 = 1440;

/// A fixed offset from UTC, parsed as `±HH:MM` with a maximum of 14 hours.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UtcOffset(i16);

impl FromStr for UtcOffset {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        const INVALID: &str = "expected a UTC offset in ±HH:MM format within ±14:00";
        let bytes = text.as_bytes();
        if !matches!(bytes, [b'+' | b'-', _, _, b':', _, _]) {
            return Err(INVALID);
        }
        let hours = number(&bytes[1..3]).ok_or(INVALID)?;
        let minutes = number(&bytes[4..6]).ok_or(INVALID)?;
        let offset = hours * 60 + minutes;
        if minutes >= 60 || offset > 14 * 60 {
            return Err(INVALID);
        }
        Ok(Self(if bytes[0] == b'-' { -offset } else { offset } as i16))
    }
}

impl fmt::Display for UtcOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { '-' } else { '+' };
        let minutes = self.0.abs();
        write!(f, "{sign}{:02}:{:02}", minutes / 60, minutes % 60)
    }
}

impl UtcOffset {
    /// The configured UTC offset in seconds.
    pub fn as_seconds(self) -> i32 {
        i32::from(self.0) * 60
    }

    pub(super) fn parse_local(self, text: &str) -> Option<i64> {
        let bytes = text.as_bytes();
        if !matches!(
            bytes,
            [_, _, _, _, b'-', _, _, b'-', _, _, b' ', _, _, b':', _, _]
        ) {
            return None;
        }
        let year = number(&bytes[0..4])?;
        let month = number(&bytes[5..7])?;
        let day = number(&bytes[8..10])?;
        let hour = number(&bytes[11..13])?;
        let minute = number(&bytes[14..16])?;
        if year == 0
            || !(1..=12).contains(&month)
            || !(1..=31).contains(&day)
            || hour >= 24
            || minute >= 60
        {
            return None;
        }
        let days = days_from_civil(year, month, day);
        if civil_from_days(days) != (year, month, day) {
            return None;
        }
        Some((days * DAY_MINUTES + hour * 60 + minute - i64::from(self.0)) * MINUTE_MS)
    }

    pub(super) fn local(self, stamp: i64) -> String {
        let minutes = stamp.div_euclid(MINUTE_MS) + i64::from(self.0);
        let (year, month, day) = civil_from_days(minutes.div_euclid(DAY_MINUTES));
        let time = minutes.rem_euclid(DAY_MINUTES);
        format!(
            "{year:04}-{month:02}-{day:02} {:02}:{:02} (UTC{self})",
            time / 60,
            time % 60
        )
    }
}

fn number(bytes: &[u8]) -> Option<i64> {
    bytes.iter().try_fold(0, |value, &byte| {
        byte.is_ascii_digit()
            .then(|| 10 * value + i64::from(byte - b'0'))
    })
}

// Shift the civil calendar to March so leap days fall at the end of a year.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    era * 146_097 + 365 * year_of_era + year_of_era / 4 - year_of_era / 100 + day_of_year - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = (month_index + 2) % 12 + 1;
    (era * 400 + year_of_era + i64::from(month <= 2), month, day)
}

pub(super) fn now() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_millis() as i64,
        Err(error) => -(error.duration().as_millis() as i64),
    }
}

#[derive(Clone, Copy)]
pub(super) struct Clock(pub(super) UtcOffset);

impl Clock {
    pub(super) fn current_time(&self) -> String {
        self.0.local(now())
    }
}

#[async_trait]
impl Hook for Clock {
    async fn before_llm_call(
        &self,
        _: &RunContext,
        request: &mut LlmRequest,
    ) -> Result<Option<String>, BoxError> {
        request
            .system
            .push_str(&format!("\n\nCurrent time is {}.", self.current_time()));
        Ok(None)
    }
}
