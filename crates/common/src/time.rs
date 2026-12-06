//! Time strings from external APIs to unix seconds, UTC.

/// `2026-10-16` (KST midnight, the team's day), `2026-10-16T09:30:00.000Z` or
/// `2026-10-16T09:30:00.000+09:00` to unix seconds.
pub fn parse_time(s: &str) -> Option<i64> {
    let date = s.get(..10)?;
    let rest = &s[10..];
    let mut d = date.split('-').map(str::parse::<u32>);
    let (y, m, dd) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let midnight_kst = crate::kakao::kst_midnight(i64::from(y), m, dd);
    if rest.is_empty() {
        return Some(midnight_kst);
    }
    let rest = rest.strip_prefix('T')?;
    let hms: Vec<u32> = rest
        .get(..8)?
        .split(':')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    let [h, mi, se] = hms[..] else { return None };
    let utc_midnight = midnight_kst + 9 * 3600;
    let mut t = utc_midnight + i64::from(h * 3600 + mi * 60 + se);
    // Offset after the time and an optional fraction: `Z`, `+09:00`, `-05:00`.
    let tz = rest[8..].trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    if let Some(off) = tz.strip_prefix('+').or_else(|| tz.strip_prefix('-')) {
        let sign = if tz.starts_with('+') { 1 } else { -1 };
        let mut p = off.split(':').map(str::parse::<i64>);
        let (oh, om) = (p.next()?.ok()?, p.next().and_then(Result::ok).unwrap_or(0));
        t -= sign * (oh * 3600 + om * 60);
    }
    Some(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_times_and_bare_dates() {
        assert_eq!(parse_time("2026-11-24T05:00:00Z"), Some(1_795_496_400));
        assert_eq!(parse_time("2026-11-24T05:00:00.123Z"), Some(1_795_496_400));
        assert_eq!(parse_time("2026-11-24T14:00:00+09:00"), Some(1_795_496_400));
        assert_eq!(parse_time("2026-11-23T23:00:00-06:00"), Some(1_795_496_400));
        assert_eq!(parse_time("2026-11-24"), Some(1_795_496_400 - 14 * 3600));
        assert_eq!(parse_time("junk"), None);
    }
}
