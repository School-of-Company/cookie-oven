//! Masks secrets and personal data in free text before it is stored or shown.

const MASK: &str = "[REDACTED]";

/// Replaces tokens, emails and phone numbers with `[REDACTED]`. Other text is kept as is.
pub fn mask_sensitive(text: &str) -> String {
    // Scan runs of candidate chars, so `토큰:xxx`, `` `xxx` `` and `token=xxx` are all caught.
    let mut out = String::with_capacity(text.len());
    let mut run_start = None;
    let mut prev = None;
    for (i, c) in text.char_indices() {
        // A single space between digits joins the run, so `010 1234 5678` is one candidate.
        let digit_gap = c == ' '
            && prev.is_some_and(|p: char| p.is_ascii_digit())
            && text[i + 1..].starts_with(|n: char| n.is_ascii_digit());
        prev = Some(c);
        match (is_candidate(c) || digit_gap, run_start) {
            (true, None) => run_start = Some(i),
            (true, Some(_)) => {}
            (false, start) => {
                if let Some(s) = start {
                    push_masked(&mut out, &text[s..i]);
                }
                run_start = None;
                out.push(c);
            }
        }
    }
    if let Some(s) = run_start {
        push_masked(&mut out, &text[s..]);
    }
    out
}

fn is_candidate(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@' | '%')
}

fn push_masked(out: &mut String, run: &str) {
    if run.contains(' ') && !is_phone(run.trim_matches('.')) {
        // Not a spaced phone number: check each word on its own.
        for (n, part) in run.split(' ').enumerate() {
            if n > 0 {
                out.push(' ');
            }
            push_masked(out, part);
        }
        return;
    }
    // A sentence-ending dot is not part of the value.
    let core = run.trim_matches('.');
    if !core.is_empty() && (is_token(core) || is_email(core) || is_phone(core)) {
        let lead = run.len() - run.trim_start_matches('.').len();
        out.push_str(&run[..lead]);
        out.push_str(MASK);
        out.push_str(&run[lead + core.len()..]);
    } else {
        out.push_str(run);
    }
}

// Discord-style token: three url-safe base64 parts joined by dots.
fn is_token(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 3
        && s.len() >= 50
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
}

fn is_email(s: &str) -> bool {
    match s.split_once('@') {
        Some((local, domain)) => {
            !local.is_empty()
                && !domain.contains('@')
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
        }
        None => false,
    }
}

// shortcut: Korean-style numbers only (leading 0 or +82); add other formats when sources need them.
fn is_phone(s: &str) -> bool {
    if !s
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | ' '))
    {
        return false;
    }
    let digits = s.chars().filter(char::is_ascii_digit).count();
    (s.starts_with('0') || s.starts_with("+82")) && (9..=12).contains(&digits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_email_phone_and_token() {
        let token = format!("{}.{}.{}", "A".repeat(26), "b".repeat(6), "c_-".repeat(13));
        let input = format!("메일 a.b@x.com, 전화 010-1234-5678\n토큰 {token}!");
        assert_eq!(
            mask_sensitive(&input),
            "메일 [REDACTED], 전화 [REDACTED]\n토큰 [REDACTED]!"
        );
    }

    #[test]
    fn keeps_ordinary_text_and_ids() {
        for s in [
            "쿠키 굽기 3.5.1 버전",
            "user 123456789012345678",
            "ts 1732924800",
            "@everyone",
            "a@b",
            "",
        ] {
            assert_eq!(mask_sensitive(s), s);
        }
    }

    #[test]
    fn masks_values_glued_to_korean_or_markup() {
        let token = format!("{}.{}.{}", "A".repeat(26), "b".repeat(6), "c".repeat(38));
        assert_eq!(mask_sensitive("연락처:010-1234-5678"), "연락처:[REDACTED]");
        assert_eq!(
            mask_sensitive("메일은a@b.co입니다"),
            "메일은[REDACTED]입니다"
        );
        assert_eq!(mask_sensitive(&format!("`{token}`")), "`[REDACTED]`");
        assert_eq!(
            mask_sensitive(&format!("?token={token}")),
            "?token=[REDACTED]"
        );
        assert_eq!(mask_sensitive("<a@b.co>"), "<[REDACTED]>");
    }

    #[test]
    fn masks_plain_and_international_phone() {
        assert_eq!(mask_sensitive("01012345678"), MASK);
        assert_eq!(mask_sensitive("+82-10-1234-5678"), MASK);
        assert_eq!(mask_sensitive("번호 010 1234 5678."), "번호 [REDACTED].");
        assert_eq!(mask_sensitive("+82 10 1234 5678"), MASK);
    }

    #[test]
    fn spaced_digits_do_not_hide_other_values() {
        let token = format!("{}.{}.{}", "A".repeat(26), "b".repeat(6), "c1".repeat(19));
        assert_eq!(mask_sensitive(&format!("{token} 1")), "[REDACTED] 1");
        assert_eq!(mask_sensitive("버전 1 2 3"), "버전 1 2 3");
    }
}
