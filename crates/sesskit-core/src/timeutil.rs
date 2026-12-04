//! Time bound parsing and local display formatting matching Python CLI semantics.

use time::{Date, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

use crate::envelope::ApiError;

/// Parse a CLI time bound (`--since` / `--until`) relative to `now` (Unix seconds).
///
/// Supported forms:
/// - Relative duration: `7d`, `24h`, `30m`
/// - Unix timestamp: integer with at least 6 digits
/// - Local wall-clock datetime: `YYYY-MM-DD HH:MM:SS`, `YYYY-MM-DD HH:MM`, `YYYY-MM-DD`
///   (`is_until == true` advances date-only inputs to `23:59:59`).
pub fn parse_time_bound(raw: &str, is_until: bool, now: f64) -> Result<f64, ApiError> {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 {
        let (num_part, unit) = trimmed.split_at(trimmed.len() - 1);
        if !num_part.is_empty() && num_part.bytes().all(|b| b.is_ascii_digit()) {
            let mult = match unit {
                "d" => Some(86_400.0),
                "h" => Some(3_600.0),
                "m" => Some(60.0),
                _ => None,
            };
            if let Some(m) = mult {
                let count: f64 = num_part.parse().map_err(|_| parse_error(trimmed))?;
                return Ok(now - count * m);
            }
        }
    }

    if trimmed.len() >= 6 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(ts) = trimmed.parse::<f64>() {
            return Ok(ts);
        }
    }

    if let Some(ts) = parse_local_wall_time(trimmed, is_until) {
        return Ok(ts);
    }

    Err(parse_error(trimmed))
}

fn parse_error(raw: &str) -> ApiError {
    ApiError::usage(format!(
        "cannot parse time: {raw} (use YYYY-MM-DD, 'YYYY-MM-DD HH:MM', 7d/24h/30m, or unix timestamp)"
    ))
}

fn parse_local_wall_time(raw: &str, is_until: bool) -> Option<f64> {
    let offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    let (date_str, time_str) = match raw.split_once(' ') {
        Some((d, t)) => (d, Some(t)),
        None => (raw, None),
    };

    let mut date_parts = date_str.split('-');
    let year: i32 = date_parts.next()?.parse().ok()?;
    let month_num: u8 = date_parts.next()?.parse().ok()?;
    let day: u8 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() {
        return None;
    }
    let month = time::Month::try_from(month_num).ok()?;
    let date = Date::from_calendar_date(year, month, day).ok()?;

    let clock = match time_str {
        None => {
            if is_until {
                Time::from_hms(23, 59, 59).ok()?
            } else {
                Time::MIDNIGHT
            }
        }
        Some(t) => {
            let mut tp = t.split(':');
            let hour: u8 = tp.next()?.parse().ok()?;
            let min: u8 = tp.next()?.parse().ok()?;
            let sec: u8 = match tp.next() {
                Some(s) => s.parse().ok()?,
                None => 0,
            };
            if tp.next().is_some() {
                return None;
            }
            Time::from_hms(hour, min, sec).ok()?
        }
    };

    let pdt = PrimitiveDateTime::new(date, clock);
    Some(pdt.assume_offset(offset).unix_timestamp() as f64)
}

/// Format a Unix timestamp in local time as `MM-DD HH:MM` (matching Python `format_message_time`).
pub fn format_message_time(timestamp: f64) -> String {
    let offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    let secs = timestamp.floor() as i64;
    let Ok(dt) = OffsetDateTime::from_unix_timestamp(secs) else {
        return String::new();
    };
    let local = dt.to_offset(offset);
    format!(
        "{:02}-{:02} {:02}:{:02}",
        u8::from(local.month()),
        local.day(),
        local.hour(),
        local.minute()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_relative_and_unix_bounds() {
        let now = 1_700_000_000.0;
        assert_eq!(
            parse_time_bound("7d", false, now).unwrap(),
            now - 7.0 * 86_400.0
        );
        assert_eq!(
            parse_time_bound("24h", false, now).unwrap(),
            now - 24.0 * 3_600.0
        );
        assert_eq!(
            parse_time_bound("30m", false, now).unwrap(),
            now - 30.0 * 60.0
        );
        assert_eq!(
            parse_time_bound("1700000000", false, now).unwrap(),
            1_700_000_000.0
        );
        assert!(parse_time_bound("10s", false, now).is_err());
        assert!(parse_time_bound("bogus", false, now).is_err());
    }

    #[test]
    fn parses_date_and_datetime_bounds() {
        let since = parse_time_bound("2026-11-01", false, 0.0).unwrap();
        let until = parse_time_bound("2026-11-01", true, 0.0).unwrap();
        assert_eq!((until - since) as i64, 86_399);

        let dt = parse_time_bound("2026-11-01 12:30", false, 0.0).unwrap();
        let dt_sec = parse_time_bound("2026-11-01 12:30:45", false, 0.0).unwrap();
        assert_eq!((dt_sec - dt) as i64, 45);
    }
}
