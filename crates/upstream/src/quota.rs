//! The usage limits of a key as its provider reports them, in one shape for every
//! provider. Each provider has an API of its own; see `docs/providers.md`.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use slopfarm_types::ErrorBody;

use crate::stream::parse;
use crate::{Dialect, Error};

/// The usage limits of a key.
#[derive(Debug, Clone, Default)]
pub struct Quota {
    pub windows: Vec<Window>,
}

/// One usage limit of a key.
#[derive(Debug, Clone)]
pub struct Window {
    /// What it limits, such as `5 hours`, `week` or `free models per day`.
    pub name: String,
    /// How much of it is used, from 0 to 1.
    pub used: f64,
    /// What is used of what, where the provider counts more than a share, such as
    /// `12 of 50 requests`.
    pub detail: Option<String>,
    /// When it is whole again, if the provider says.
    pub resets_at: Option<SystemTime>,
    /// Whether the provider refuses the models it limits until it resets.
    pub exhausted: bool,
    limits: Models,
}

/// Which of the provider's models a window limits.
type Models = fn(&str) -> bool;

impl Window {
    /// Whether it limits a model of the provider.
    pub fn limits(&self, model: &str) -> bool {
        (self.limits)(model)
    }
}

/// The APIs that report the usage limits of a key.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Api {
    /// OpenCode Go's usage meters; Zen, paid as you go, has none.
    OpenCodeGo,
    /// The windows of a MiniMax plan.
    MiniMaxPlan,
    /// OpenRouter's key: its budget and its free-model requests.
    OpenRouterKey,
}

impl Api {
    /// The API of a provider at `base`, and its URL.
    pub(crate) fn of(dialect: Dialect, base: &str) -> Option<(Self, String)> {
        match dialect {
            Dialect::OpenCode => {
                let go = base.find("/inference/go/")? + "/inference/go".len();
                Some((Self::OpenCodeGo, format!("{}/v1/usage", &base[..go])))
            }
            Dialect::MiniMax => Some((Self::MiniMaxPlan, format!("{base}/token_plan/remains"))),
            Dialect::OpenRouter => Some((Self::OpenRouterKey, format!("{base}/key"))),
            _ => None,
        }
    }

    /// The limits in the API's answer.
    pub(crate) fn read(self, body: &[u8], now: SystemTime) -> Result<Quota, Error> {
        let windows = match self {
            Self::OpenCodeGo => {
                let GoUsage { usage } = parse(body)?;
                let window = |name: &str, meter: GoMeter| Window {
                    name: name.into(),
                    used: meter.percent / 100.0,
                    detail: None,
                    resets_at: rfc3339(&meter.resets_at),
                    exhausted: meter.status == "rate-limited",
                    limits: |_| true,
                };
                vec![
                    window("5 hours", usage.rolling),
                    window("week", usage.weekly),
                    window("month", usage.monthly),
                ]
            }
            Self::MiniMaxPlan => {
                let remains: Remains = parse(body)?;
                if remains.base_resp.status_code != 0 {
                    let message = remains.base_resp.status_msg;
                    return Err(Error::Reported(Box::new(ErrorBody::new("api_error", message))));
                }
                remains.model_remains.into_iter().flat_map(Group::windows).collect()
            }
            Self::OpenRouterKey => {
                let Key { data } = parse(body)?;
                let budget = data.effective_budget.map(|budget| Window {
                    name: match budget.reset_interval.as_deref() {
                        Some("daily") => "budget per day".into(),
                        Some("weekly") => "budget per week".into(),
                        Some("monthly") => "budget per month".into(),
                        _ => "budget".into(),
                    },
                    used: share(budget.spend_usd, budget.limit_usd),
                    detail: Some(format!("{:.2} of {:.2} USD", budget.spend_usd, budget.limit_usd)),
                    resets_at: budget.resets_at.as_deref().and_then(rfc3339),
                    exhausted: budget.remaining_usd <= 0.0,
                    limits: |model| !model.ends_with(":free"),
                });
                let free = data.free_model_daily_requests.map(|free| Window {
                    name: "free models per day".into(),
                    used: share(free.used as f64, free.limit as f64),
                    detail: Some(format!("{} of {} requests", free.used, free.limit)),
                    resets_at: next_utc_midnight(now),
                    exhausted: free.remaining <= 0,
                    limits: |model| model.ends_with(":free"),
                });
                budget.into_iter().chain(free).collect()
            }
        };
        Ok(Quota { windows })
    }
}

#[derive(Deserialize)]
struct GoUsage {
    usage: GoMeters,
}

#[derive(Deserialize)]
struct GoMeters {
    rolling: GoMeter,
    weekly: GoMeter,
    monthly: GoMeter,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoMeter {
    status: String,
    percent: f64,
    resets_at: String,
}

#[derive(Deserialize)]
struct Remains {
    #[serde(default)]
    model_remains: Vec<Group>,
    base_resp: BaseResp,
}

#[derive(Deserialize)]
struct BaseResp {
    status_code: i64,
    #[serde(default)]
    status_msg: String,
}

/// The windows of a group of MiniMax models; times in milliseconds since 1970, and a
/// status of 2 for a window that is used up.
#[derive(Deserialize)]
struct Group {
    model_name: String,
    end_time: u64,
    current_interval_remaining_percent: f64,
    current_interval_status: u8,
    weekly_end_time: u64,
    current_weekly_remaining_percent: f64,
    current_weekly_status: u8,
}

impl Group {
    /// Only the `general` group holds the text models; MiniMax-M4 counts toward its
    /// week alone.
    fn windows(self) -> [Window; 2] {
        let general = self.model_name == "general";
        let name = |window: &str| match general {
            true => window.to_owned(),
            false => format!("{}: {window}", self.model_name),
        };
        let window = |name: String, remaining: f64, status: u8, end: u64, limits: Models| Window {
            name,
            used: 1.0 - remaining / 100.0,
            detail: None,
            resets_at: Some(UNIX_EPOCH + Duration::from_millis(end)),
            exhausted: status == 2,
            limits,
        };
        let (five_hours, week): (Models, Models) = match general {
            true => (|model| !model.starts_with("MiniMax-M4"), |_| true),
            false => (|_| false, |_| false),
        };
        [
            window(
                name("5 hours"),
                self.current_interval_remaining_percent,
                self.current_interval_status,
                self.end_time,
                five_hours,
            ),
            window(
                name("week"),
                self.current_weekly_remaining_percent,
                self.current_weekly_status,
                self.weekly_end_time,
                week,
            ),
        ]
    }
}

#[derive(Deserialize)]
struct Key {
    data: KeyData,
}

#[derive(Deserialize)]
struct KeyData {
    effective_budget: Option<Budget>,
    free_model_daily_requests: Option<FreeRequests>,
}

#[derive(Deserialize)]
struct Budget {
    limit_usd: f64,
    spend_usd: f64,
    remaining_usd: f64,
    reset_interval: Option<String>,
    resets_at: Option<String>,
}

#[derive(Deserialize)]
struct FreeRequests {
    used: u64,
    limit: u64,
    remaining: i64,
}

/// `used` of `limit`, from 0 to 1; all of a limit of 0.
fn share(used: f64, limit: f64) -> f64 {
    if limit > 0.0 { (used / limit).min(1.0) } else { 1.0 }
}

fn rfc3339(text: &str) -> Option<SystemTime> {
    chrono::DateTime::parse_from_rfc3339(text).ok().map(SystemTime::from)
}

fn next_utc_midnight(now: SystemTime) -> Option<SystemTime> {
    const DAY: u64 = 86_400;
    let today = now.duration_since(UNIX_EPOCH).ok()?.as_secs() / DAY;
    Some(UNIX_EPOCH + Duration::from_secs((today + 1) * DAY))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(api: Api, body: serde_json::Value) -> Vec<Window> {
        let now = UNIX_EPOCH + Duration::from_secs(1_796_500_000);
        api.read(body.to_string().as_bytes(), now).unwrap().windows
    }

    #[test]
    fn each_provider_has_its_url() {
        let url = |dialect, base| Api::of(dialect, base).map(|(_, url)| url);
        assert_eq!(
            url(Dialect::OpenCode, "https://opencode.ai/inference/go/openai/v1").as_deref(),
            Some("https://opencode.ai/inference/go/v1/usage")
        );
        assert_eq!(
            url(Dialect::OpenCode, "https://opencode.ai/inference/openai/v1"),
            None,
            "Zen"
        );
        assert_eq!(
            url(Dialect::MiniMax, "https://api.minimax.io/v1").as_deref(),
            Some("https://api.minimax.io/v1/token_plan/remains")
        );
        assert_eq!(
            url(Dialect::OpenRouter, "https://openrouter.ai/api/v1").as_deref(),
            Some("https://openrouter.ai/api/v1/key")
        );
        assert_eq!(url(Dialect::OpenAi, "https://api.openai.com/v1"), None);
    }

    // Answers as seen live on 2026-12-05.

    #[test]
    fn opencode_go_reports_three_meters() {
        let meter = |status, percent, at| serde_json::json!({"status": status, "percent": percent, "resetsAt": at});
        let windows = read(
            Api::OpenCodeGo,
            serde_json::json!({"usage": {
                "rolling": meter("rate-limited", 100, "2026-12-05T17:42:33.000Z"),
                "weekly": meter("ok", 40, "2026-12-07T00:00:00.000Z"),
                "monthly": meter("ok", 20, "2027-01-05T12:10:16.000Z"),
            }}),
        );
        let seen: Vec<_> = windows.iter().map(|w| (w.name.as_str(), w.used, w.exhausted)).collect();
        assert_eq!(
            seen,
            [("5 hours", 1.0, true), ("week", 0.4, false), ("month", 0.2, false)]
        );
        assert_eq!(
            windows[1].resets_at,
            Some(UNIX_EPOCH + Duration::from_secs(1_796_601_600))
        );
        assert!(windows[0].limits("kimi-k3"));
    }

    #[test]
    fn minimax_reports_a_used_up_week() {
        let windows = read(
            Api::MiniMaxPlan,
            serde_json::json!({"model_remains": [{
                "model_name": "general", "start_time": 1_796_491_315_429_u64, "end_time": 1_796_509_315_429_u64,
                "current_interval_total_count": 0, "current_interval_usage_count": 0,
                "current_interval_status": 1, "current_interval_remaining_percent": 99,
                "weekly_start_time": 1_796_400_150_397_u64, "weekly_end_time": 1_797_004_950_397_u64,
                "current_weekly_total_count": 0, "current_weekly_usage_count": 0,
                "current_weekly_status": 2, "current_weekly_remaining_percent": 0
            }], "base_resp": {"status_code": 0, "status_msg": "success"}}),
        );
        let seen: Vec<_> = windows.iter().map(|w| (w.name.as_str(), w.exhausted)).collect();
        assert_eq!(seen, [("5 hours", false), ("week", true)]);
        assert!((windows[0].used - 0.01).abs() < 1e-9);
        assert!(!windows[0].limits("MiniMax-M4"), "M4 counts toward the week alone");
        assert!(windows[1].limits("MiniMax-M4"));
        assert_eq!(
            windows[1].resets_at,
            Some(UNIX_EPOCH + Duration::from_millis(1_797_004_950_397))
        );

        let refused = Api::MiniMaxPlan.read(
            br#"{"base_resp": {"status_code": 1004, "status_msg": "login fail"}}"#,
            SystemTime::now(),
        );
        assert!(matches!(refused, Err(Error::Reported(body)) if body.message == "login fail"));
    }

    #[test]
    fn openrouter_reports_its_budget_and_free_requests() {
        let windows = read(
            Api::OpenRouterKey,
            serde_json::json!({"data": {
                "limit": 0, "limit_remaining": 0, "usage": 0,
                "effective_budget": {"scope": "key_limit", "limit_usd": 0, "spend_usd": 0, "remaining_usd": 0,
                                     "reset_interval": null, "resets_at": null, "include_byok": false},
                "free_model_daily_requests": {"used": 12, "limit": 1000, "remaining": 988},
                "rate_limit": {"requests": -1, "interval": "10s"}
            }}),
        );
        let (budget, free) = (&windows[0], &windows[1]);
        assert_eq!(
            (budget.name.as_str(), budget.used, budget.exhausted),
            ("budget", 1.0, true)
        );
        assert!(
            budget.limits("openai/gpt-5") && !budget.limits("x/y:free"),
            "a key for free models"
        );
        assert_eq!(free.detail.as_deref(), Some("12 of 1000 requests"));
        assert!(!free.exhausted && free.limits("x/y:free") && !free.limits("openai/gpt-5"));
        assert_eq!(free.resets_at, Some(UNIX_EPOCH + Duration::from_secs(1_796_515_200)));
    }
}
