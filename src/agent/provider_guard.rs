//! Provider circuit breaker: stop talking to Agy once the account says no.
//!
//! When the model call behind a session fails with "quota reached", "too many
//! requests" or an account-level refusal, every further prompt fails the same
//! way. Retrying only piles up requests against an account that is already
//! flagged, so the first such error trips a process-wide halt:
//!
//! * new sessions refuse to spawn and live ones refuse new prompts,
//! * the flush loop drops incoming batches instead of queueing them,
//! * warm-pool, canary, quota scrape and image jobs stand down.
//!
//! The halt is written to a small JSON file next to the database so a restart
//! does not resume the hammering. Quota and rate-limit halts lift themselves
//! once their reset time passes; account halts last until someone deletes the
//! file (or calls [`clear`]) after checking the account by hand.

use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};

/// How long a rate-limit halt lasts when the error names no reset time.
pub const RATE_LIMIT_COOLDOWN_SECS: i64 = 30 * 60;
/// How long a quota halt lasts when the error names no reset time.
pub const QUOTA_FALLBACK_SECS: i64 = 6 * 60 * 60;
/// Slack added after a stated reset time before trying again.
pub const RESET_MARGIN_SECS: i64 = 5 * 60;
/// Longest reason kept in the state file and logs.
const REASON_MAX_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HaltKind {
    /// Usage quota used up; lifts at the reset time.
    Quota,
    /// Too many requests; lifts after a cooldown.
    RateLimit,
    /// Login lost, permission denied or account restricted; manual only.
    Account,
}

impl HaltKind {
    pub fn as_str(self) -> &'static str {
        match self {
            HaltKind::Quota => "quota",
            HaltKind::RateLimit => "rate_limit",
            HaltKind::Account => "account",
        }
    }

    fn label(self) -> &'static str {
        match self {
            HaltKind::Quota => "额度已用完",
            HaltKind::RateLimit => "请求过于频繁",
            HaltKind::Account => "账号受限或登录失效",
        }
    }

    fn severity(self) -> u8 {
        match self {
            HaltKind::RateLimit => 0,
            HaltKind::Quota => 1,
            HaltKind::Account => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaltState {
    pub kind: HaltKind,
    /// The upstream error text, trimmed.
    pub reason: String,
    pub tripped_at: i64,
    /// Unix time the halt lifts by itself; `None` means manual only.
    pub until: Option<i64>,
}

impl HaltState {
    /// One line for logs and the health page.
    pub fn describe(&self) -> String {
        match self.until {
            Some(until) => {
                let when = chrono::DateTime::from_timestamp(until, 0)
                    .map(|t| {
                        t.with_timezone(&chrono::Local)
                            .format("%m-%d %H:%M")
                            .to_string()
                    })
                    .unwrap_or_else(|| until.to_string());
                format!(
                    "{}，已暂停所有 agy 请求，预计 {when} 自动恢复",
                    self.kind.label()
                )
            }
            None => format!(
                "{}，已暂停所有 agy 请求，需人工确认后解除",
                self.kind.label()
            ),
        }
    }
}

/// Classify one upstream error text. `None` for anything that is not an
/// account-side refusal (network blips, content filters, tool errors).
pub fn classify(text: &str, now: i64) -> Option<HaltState> {
    let lower = text.to_ascii_lowercase();
    let has = |needle: &str| lower.contains(needle);

    let kind = if has("permission_denied")
        || has("code 403")
        || has("403 forbidden")
        || has("unauthenticated")
        || has("code 401")
        || has("401 unauthorized")
        || has("suspended")
        || has("account is disabled")
        || has("account has been disabled")
        || has("not eligible")
        || has("not logged into antigravity")
    {
        HaltKind::Account
    } else if has("quota reached")
        || has("quota exceeded")
        || has("quota_exhausted")
        || has("exhausted your capacity")
        || has("upgrade your subscription")
        || (has("resource_exhausted") && has("quota"))
    {
        HaltKind::Quota
    } else if has("code 429")
        || has("429 too many requests")
        || has("too many requests")
        || has("rate limit")
        || has("rate_limit")
        || has("resource_exhausted")
    {
        HaltKind::RateLimit
    } else {
        return None;
    };

    let until = match kind {
        HaltKind::Account => None,
        HaltKind::Quota => Some(
            parse_resets_in(&lower)
                .map(|secs| now + secs + RESET_MARGIN_SECS)
                .unwrap_or(now + QUOTA_FALLBACK_SECS),
        ),
        HaltKind::RateLimit => Some(
            parse_resets_in(&lower)
                .map(|secs| now + secs + RESET_MARGIN_SECS)
                .unwrap_or(now + RATE_LIMIT_COOLDOWN_SECS),
        ),
    };
    Some(HaltState {
        kind,
        reason: trim_reason(text),
        tripped_at: now,
        until,
    })
}

/// Seconds in "resets in 155h47m43s" (also `2d3h`, `45m`, `30s`).
fn parse_resets_in(lower: &str) -> Option<i64> {
    let start = lower.find("resets in ")? + "resets in ".len();
    let mut total: i64 = 0;
    let mut number: Option<i64> = None;
    let mut seen_unit = false;
    for ch in lower[start..].chars() {
        if let Some(digit) = ch.to_digit(10) {
            number = Some(number.unwrap_or(0).saturating_mul(10) + i64::from(digit));
            continue;
        }
        let unit = match ch {
            'd' => 86_400,
            'h' => 3_600,
            'm' => 60,
            's' => 1,
            _ => break,
        };
        let Some(n) = number.take() else { break };
        total = total.saturating_add(n.saturating_mul(unit));
        seen_unit = true;
    }
    seen_unit.then_some(total)
}

fn trim_reason(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    line.chars().take(REASON_MAX_CHARS).collect()
}

#[derive(Debug, Default)]
struct Guard {
    path: Option<PathBuf>,
    state: Option<HaltState>,
}

// One guard per process. Under test it is per thread instead, so the state
// test below cannot halt sessions that other tests spawn in parallel.
#[cfg(not(test))]
static GUARD: LazyLock<Mutex<Guard>> = LazyLock::new(|| Mutex::new(Guard::default()));

#[cfg(not(test))]
fn with_guard<R>(f: impl FnOnce(&mut Guard) -> R) -> R {
    let mut g = GUARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut g)
}

#[cfg(test)]
thread_local! {
    static GUARD: std::cell::RefCell<Guard> = std::cell::RefCell::new(Guard::default());
}

#[cfg(test)]
fn with_guard<R>(f: impl FnOnce(&mut Guard) -> R) -> R {
    GUARD.with(|g| f(&mut g.borrow_mut()))
}

/// Bind the state file and load a halt left by a previous run.
pub fn init(path: &Path) {
    let loaded = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<HaltState>(&text).ok());
    with_guard(|g| {
        g.path = Some(path.to_path_buf());
        g.state = loaded;
        if let Some(state) = &g.state {
            tracing::warn!(
                kind = state.kind.as_str(),
                "agy 暂停状态沿用: {}",
                state.describe()
            );
        }
    });
}

/// The active halt, if any. An expired halt is cleared here.
pub fn halted(now: i64) -> Option<HaltState> {
    with_guard(|g| {
        let expired =
            matches!(&g.state, Some(HaltState { until: Some(until), .. }) if *until <= now);
        if expired {
            g.state = None;
            if let Some(path) = &g.path {
                let _ = std::fs::remove_file(path);
            }
            tracing::info!("agy 暂停已到期，恢复请求");
        }
        g.state.clone()
    })
}

/// Whether Agy may be called right now.
pub fn allowed(now: i64) -> bool {
    halted(now).is_none()
}

/// Record a halt. A milder or shorter halt never replaces a stronger one.
pub fn trip(state: HaltState) {
    with_guard(|g| {
        let replace = match &g.state {
            None => true,
            Some(cur) => {
                state.kind.severity() > cur.kind.severity()
                    || (state.kind == cur.kind
                        && cur.until.is_some()
                        && state
                            .until
                            .is_none_or(|u| u > cur.until.unwrap_or(i64::MAX)))
            }
        };
        if !replace {
            return;
        }
        tracing::warn!(
            kind = state.kind.as_str(),
            reason = %state.reason,
            "{}",
            state.describe()
        );
        if let Some(path) = &g.path
            && let Ok(text) = serde_json::to_string_pretty(&state)
        {
            let _ = std::fs::write(path, text);
        }
        g.state = Some(state);
    });
}

/// Classify each text and trip on the first account-side refusal.
pub fn observe<'a>(texts: impl IntoIterator<Item = &'a str>, now: i64) -> Option<HaltState> {
    let found = texts.into_iter().find_map(|text| classify(text, now))?;
    trip(found.clone());
    Some(found)
}

/// Lift the halt by hand (after the account has been checked).
pub fn clear() {
    with_guard(|g| {
        g.state = None;
        if let Some(path) = &g.path {
            let _ = std::fs::remove_file(path);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUOTA_429: &str = "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 155h47m43s.\nRESOURCE_EXHAUSTED (code 429): Individual quota reached.";

    #[test]
    fn the_real_quota_error_halts_until_its_reset_time() {
        let state = classify(QUOTA_429, 1_000).expect("quota error must trip");
        assert_eq!(state.kind, HaltKind::Quota);
        let secs = 155 * 3600 + 47 * 60 + 43;
        assert_eq!(state.until, Some(1_000 + secs + RESET_MARGIN_SECS));
        assert!(state.reason.starts_with("Individual quota reached"));
    }

    #[test]
    fn a_bare_rate_limit_cools_down_for_half_an_hour() {
        let state = classify("HTTP 429 Too Many Requests", 50).expect("rate limit trips");
        assert_eq!(state.kind, HaltKind::RateLimit);
        assert_eq!(state.until, Some(50 + RATE_LIMIT_COOLDOWN_SECS));
    }

    #[test]
    fn account_refusals_need_a_human() {
        for text in [
            "PERMISSION_DENIED (code 403): The caller does not have permission",
            "Your account has been suspended",
            "UNAUTHENTICATED (code 401): Request had invalid authentication credentials",
        ] {
            let state = classify(text, 0).unwrap_or_else(|| panic!("{text} must trip"));
            assert_eq!(state.kind, HaltKind::Account, "{text}");
            assert_eq!(state.until, None, "{text}");
        }
    }

    #[test]
    fn ordinary_failures_do_not_halt() {
        for text in [
            "",
            "tool call failed: file not found",
            "context deadline exceeded",
            "connection reset by peer",
            "The prompt was blocked due to safety",
        ] {
            assert!(classify(text, 0).is_none(), "{text:?} must not trip");
        }
    }

    #[test]
    fn reset_durations_parse_in_any_unit_mix() {
        assert_eq!(
            parse_resets_in("resets in 2d3h."),
            Some(2 * 86_400 + 3 * 3600)
        );
        assert_eq!(parse_resets_in("resets in 45m"), Some(45 * 60));
        assert_eq!(parse_resets_in("resets in soon"), None);
        assert_eq!(parse_resets_in("no reset here"), None);
    }

    // The guard is process-wide, so the state machine is checked in one test.
    #[test]
    fn halts_persist_expire_and_never_downgrade() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("provider-halt.json");
        init(&path);
        clear();
        assert!(allowed(0));

        trip(classify(QUOTA_429, 100).unwrap());
        assert!(!allowed(101));
        assert!(path.exists(), "a halt must survive a restart");

        // A rate limit does not shorten a quota halt.
        trip(classify("429 Too Many Requests", 102).unwrap());
        assert_eq!(halted(103).unwrap().kind, HaltKind::Quota);

        // A fresh process picks the halt back up from disk.
        init(&path);
        assert_eq!(halted(104).unwrap().kind, HaltKind::Quota);

        // An account refusal outranks it and never expires.
        trip(classify("PERMISSION_DENIED (code 403)", 105).unwrap());
        assert_eq!(halted(i64::MAX - 1).unwrap().kind, HaltKind::Account);

        clear();
        assert!(allowed(106));
        assert!(!path.exists());

        // A timed halt lifts itself and removes the file.
        trip(classify("429 Too Many Requests", 200).unwrap());
        assert!(!allowed(201));
        assert!(allowed(200 + RATE_LIMIT_COOLDOWN_SECS));
        assert!(!path.exists());
    }
}
