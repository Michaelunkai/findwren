//! Date expressions of `dm:`, `dc:` and `da:`, compiled once per search to a
//! span of Unix time. Calendar arithmetic happens in local time.

use crate::query::{civil_from_days, month_range, parse_date_value, parse_duration, split_range, weekday_range, ymd_to_unix};
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Globalization::{GetLocaleInfoEx, LOCALE_IFIRSTDAYOFWEEK};
use windows::Win32::System::Time::{
    FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime, TzSpecificLocalTimeToSystemTime,
};
use windows::core::PCWSTR;

const DAY: u64 = 86_400;

/// Matches `from <= t < to`, or the opposite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub from: u64,
    pub to: u64,
    pub not: bool,
}

impl Span {
    fn new(from: u64, to: u64) -> Self {
        Self { from, to, not: false }
    }

    pub fn contains(&self, t: u64) -> bool {
        (self.from <= t && t < self.to) != self.not
    }
}

/// Seconds since 1970 between UTC and local wall-clock time.
fn convert(secs: u64, to_local: bool) -> u64 {
    let ticks = secs * 10_000_000 + crate::index::FILETIME_TO_UNIX_EPOCH;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut a, mut b, mut out) = (SYSTEMTIME::default(), SYSTEMTIME::default(), FILETIME::default());
    let ok = unsafe {
        FileTimeToSystemTime(&ft, &mut a).is_ok()
            && if to_local {
                SystemTimeToTzSpecificLocalTime(None, &a, &mut b).is_ok()
            } else {
                TzSpecificLocalTimeToSystemTime(None, &a, &mut b).is_ok()
            }
            && SystemTimeToFileTime(&b, &mut out).is_ok()
    };
    if !ok {
        return secs;
    }
    let ticks = (out.dwHighDateTime as u64) << 32 | out.dwLowDateTime as u64;
    ticks.saturating_sub(crate::index::FILETIME_TO_UNIX_EPOCH) / 10_000_000
}

/// 0 = Sunday.
fn first_weekday() -> u64 {
    let mut b = [0u16; 4];
    unsafe { GetLocaleInfoEx(PCWSTR::null(), LOCALE_IFIRSTDAYOFWEEK, Some(&mut b)) };
    // The locale counts from Monday.
    (b[0].wrapping_sub(b'0' as u16) as u64 % 7 + 1) % 7
}

pub fn compile(spec: &str, now_utc: u64) -> Option<Span> {
    let local = compile_local(&spec.trim().to_lowercase(), convert(now_utc, true), first_weekday())?;
    let utc = |t: u64| if t == 0 || t == u64::MAX { t } else { convert(t, false) };
    Some(Span { from: utc(local.from), to: utc(local.to), ..local })
}

/// `now` and the result are local wall-clock seconds.
fn compile_local(s: &str, now: u64, first: u64) -> Option<Span> {
    if s.is_empty() {
        return Some(Span::new(1, u64::MAX));
    }
    for op in ["<=", ">=", "==", "!=", "=", "<", ">", "!"] {
        if let Some(rest) = s.strip_prefix(op) {
            let v = value(rest.trim(), now, first)?;
            return Some(match op {
                "<" => Span::new(1, v.from),
                "<=" => Span::new(1, v.to),
                ">" => Span::new(v.to, u64::MAX),
                ">=" => Span::new(v.from, u64::MAX),
                "!=" | "!" => Span { not: true, ..v },
                _ => v,
            });
        }
    }
    if let Some((a, b)) = s.split_once("..") {
        // `1day..2days`: between one and two days ago.
        if let (Some(a), Some(b)) = (parse_duration(a), parse_duration(b)) {
            return Some(Span::new(now.saturating_sub(a.max(b)), now.saturating_sub(a.min(b)) + 1));
        }
        let from = if a.is_empty() { 1 } else { value(a, now, first)?.from };
        let to = if b.is_empty() { u64::MAX } else { value(b, now, first)?.to };
        return Some(Span::new(from, to));
    }
    if let Some(v) = value(s, now, first) {
        return Some(v);
    }
    let (a, b) = split_range(s)?;
    Some(Span::new(value(&a, now, first)?.from, value(&b, now, first)?.to))
}

/// One date, month, year or named period.
fn value(s: &str, now: u64, first: u64) -> Option<Span> {
    let today = now / DAY * DAY;
    let (y, m, _) = civil_from_days((now / DAY) as i64);
    match s {
        "today" => return Some(Span::new(today, today + DAY)),
        "yesterday" => return Some(Span::new(today - DAY, today)),
        "tomorrow" => return Some(Span::new(today + DAY, today + 2 * DAY)),
        "mtd" => return Some(Span::new(month(y, m, 0)?, now + 1)),
        "qtd" => return Some(Span::new(month(y, (m - 1) / 3 * 3 + 1, 0)?, now + 1)),
        "ytd" => return Some(Span::new(month(y, 1, 0)?, now + 1)),
        "unknown" => return Some(Span::new(0, 1)),
        _ => {}
    }
    if let Some(v) = period(s, now, y, m, first) {
        return Some(v);
    }
    // `2days`: the last two days.
    if let Some(d) = parse_duration(s) {
        return Some(Span::new(now.saturating_sub(d), now + 1));
    }
    if let Some((a, b)) = month_range(s, now).or_else(|| weekday_range(s, now, first)) {
        return Some(Span::new(a, b));
    }
    let digits = |t: &str| t.bytes().all(|b| b.is_ascii_digit());
    if s.len() == 4 && digits(s) {
        let y: u64 = s.parse().ok()?;
        return (1601..=9998).contains(&y).then(|| Some(Span::new(month(y, 1, 0)?, month(y + 1, 1, 0)?))).flatten();
    }
    if let Some((y, m)) = s.split_once(['-', '/']).filter(|(y, m)| y.len() == 4 && digits(y) && digits(m)) {
        let (y, m) = (y.parse().ok()?, m.parse().ok().filter(|m| (1..=12).contains(m))?);
        return Some(Span::new(month(y, m, 0)?, month(y, m, 1)?));
    }
    let t = parse_date_value(s, now)?;
    // With a time of day the span is that minute or second, else the day.
    let width = match s.split_once('t').map(|(_, t)| t.matches(':').count()) {
        Some(1) => 60,
        Some(2) => 1,
        _ => DAY,
    };
    Some(Span::new(t, t + width))
}

/// First day of a month, `add` months later.
fn month(y: u64, m: u64, add: i64) -> Option<u64> {
    let n = (y * 12 + m - 1).checked_add_signed(add)?;
    ymd_to_unix(n / 12, n % 12 + 1, 1)
}

/// `thisweek`, `lastmonth`, `last3days`, `nextyear`...
fn period(s: &str, now: u64, y: u64, m: u64, first: u64) -> Option<Span> {
    let (dir, rest) = [("this", 0i64), ("current", 0), ("last", -1), ("past", -1), ("prev", -1), ("previous", -1), ("next", 1), ("coming", 1)]
        .into_iter()
        .filter_map(|(p, d)| Some((d, s.strip_prefix(p)?)))
        .min_by_key(|(_, r)| r.len())?;
    let split = rest.find(|c: char| !c.is_ascii_digit())?;
    let (n, unit) = rest.split_at(split);
    let unit = unit.strip_suffix('s').unwrap_or(unit);
    if !n.is_empty() {
        let seconds = parse_duration(&format!("{n}{unit}s")).or_else(|| parse_duration(&format!("{n}{unit}")))?;
        return Some(if dir < 0 { Span::new(now.saturating_sub(seconds), now + 1) } else { Span::new(now, now + seconds) });
    }
    let fixed = |start: u64, len: u64| {
        let start = start.checked_add_signed(dir * len as i64)?;
        Some(Span::new(start, start + len))
    };
    match unit {
        "minute" | "min" => fixed(now / 60 * 60, 60),
        "hour" => fixed(now / 3600 * 3600, 3600),
        "day" => fixed(now / DAY * DAY, DAY),
        "week" => {
            // 1970-01-01 was a Thursday.
            let weekday = (now / DAY + 4) % 7;
            fixed((now / DAY - (weekday + 7 - first) % 7) * DAY, 7 * DAY)
        }
        "month" => Some(Span::new(month(y, m, dir)?, month(y, m, dir + 1)?)),
        "quarter" => {
            let q = (m - 1) / 3 * 3 + 1;
            Some(Span::new(month(y, q, dir * 3)?, month(y, q, dir * 3 + 3)?))
        }
        "year" => Some(Span::new(month(y, 1, dir * 12)?, month(y, 1, dir * 12 + 12)?)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(y: u64, m: u64, d: u64) -> u64 {
        ymd_to_unix(y, m, d).unwrap()
    }

    #[test]
    fn spans() {
        let now = at(2026, 12, 31) + 5 * 3600; // a Thursday
        let c = |s: &str| compile_local(s, now, 0).map(|v| (v.from, v.to));
        assert_eq!(c("today"), Some((at(2026, 12, 31), at(2027, 1, 1))));
        assert_eq!(c("thisweek"), Some((at(2026, 12, 27), at(2027, 1, 3))));
        assert_eq!(compile_local("lastweek", now, 1).map(|v| v.from), Some(at(2026, 12, 21)));
        assert_eq!(c("lastmonth"), Some((at(2026, 11, 1), at(2026, 12, 1))));
        assert_eq!(c("nextmonth"), Some((at(2027, 1, 1), at(2027, 2, 1))));
        assert_eq!(c("lastyear"), Some((at(2025, 1, 1), at(2026, 1, 1))));
        assert_eq!(c("last2days"), Some((now - 2 * DAY, now + 1)));
        assert_eq!(c("2026"), Some((at(2026, 1, 1), at(2027, 1, 1))));
        assert_eq!(c("2026-02"), Some((at(2026, 2, 1), at(2026, 3, 1))));
        assert_eq!(c("2026-02-03"), Some((at(2026, 2, 3), at(2026, 2, 4))));
        assert_eq!(c(">=2026-12-01"), Some((at(2026, 12, 1), u64::MAX)));
        assert_eq!(c("<2026"), Some((1, at(2026, 1, 1))));
        assert_eq!(c("2026-02-01..2026-02-03"), Some((at(2026, 2, 1), at(2026, 2, 4))));
        assert_eq!(c("..2026-02"), Some((1, at(2026, 3, 1))));
        assert_eq!(c("monday"), Some((at(2026, 12, 28), at(2026, 12, 29))));
        assert_eq!(c("fri").map(|v| v.0), Some(at(2027, 1, 1)), "this week, even if still to come");
        assert_eq!(c("nonsense"), None);
    }

    #[test]
    fn local_time_round_trips() {
        let t = at(2026, 7, 1) + 12 * 3600;
        assert_eq!(convert(convert(t, true), false), t);
    }
}
