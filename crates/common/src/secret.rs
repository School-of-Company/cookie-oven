//! Secret detection for collected text: decides that a text must not be stored at all,
//! because it holds keys or passwords that `mask_sensitive` does not cover.

/// Why a text looks like it holds secrets, if it does. Masking does not cover keys or
/// passwords, so such a text is not stored at all.
pub fn secret_body(text: &str) -> Option<&'static str> {
    for line in text.lines() {
        // Before list markers are stripped: the marker is made of dashes too.
        if has_key_header(line) {
            return Some("private key");
        }
        let l = line.trim().trim_start_matches(['-', '*', ' ']);
        if is_env_assignment(l) {
            return Some("KEY=value line");
        }
        // Mid-line, e.g. `fix: SECRET_KEY=abc 제거`: only names that say what they hold.
        if l.split_whitespace().any(is_sensitive_assignment) {
            return Some("secret assignment");
        }
        for word in l.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-')) {
            if is_aws_key_id(word) {
                return Some("AWS access key");
            }
            if (word.starts_with("ghp_") || word.starts_with("github_pat_")) && word.len() >= 30 {
                return Some("GitHub token");
            }
            if word.starts_with("sk-") && word.len() >= 30 {
                return Some("API secret key");
            }
            if word.starts_with("ntn_") && word.len() >= 40 {
                return Some("Notion token");
            }
        }
    }
    None
}

/// A real PEM header such as `-----BEGIN RSA PRIVATE KEY-----`: only capitals and spaces
/// between the dashes, so prose like `-----BEGIN...PRIVATE KEY-----` does not count.
fn has_key_header(line: &str) -> bool {
    line.match_indices("-----BEGIN ").any(|(i, m)| {
        let rest = &line[i + m.len()..];
        rest.split_once("-----").is_some_and(|(label, _)| {
            label.ends_with("KEY") && label.chars().all(|c| c.is_ascii_uppercase() || c == ' ')
        })
    })
}

/// Example values in docs: `KEY=value`, `TOKEN=...`, `<token>`, `$TOKEN`, `{token}`.
fn is_placeholder(value: &str) -> bool {
    let v = value.trim().trim_matches(['"', '\'', '`']);
    matches!(
        v.to_lowercase().as_str(),
        "value" | "values" | "..." | "…" | "xxx"
    ) || v.starts_with(['<', '$', '{'])
}

fn is_aws_key_id(word: &str) -> bool {
    word.len() == 20
        && word.starts_with("AKIA")
        && word[4..]
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

const SENSITIVE_NAMES: &[&str] = &[
    "KEY",
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "PWD",
    "CREDENTIAL",
    "PRIVATE",
    "AUTH",
];

/// One word like `SECRET_KEY=abc`: an upper-case name that mentions a secret, `=`, a value.
fn is_sensitive_assignment(word: &str) -> bool {
    let word = word.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | '.'));
    let Some((name, value)) = word.split_once('=') else {
        return false;
    };
    let value = value.trim_matches(['"', '\'', '`']);
    name.len() >= 3
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && SENSITIVE_NAMES.iter().any(|s| name.contains(s))
        && !value.is_empty()
        && !is_placeholder(value)
}

/// `DB_PASSWORD=abc`, `export API_KEY = "x"`: an upper-case name, `=`, and a value.
fn is_env_assignment(line: &str) -> bool {
    let line = line.strip_prefix("export ").unwrap_or(line);
    let Some((name, value)) = line.split_once('=') else {
        return false;
    };
    let name = name.trim();
    name.len() >= 3
        && name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !value.trim().is_empty()
        && !is_placeholder(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_bodies_are_caught() {
        let aws = format!("키: {}{} 입니다", "AKIA", "IOSFODNN7EXAMPLE");
        assert!(secret_body("DB_PASSWORD=hunter2").is_some());
        assert!(secret_body("- export API_KEY = \"x\"").is_some());
        assert!(secret_body(&aws).is_some());
        assert!(secret_body("-----BEGIN RSA PRIVATE KEY-----").is_some());
        assert!(secret_body(&format!("토큰 ghp_{}", "a".repeat(36))).is_some());
        assert!(secret_body("회의 결과: 1차 = 프론트 UI 변경").is_none());
        assert!(secret_body("a=b 는 소문자라 아님\nURL=").is_none());
        assert!(secret_body("fix: SECRET_KEY=abc 제거").is_some());
        assert!(secret_body("환경변수 `API_TOKEN=\"x1\"` 추가").is_some());
        assert!(secret_body("fix: PAGE_SIZE=20 로 변경").is_none());
        // Docs that describe secret patterns are not secrets.
        assert!(secret_body("- 본문에 `KEY=value` 형태의 줄이 있으면 저장하지 않음").is_none());
        assert!(secret_body("TOKEN=<발급받은 토큰>").is_none());
        assert!(secret_body("PEM 패턴(`-----BEGIN...PRIVATE KEY-----`)이 grep 옵션으로").is_none());
        assert!(secret_body("-----BEGIN OPENSSH PRIVATE KEY-----").is_some());
    }
}
