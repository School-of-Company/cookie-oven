//! Hub token expiry (#33). Hub does not let a PAT read its own expiry (the token list takes a
//! login session only), so the dates come from env: `HUB_READ_TOKEN_EXPIRES`,
//! `HUB_WRITE_TOKEN_EXPIRES` (`YYYY-MM-DD`, as shown when the token was issued).
//! Renewal steps: `docs/hub-token.md`.

use common::time::parse_time;
use hub_client::HubError;

/// Warn this many days before a token expires.
pub const WARN_DAYS: i64 = 14;
const DAY: i64 = 86_400;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenExpiry {
    pub name: &'static str,
    /// Unix seconds (KST midnight of the date); None when the date is not set or unreadable.
    pub at: Option<i64>,
}

/// One entry per configured token. Bad dates are logged by key name.
pub fn from_env() -> Vec<TokenExpiry> {
    let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    [("READ", "HUB_READ_TOKEN"), ("WRITE", "HUB_WRITE_TOKEN")]
        .into_iter()
        .filter(|(_, key)| get(key).is_some())
        .map(|(name, key)| {
            let date_key = format!("{key}_EXPIRES");
            let at = get(&date_key).and_then(|v| {
                let t = parse_time(v.trim());
                if t.is_none() {
                    tracing::warn!(key = date_key, "not a YYYY-MM-DD date; expiry unknown");
                }
                t
            });
            TokenExpiry { name, at }
        })
        .collect()
}

/// Whole days from `now` until `at`, rounded up (0 = expires today or already did).
fn days_left(at: i64, now: i64) -> i64 {
    (at - now + DAY - 1).div_euclid(DAY)
}

/// Alerts for tokens within `WARN_DAYS` of expiry or past it.
pub fn alerts(tokens: &[TokenExpiry], now: i64) -> Vec<String> {
    tokens
        .iter()
        .filter_map(|t| {
            let at = t.at?;
            let left = days_left(at, now);
            (left <= WARN_DAYS).then(|| {
                if at <= now {
                    format!(
                        "⚠️ Hub {} 토큰이 만료됐어요 (<t:{at}:D>). 새로 발급해 주세요. 절차: `docs/hub-token.md`",
                        t.name
                    )
                } else {
                    format!(
                        "⚠️ Hub {} 토큰이 {left}일 뒤 만료돼요 (<t:{at}:D>). 새로 발급해 주세요. 절차: `docs/hub-token.md`",
                        t.name
                    )
                }
            })
        })
        .collect()
}

/// Lines for `/읽기 점검`.
pub fn status_lines(tokens: &[TokenExpiry], now: i64) -> Vec<String> {
    tokens
        .iter()
        .map(|t| match t.at {
            None => format!(
                "Hub {} 토큰 만료일: 모름 (`HUB_{}_TOKEN_EXPIRES` 미설정)",
                t.name, t.name
            ),
            Some(at) if at <= now => format!("Hub {} 토큰: 만료됨 (<t:{at}:D>)", t.name),
            Some(at) => format!(
                "Hub {} 토큰 만료: <t:{at}:D> ({}일 남음)",
                t.name,
                days_left(at, now)
            ),
        })
        .collect()
}

/// What to tell people when Hub refused the token itself.
pub fn auth_hint(e: &HubError) -> Option<&'static str> {
    match e {
        HubError::ExpiredToken => {
            Some("Hub 토큰이 만료됐어요. 새로 발급해 주세요 (`docs/hub-token.md`).")
        }
        HubError::InvalidToken => Some(
            "Hub가 토큰을 받지 않아요. 폐기됐거나 계정 권한이 바뀌었을 수 있어요 (`docs/hub-token.md`).",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(name: &'static str, at: Option<i64>) -> TokenExpiry {
        TokenExpiry { name, at }
    }

    #[test]
    fn alerts_only_inside_the_window() {
        let now = 1_000 * DAY;
        let list = [
            t("READ", Some(now + 30 * DAY)),
            t("WRITE", Some(now + 14 * DAY)),
            t("X", Some(now - 1)),
            t("Y", None),
        ];
        let a = alerts(&list, now);
        assert_eq!(a.len(), 2);
        assert!(a[0].contains("WRITE 토큰이 14일 뒤"));
        assert!(a[1].contains("X 토큰이 만료됐어요"));
    }

    #[test]
    fn days_round_up() {
        assert_eq!(days_left(DAY + 1, 0), 2);
        assert_eq!(days_left(DAY, 0), 1);
        assert_eq!(days_left(0, 5), 0);
    }

    #[test]
    fn status() {
        let lines = status_lines(&[t("READ", None), t("WRITE", Some(10 * DAY))], 0);
        assert!(lines[0].contains("HUB_READ_TOKEN_EXPIRES"));
        assert!(lines[1].contains("10일 남음"));
        assert!(auth_hint(&HubError::ExpiredToken).is_some());
    }
}
