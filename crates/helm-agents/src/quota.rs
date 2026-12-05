//! Account quota readings (`docs/specs/M5-accounts.md` §3.4): the request
//! each agent's usage endpoint takes, read from the account's own
//! credential file, and how its reply reads. Shapes mirror Antumi's
//! `codex-usage.ts` and `claude-usage.ts`.

use std::path::Path;

use helm_protocol::model::QuotaWindow;
use serde_json::Value;

use crate::AccountHome;

/// The endpoint behind Codex's `/status`; only ChatGPT sign-ins have it.
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
/// The endpoint behind Claude Code's `/usage`; OAuth sign-ins only.
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// Claude's windows, by their keys in the reply.
const CLAUDE_WINDOWS: [&str; 4] = [
    "five_hour",
    "seven_day",
    "seven_day_opus",
    "seven_day_sonnet",
];
/// Codex's window lengths in seconds, and the kinds they are named.
const CODEX_KINDS: [(i64, &str); 2] =
    [(18_000, "five_hour"), (604_800, "seven_day")];
/// Older Codex builds report window lengths a minute off.
const CODEX_TOLERANCE_SECONDS: i64 = 60;
/// Below this a timestamp counts as seconds, above as milliseconds.
const SECONDS_LIMIT: f64 = 10_000_000_000.0;

/// A GET to an agent's usage endpoint. Its headers carry the account's
/// token, so it deliberately has no `Debug` and is never logged.
pub struct QuotaRequest {
    pub url: &'static str,
    pub headers: Vec<(&'static str, String)>,
}

impl QuotaRequest {
    /// Codex's request for the account in `home`: `auth.json`'s
    /// `tokens.access_token`, and its `tokens.account_id` when present;
    /// `None` without a ChatGPT sign-in (an API key has no quota).
    pub fn codex(home: &Path) -> Option<Self> {
        let auth = AccountHome::json(home, "auth.json")?;
        let Some(token) = auth
            .pointer("/tokens/access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
        else {
            tracing::debug!("no Codex access token in {}", home.display());
            return None;
        };
        // Sent as the Codex client, the one this endpoint serves.
        let mut headers = vec![
            ("Authorization", format!("Bearer {token}")),
            ("User-Agent", "codex-cli".to_owned()),
            ("OpenAI-Beta", "codex-1".to_owned()),
            ("originator", "Codex Desktop".to_owned()),
        ];
        if let Some(account) =
            auth.pointer("/tokens/account_id").and_then(Value::as_str)
        {
            headers.push(("ChatGPT-Account-Id", account.to_owned()));
        }
        Some(Self {
            url: CODEX_USAGE_URL,
            headers,
        })
    }

    /// Claude's request for the account in `home`: `.credentials.json`'s
    /// `claudeAiOauth.accessToken`; `None` without an OAuth sign-in.
    pub fn claude(home: &Path) -> Option<Self> {
        let credentials = AccountHome::json(home, ".credentials.json")?;
        let Some(token) = credentials
            .pointer("/claudeAiOauth/accessToken")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
        else {
            tracing::debug!("no Claude access token in {}", home.display());
            return None;
        };
        Some(Self {
            url: CLAUDE_USAGE_URL,
            headers: vec![
                ("Authorization", format!("Bearer {token}")),
                ("anthropic-beta", "oauth-2025-04-20".to_owned()),
                // shortcut: a fixed CLI version, where Antumi asks the
                // installed `claude --version`; ask it if resets go missing.
                ("User-Agent", "claude-cli/2.1.0 (external, cli)".to_owned()),
            ],
        })
    }
}

/// Codex's windows: `rate_limit.primary_window` (normally five hours) and
/// `secondary_window` (normally a week), also accepted at the top level.
/// A window's length names it when it is a known one.
pub fn codex_windows(body: &Value) -> Vec<QuotaWindow> {
    let limits = body.get("rate_limit").unwrap_or(body);
    [
        ("primary_window", "five_hour"),
        ("secondary_window", "seven_day"),
    ]
    .into_iter()
    .filter_map(|(key, fallback)| {
        let window = limits.get(key)?;
        let length = window.get("limit_window_seconds").and_then(Value::as_i64);
        let kind = CODEX_KINDS
            .iter()
            .find(|(seconds, _)| {
                length.is_some_and(|length| {
                    (length - seconds).abs() <= CODEX_TOLERANCE_SECONDS
                })
            })
            .map_or(fallback, |(_, kind)| kind);
        Some(QuotaWindow {
            kind: kind.to_owned(),
            used_percent: window
                .get("used_percent")?
                .as_f64()?
                .clamp(0.0, 100.0),
            resets_at: window.get("reset_at").and_then(reset_ms),
        })
    })
    .collect()
}

/// Claude's windows: `five_hour`, `seven_day` and the per-model weekly
/// ones, each with `utilization` (already 0–100) and `resets_at`.
pub fn claude_windows(body: &Value) -> Vec<QuotaWindow> {
    CLAUDE_WINDOWS
        .into_iter()
        .filter_map(|kind| {
            let window = body.get(kind)?;
            Some(QuotaWindow {
                kind: kind.to_owned(),
                used_percent: window
                    .get("utilization")?
                    .as_f64()?
                    .clamp(0.0, 100.0),
                resets_at: window.get("resets_at").and_then(reset_ms),
            })
        })
        .collect()
}

/// A turn refused because the account's quota is used up (§3.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageLimit {
    /// When the agent says the quota comes back, in Unix milliseconds.
    pub resets_at: Option<i64>,
}

impl UsageLimit {
    /// Codex's: `data.codexErrorInfo` is `usageLimitExceeded`, as text or
    /// as the key of an object; Codex names no reset time here.
    pub fn codex(data: &Value) -> Option<Self> {
        const KIND: &str = "usageLimitExceeded";
        let info = data.get("codexErrorInfo")?;
        let limited = info.as_str() == Some(KIND) || info.get(KIND).is_some();
        limited.then_some(Self { resets_at: None })
    }

    /// Claude's: `data.errorKind` is `rate_limit`, with the reset time in
    /// `data.rateLimit.resetsAt`.
    pub fn claude(data: &Value) -> Option<Self> {
        (data.get("errorKind").and_then(Value::as_str) == Some("rate_limit"))
            .then(|| Self {
                resets_at: data
                    .pointer("/rateLimit/resetsAt")
                    .and_then(reset_ms),
            })
    }
}

/// A reset time in Unix milliseconds from seconds or milliseconds, as a
/// number or numeric text, or from an ISO 8601 time.
pub fn reset_ms(value: &Value) -> Option<i64> {
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => match text.trim().parse::<f64>() {
            Ok(number) => Some(number),
            Err(_) => return iso8601_ms(text),
        },
        _ => None,
    }?;
    if !number.is_finite() || number <= 0.0 {
        return None;
    }
    Some(if number < SECONDS_LIMIT {
        (number * 1000.0) as i64
    } else {
        number as i64
    })
}

/// Parses `YYYY-MM-DDTHH:MM:SS[.fff][Z|±HH:MM]` into Unix milliseconds;
/// a time without an offset is taken as UTC.
fn iso8601_ms(text: &str) -> Option<i64> {
    let (date, time) = text.trim().split_once(['T', 't', ' '])?;
    let mut date = date.splitn(3, '-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    // The offset follows the clock: `Z`, or a sign and hours[:minutes].
    let (clock, offset_seconds) = if let Some(clock) =
        time.strip_suffix(['Z', 'z'])
    {
        (clock, 0)
    } else if let Some(at) = time.rfind(['+', '-']) {
        let (clock, offset) = time.split_at(at);
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        let digits: String =
            offset.chars().filter(char::is_ascii_digit).collect();
        let hours = digits.get(0..2)?.parse::<i64>().ok()?;
        let minutes = digits.get(2..4).unwrap_or("0").parse::<i64>().ok()?;
        (clock, sign * (hours * 3600 + minutes * 60))
    } else {
        (time, 0)
    };
    let (whole, fraction) = clock.split_once('.').unwrap_or((clock, ""));
    let mut parts = whole.splitn(3, ':').map(|part| part.parse::<i64>().ok());
    let (hour, minute) = (parts.next()??, parts.next()??);
    let second = parts.next().unwrap_or(Some(0))?;
    // Milliseconds are the fraction's first three digits.
    let millis: String = fraction
        .chars()
        .take_while(char::is_ascii_digit)
        .chain(std::iter::repeat('0'))
        .take(3)
        .collect();
    let millis = millis.parse::<i64>().ok()?;
    let valid = (1..=12).contains(&month)
        && (1..=31).contains(&day)
        && (0..24).contains(&hour)
        && (0..60).contains(&minute)
        && (0..=60).contains(&second);
    if !valid {
        return None;
    }
    // Days since 1970-01-01 (Howard Hinnant's days_from_civil).
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era =
        year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds =
        days * 86_400 + hour * 3600 + minute * 60 + second - offset_seconds;
    Some(seconds * 1000 + millis)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn codex_usage_limit_is_read_from_its_error_info() {
        let limited =
            serde_json::json!({"codexErrorInfo": "usageLimitExceeded"});
        assert_eq!(
            UsageLimit::codex(&limited),
            Some(UsageLimit { resets_at: None })
        );
        let keyed =
            serde_json::json!({"codexErrorInfo": {"usageLimitExceeded": {}}});
        assert!(UsageLimit::codex(&keyed).is_some());
        let other =
            serde_json::json!({"codexErrorInfo": "contextWindowExceeded"});
        assert_eq!(UsageLimit::codex(&other), None);
        assert_eq!(UsageLimit::codex(&serde_json::json!({})), None);
    }

    /// A fresh, empty temporary account directory named after the test.
    fn home(name: &str) -> PathBuf {
        let home = std::env::temp_dir()
            .join(format!("helm-quota-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    #[test]
    fn codex_request_carries_the_accounts_token_and_id() {
        let home = home("codex-request");
        assert!(QuotaRequest::codex(&home).is_none(), "no auth.json");
        std::fs::write(
            home.join("auth.json"),
            r#"{"OPENAI_API_KEY":"sk-test","tokens":null}"#,
        )
        .unwrap();
        assert!(QuotaRequest::codex(&home).is_none(), "an API key has none");
        std::fs::write(
            home.join("auth.json"),
            r#"{"tokens":{"access_token":"test-token","account_id":"acct-1"}}"#,
        )
        .unwrap();
        let request = QuotaRequest::codex(&home).unwrap();
        assert_eq!(request.url, "https://chatgpt.com/backend-api/wham/usage");
        let header = |name| {
            request
                .headers
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(header("Authorization"), Some("Bearer test-token"));
        assert_eq!(header("ChatGPT-Account-Id"), Some("acct-1"));
        std::fs::write(
            home.join("auth.json"),
            r#"{"tokens":{"access_token":"test-token"}}"#,
        )
        .unwrap();
        assert!(
            QuotaRequest::codex(&home)
                .unwrap()
                .headers
                .iter()
                .all(|(key, _)| *key != "ChatGPT-Account-Id")
        );
    }

    #[test]
    fn codex_windows_are_named_by_their_length() {
        // Shaped as Antumi's `UsageResponse`; the values are made up.
        let body = serde_json::json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 42.5,
                    "limit_window_seconds": 18_000,
                    "reset_at": 1_767_225_600
                },
                "secondary_window": {
                    "used_percent": 120,
                    "limit_window_seconds": 604_740,
                    "reset_at": null
                }
            }
        });
        assert_eq!(
            codex_windows(&body),
            [
                QuotaWindow {
                    kind: "five_hour".into(),
                    used_percent: 42.5,
                    resets_at: Some(1_767_225_600_000),
                },
                QuotaWindow {
                    kind: "seven_day".into(),
                    used_percent: 100.0,
                    resets_at: None,
                },
            ]
        );
        // Also at the top level; an unknown length keeps the slot's kind.
        let top = serde_json::json!({
            "secondary_window": {"used_percent": 3, "limit_window_seconds": 1}
        });
        assert_eq!(
            codex_windows(&top),
            [QuotaWindow {
                kind: "seven_day".into(),
                used_percent: 3.0,
                resets_at: None,
            }]
        );
        assert!(
            codex_windows(&serde_json::json!({"rate_limit": null})).is_empty()
        );
    }

    #[test]
    fn reset_times_read_seconds_and_milliseconds() {
        let at = Some(1_767_225_600_000);
        assert_eq!(reset_ms(&serde_json::json!(1_767_225_600)), at);
        assert_eq!(reset_ms(&serde_json::json!(1_767_225_600_000_i64)), at);
        assert_eq!(reset_ms(&serde_json::json!("1767225600")), at);
        assert_eq!(reset_ms(&serde_json::json!("not a time")), None);
        assert_eq!(reset_ms(&serde_json::json!(null)), None);
    }
}
