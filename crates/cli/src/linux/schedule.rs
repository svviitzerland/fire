//! When a function runs by itself: `--every 10m`, or a line like cron's.

use anyhow::{bail, ensure, Context, Result};

/// A minute on the clock of this machine.
pub struct Minute {
    /// Minutes since 1970, by the local clock.
    total: u64,
    minute: u32,
    hour: u32,
    day: u32,
    month: u32,
    weekday: u32,
}

impl Minute {
    pub fn now() -> Minute {
        unsafe {
            let time = libc::time(std::ptr::null_mut());
            let mut parts: libc::tm = std::mem::zeroed();
            libc::localtime_r(&time, &mut parts);
            Minute {
                total: ((time as i64 + parts.tm_gmtoff as i64) / 60) as u64,
                minute: parts.tm_min as u32,
                hour: parts.tm_hour as u32,
                day: parts.tm_mday as u32,
                month: parts.tm_mon as u32 + 1,
                weekday: parts.tm_wday as u32,
            }
        }
    }

    pub fn total(&self) -> u64 {
        self.total
    }
}

pub fn check(text: &str) -> Result<()> {
    is_due(text, &Minute::now()).map(|_| ())
}

pub fn is_due(text: &str, now: &Minute) -> Result<bool> {
    let fields: Vec<&str> = text.split_whitespace().collect();
    if let [interval] = fields[..] {
        return Ok(now.total.is_multiple_of(minutes(interval)?));
    }
    ensure!(fields.len() == 5, "--every needs something like 10m, 2h or 1d, or five fields like cron: \"0 3 * * *\"");
    let minute = matches(fields[0], now.minute, 0, 59)?;
    let hour = matches(fields[1], now.hour, 0, 23)?;
    let day = matches(fields[2], now.day, 1, 31)?;
    let month = matches(fields[3], now.month, 1, 12)?;
    // Sunday is 0 and 7.
    let weekday = matches(fields[4], now.weekday, 0, 7)? || (now.weekday == 0 && matches(fields[4], 7, 0, 7)?);
    // Like cron: if both are given, one of them is enough.
    let date = if fields[2].starts_with('*') || fields[4].starts_with('*') { day && weekday } else { day || weekday };
    Ok(minute && hour && month && date)
}

fn minutes(text: &str) -> Result<u64> {
    let wrong = || format!("--every {text:?} isn't a time. Use something like 10m, 2h or 1d");
    let unit = match text.chars().last() {
        Some('m') => 1,
        Some('h') => 60,
        Some('d') => 24 * 60,
        _ => bail!(wrong()),
    };
    let count: u32 = text[..text.len() - 1].parse().with_context(wrong)?;
    ensure!(count > 0, wrong());
    Ok(count as u64 * unit)
}

/// One field of cron: `*`, `5`, `1-5`, `*/10`, `8-18/2`, or several with commas.
fn matches(field: &str, value: u32, low: u32, high: u32) -> Result<bool> {
    let mut found = false;
    for part in field.split(',') {
        let wrong = || format!("--every: {part:?} isn't a number from {low} to {high}, a range, or */N");
        let (range, step) = part.split_once('/').map_or((part, None), |(range, step)| (range, Some(step)));
        let (from, to) = match range.split_once('-') {
            _ if range == "*" => (low, high),
            Some((from, to)) => (from.parse().with_context(wrong)?, to.parse().with_context(wrong)?),
            None => {
                let from = range.parse().with_context(wrong)?;
                (from, if step.is_some() { high } else { from })
            }
        };
        let step: u32 = step.unwrap_or("1").parse().with_context(wrong)?;
        ensure!(low <= from && from <= to && to <= high && step > 0, wrong());
        found |= (from..=to).contains(&value) && (value - from).is_multiple_of(step);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Friday, January 1, 2027.
    fn at(hour: u32, minute: u32) -> Minute {
        Minute { total: (20_819 * 24 + hour as u64) * 60 + minute as u64, minute, hour, day: 1, month: 1, weekday: 5 }
    }

    #[test]
    fn intervals() {
        assert!(is_due("10m", &at(3, 20)).unwrap() && !is_due("10m", &at(3, 21)).unwrap());
        assert!(is_due("2h", &at(4, 0)).unwrap() && !is_due("2h", &at(3, 0)).unwrap() && !is_due("2h", &at(4, 1)).unwrap());
        assert!(is_due("1d", &at(0, 0)).unwrap() && !is_due("1d", &at(12, 0)).unwrap());
        for wrong in ["", "10", "m", "0m", "-1m", "10s", "1.5h", "ä"] {
            assert!(is_due(wrong, &at(0, 0)).is_err(), "{wrong}");
        }
    }

    #[test]
    fn cron() {
        for (text, due) in [
            ("* * * * *", true),
            ("30 3 * * *", true),
            ("31 3 * * *", false),
            ("*/15 * * * *", true),
            ("*/20 * * * *", false),
            ("0,30 1-5 * * *", true),
            ("30 3 * * 1-5", true),
            ("30 3 * * 0", false),
            ("30 3 2 * *", false),
            ("30 3 2 * 5", true),
            ("30 3 1 2 *", false),
            ("10/20 * * * *", true),
        ] {
            assert_eq!(is_due(text, &at(3, 30)).unwrap(), due, "{text}");
        }
        let sunday = Minute { weekday: 0, ..at(3, 30) };
        assert!(is_due("30 3 * * 7", &sunday).unwrap() && is_due("30 3 * * 0", &sunday).unwrap());
        for wrong in ["60 * * * *", "* * 0 * *", "*/0 * * * *", "5-1 * * * *", "a * * * *", "* * * *"] {
            assert!(is_due(wrong, &at(0, 0)).is_err(), "{wrong}");
        }
    }
}
