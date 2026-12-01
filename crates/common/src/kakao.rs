//! Parses KakaoTalk chat exports (Android, iOS, Windows PC `.txt`; Mac `.csv`) into messages.
//!
//! Times in exports are local Korean time and are converted to unix seconds, UTC.
//! System lines (joins, leaves, date headers) are dropped.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KakaoMessage {
    /// Unix seconds, UTC.
    pub ts: i64,
    pub author: String,
    pub text: String,
}

const KST_OFFSET_SECS: i64 = 9 * 3600;

/// Returns the chat messages in file order. A file in no known format yields an empty list.
pub fn parse_kakao(raw: &str) -> Vec<KakaoMessage> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let first = raw.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    if first.trim_start().starts_with("Date,User,Message") {
        return parse_mac_csv(raw);
    }
    parse_text(raw)
}

/// Android, iOS and Windows PC exports: one message starts per line, later lines continue it.
fn parse_text(raw: &str) -> Vec<KakaoMessage> {
    let mut out: Vec<KakaoMessage> = Vec::new();
    // Date from the last header line; Windows PC lines carry only a time.
    let mut day: Option<(i64, u32, u32)> = None;
    // false after a system line, so its continuation lines are dropped too.
    let mut in_message = false;

    for line in raw.lines() {
        if let Some(d) = date_header(line) {
            day = Some(d);
            in_message = false;
            continue;
        }
        match parse_line(line, day) {
            Some(Line::Message(m)) => {
                out.push(m);
                in_message = true;
            }
            Some(Line::System) => in_message = false,
            None => {
                if in_message && let Some(last) = out.last_mut() {
                    last.text.push('\n');
                    last.text.push_str(line);
                }
            }
        }
    }
    for m in &mut out {
        m.text.truncate(m.text.trim_end().len());
    }
    out
}

enum Line {
    Message(KakaoMessage),
    System,
}

fn parse_line(line: &str, day: Option<(i64, u32, u32)>) -> Option<Line> {
    // Android: `2024년 1월 1일 오후 3:15, 홍길동 : 안녕`
    // iOS:     `2024. 1. 1. 오후 3:15, 홍길동 : 안녕`
    if let Some((date, rest)) = korean_date(line).or_else(|| dotted_date(line)) {
        let (hm, rest) = ampm_time(rest.strip_prefix(' ')?)?;
        let rest = rest.strip_prefix(", ")?;
        return Some(match rest.split_once(" : ") {
            Some((author, text)) => Line::Message(KakaoMessage {
                ts: kst_to_utc(date, hm),
                author: author.to_owned(),
                text: text.to_owned(),
            }),
            None => Line::System,
        });
    }
    // Windows PC: `[홍길동] [오후 3:15] 안녕`
    let rest = line.strip_prefix('[')?;
    let (author, rest) = rest.split_once("] [")?;
    let (hm, rest) = ampm_time(rest)?;
    let text = rest.strip_prefix("] ").or_else(|| rest.strip_prefix(']'))?;
    Some(Line::Message(KakaoMessage {
        ts: kst_to_utc(day?, hm),
        author: author.to_owned(),
        text: text.to_owned(),
    }))
}

/// `2024년 1월 1일 월요일`, optionally wrapped in dashes (Windows PC). No time after the date.
fn date_header(line: &str) -> Option<(i64, u32, u32)> {
    let core = line.trim().trim_matches('-').trim();
    let (date, rest) = korean_date(core)?;
    let rest = rest.trim();
    (rest.is_empty() || rest.ends_with("요일")).then_some(date)
}

fn korean_date(s: &str) -> Option<((i64, u32, u32), &str)> {
    let (y, s) = number(s)?;
    let (m, s) = number(s.strip_prefix("년 ")?)?;
    let (d, s) = number(s.strip_prefix("월 ")?)?;
    Some(((y as i64, m, d), s.strip_prefix('일')?))
}

fn dotted_date(s: &str) -> Option<((i64, u32, u32), &str)> {
    let (y, s) = number(s)?;
    let (m, s) = number(s.strip_prefix(". ")?)?;
    let (d, s) = number(s.strip_prefix(". ")?)?;
    Some(((y as i64, m, d), s.strip_prefix('.')?))
}

/// `오후 3:15` -> (15, 15).
fn ampm_time(s: &str) -> Option<((u32, u32, u32), &str)> {
    let (pm, s) = if let Some(r) = s.strip_prefix("오전 ") {
        (false, r)
    } else {
        (true, s.strip_prefix("오후 ")?)
    };
    let (h, s) = number(s)?;
    let (min, s) = number(s.strip_prefix(':')?)?;
    if !(1..=12).contains(&h) || min > 59 {
        return None;
    }
    Some(((h % 12 + if pm { 12 } else { 0 }, min, 0), s))
}

fn number(s: &str) -> Option<(u32, &str)> {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    Some((s[..end].parse().ok()?, &s[end..]))
}

/// Mac export: CSV with header `Date,User,Message`; Date is `YYYY-MM-DD HH:MM:SS` local time.
fn parse_mac_csv(raw: &str) -> Vec<KakaoMessage> {
    csv_rows(raw)
        .into_iter()
        .skip(1)
        .filter_map(|row| {
            let [date, author, text] = <[String; 3]>::try_from(row).ok()?;
            let (ymd, hms) = date.trim().split_once(' ')?;
            let mut d = ymd.split('-').map(str::parse::<u32>);
            let mut t = hms.split(':').map(str::parse::<u32>);
            let date = (d.next()?.ok()? as i64, d.next()?.ok()?, d.next()?.ok()?);
            let time = (
                t.next()?.ok()?,
                t.next()?.ok()?,
                t.next().and_then(Result::ok).unwrap_or(0),
            );
            Some(KakaoMessage {
                ts: kst_to_utc(date, time),
                author,
                text,
            })
        })
        .collect()
}

/// Minimal RFC 4180 reader: quoted fields may hold commas, `""` and newlines.
fn csv_rows(raw: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, quoted) {
            ('"', true) if chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            ('"', _) => quoted = !quoted,
            (',', false) => row.push(std::mem::take(&mut field)),
            ('\r', false) => {}
            ('\n', false) => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            (c, _) => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

/// Unix seconds of 00:00 KST on the given date.
pub fn kst_midnight(y: i64, m: u32, d: u32) -> i64 {
    kst_to_utc((y, m, d), (0, 0, 0))
}

fn kst_to_utc((y, m, d): (i64, u32, u32), (h, min, s): (u32, u32, u32)) -> i64 {
    days_from_civil(y, m, d) * 86_400 + i64::from(h * 3600 + min * 60 + s) - KST_OFFSET_SECS
}

// Howard Hinnant's days_from_civil: days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2024-01-01 15:15 KST = 2024-01-01 06:15 UTC
    const T1515: i64 = 1_704_089_700;

    fn m(ts: i64, author: &str, text: &str) -> KakaoMessage {
        KakaoMessage {
            ts,
            author: author.into(),
            text: text.into(),
        }
    }

    #[test]
    fn android_export() {
        let raw = "\u{feff}요구사항방 님과 카카오톡 대화\n저장한 날짜 : 2024년 1월 2일 오전 9:00\n\n\
                   2024년 1월 1일 월요일\n\
                   2024년 1월 1일 오후 3:15, 홍길동 : 로그인 화면 먼저\n둘째 줄\n\n\
                   2024년 1월 1일 오후 3:16, 김철수님이 들어왔습니다.\n\
                   2024년 1월 1일 오전 12:05, 김철수 : a : b\n";
        assert_eq!(
            parse_kakao(raw),
            vec![
                m(T1515, "홍길동", "로그인 화면 먼저\n둘째 줄"),
                m(T1515 - 15 * 3600 - 600, "김철수", "a : b"),
            ]
        );
    }

    #[test]
    fn ios_export() {
        let raw = "2024. 1. 1. 오후 3:15, 홍길동 : 안녕\n2024. 1. 1. 오후 12:00, 김철수 : 점심\n";
        assert_eq!(
            parse_kakao(raw),
            vec![
                m(T1515, "홍길동", "안녕"),
                m(T1515 - 3 * 3600 - 900, "김철수", "점심")
            ]
        );
    }

    #[test]
    fn windows_pc_export() {
        let raw = "요구사항방 님과 카카오톡 대화\r\n저장한 날짜 : 2024-01-02 09:00:00\r\n\r\n\
                   --------------- 2024년 1월 1일 월요일 ---------------\r\n\
                   [홍길동] [오후 3:15] 안녕\r\n다음 줄\r\n\
                   --------------- 2024년 1월 2일 화요일 ---------------\r\n\
                   [김철수] [오후 3:15] 다음날\r\n";
        assert_eq!(
            parse_kakao(raw),
            vec![
                m(T1515, "홍길동", "안녕\n다음 줄"),
                m(T1515 + 86_400, "김철수", "다음날")
            ]
        );
    }

    #[test]
    fn mac_csv_export() {
        let raw = "Date,User,Message\n2024-01-01 15:15:00,\"홍길동\",\"쉼표, \"\"따옴표\"\"\n줄바꿈\"\n\
                   2024-01-01 15:16:00,김철수,짧게\n";
        assert_eq!(
            parse_kakao(raw),
            vec![
                m(T1515, "홍길동", "쉼표, \"따옴표\"\n줄바꿈"),
                m(T1515 + 60, "김철수", "짧게")
            ]
        );
    }

    #[test]
    fn unknown_text_yields_nothing() {
        assert!(parse_kakao("그냥 메모\n여러 줄").is_empty());
        assert!(parse_kakao("").is_empty());
    }

    #[test]
    fn epoch_math() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
    }
}
