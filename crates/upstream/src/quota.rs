//! The usage limits of a key as its provider reports them, in one shape for every
//! provider. Each provider has an API of its own; see `docs/providers.md`.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use slopfarm_types::ErrorBody;

use crate::client::origin;
use crate::stream::parse;
use crate::{Dialect, Error};

/// The usage limits of a key.
#[derive(Debug, Clone)]
pub struct Quota {
    pub windows: Vec<Window>,
    /// What the limits leave of each model, where one allowance prices models
    /// differently, as OpenCode Go's does; by model.
    pub models: Vec<ModelLeft>,
}

/// What the limits of a key leave of a model.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelLeft {
    pub model: String,
    /// What can still be used of the model, at its API price in USD.
    pub usd: f64,
    /// The window that leaves the least.
    pub window: String,
}

/// OpenCode Go's windows, in the order of its meters, with their shares of the monthly
/// allowance.
const GO_WINDOWS: [(&str, f64); 3] = [("5 hours", 0.2), ("week", 0.5), ("month", 1.0)];

/// new-api's units of spending per USD, as OpenLux counts them.
const QUOTA_PER_USD: f64 = 500_000.0;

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
    /// When it began, if the provider says.
    pub starts_at: Option<SystemTime>,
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
    /// The windows of an Ablitron plan.
    AblitronPlan,
    /// What an OpenLux key spent, of its limit if it has one.
    OpenLuxToken,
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
            Dialect::Ablitron => Some((Self::AblitronPlan, format!("{base}/usage"))),
            Dialect::OpenLux => Some((Self::OpenLuxToken, format!("{}/api/usage/token/", origin(base)))),
            _ => None,
        }
    }

    /// The limits in the API's answer.
    pub(crate) fn read(self, body: &[u8], now: SystemTime) -> Result<Quota, Error> {
        let windows = match self {
            Self::OpenCodeGo => {
                let GoUsage { usage } = parse(body)?;
                let meters = [usage.rolling, usage.weekly, usage.monthly];
                (GO_WINDOWS.iter().zip(meters))
                    .map(|((name, _), meter)| Window {
                        name: (*name).into(),
                        used: meter.percent / 100.0,
                        detail: None,
                        starts_at: None,
                        resets_at: rfc3339(&meter.resets_at),
                        exhausted: meter.status == "rate-limited",
                        limits: |_| true,
                    })
                    .collect()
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
                    starts_at: None,
                    resets_at: budget.resets_at.as_deref().and_then(rfc3339),
                    exhausted: budget.remaining_usd <= 0.0,
                    limits: |model| !model.ends_with(":free"),
                });
                let free = data.free_model_daily_requests.map(|free| Window {
                    name: "free models per day".into(),
                    used: share(free.used as f64, free.limit as f64),
                    detail: Some(format!("{} of {} requests", free.used, free.limit)),
                    starts_at: None,
                    resets_at: next_utc_midnight(now),
                    exhausted: free.remaining <= 0,
                    limits: |model| model.ends_with(":free"),
                });
                budget.into_iter().chain(free).collect()
            }
            Self::AblitronPlan => {
                let AblitronUsage { plan } = parse(body)?;
                plan.map(AblitronPlan::windows).unwrap_or_default()
            }
            // A key without a limit is never used up; its window shows what it spent.
            Self::OpenLuxToken => {
                let Token { data } = parse(body)?;
                let usd = |quota: f64| quota / QUOTA_PER_USD;
                let (name, used, detail) = match data.unlimited_quota {
                    true => ("spent", 0.0, format!("{:.4} USD", usd(data.total_used))),
                    false => (
                        "key limit",
                        share(data.total_used, data.total_granted),
                        format!("{:.4} of {:.4} USD", usd(data.total_used), usd(data.total_granted)),
                    ),
                };
                vec![Window {
                    name: name.into(),
                    used,
                    detail: Some(detail),
                    starts_at: None,
                    resets_at: None,
                    exhausted: !data.unlimited_quota && data.total_available <= 0.0,
                    limits: |_| true,
                }]
            }
        };
        Ok(Quota {
            windows,
            models: Vec::new(),
        })
    }

    /// The URL of what else the limits need: OpenCode Go's model list, with each model's
    /// monthly limit.
    pub(crate) fn models_url(self, url: &str) -> Option<String> {
        matches!(self, Self::OpenCodeGo).then(|| url.replace("/v1/usage", "/v1/models"))
    }

    /// What the windows leave of each chat model in the model list: the share of the
    /// month that the tightest window leaves, times the model's monthly limit, the API
    /// price of using only that model for the whole month on the Go plan. Free models
    /// have no limit and are left out.
    pub(crate) fn read_models(self, windows: &[Window], body: &[u8]) -> Result<Vec<ModelLeft>, Error> {
        let GoModels { data } = parse(body)?;
        let left = |((name, share), window): (&(&'static str, f64), &Window)| match window.exhausted {
            true => (0.0, *name),
            false => (share * (1.0 - window.used).max(0.0), *name),
        };
        let (share, window) = (GO_WINDOWS.iter().zip(windows))
            .map(left)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .unwrap_or((1.0, "month"));
        let mut models: Vec<_> = (data.into_iter())
            .filter(|m| m.kind == "chat")
            .filter_map(|m| {
                Some(ModelLeft {
                    usd: share * m.go?.monthly_usage?.go?,
                    model: m.id,
                    window: window.into(),
                })
            })
            .collect();
        models.sort_by(|a, b| a.model.cmp(&b.model));
        Ok(models)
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
struct GoModels {
    data: Vec<GoModel>,
}

#[derive(Deserialize)]
struct GoModel {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    go: Option<GoPlans>,
}

/// A model's monthly limit on each Go plan, if it has one.
#[derive(Deserialize)]
struct GoPlans {
    monthly_usage: Option<GoLimits>,
}

#[derive(Deserialize)]
struct GoLimits {
    go: Option<f64>,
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
    start_time: u64,
    end_time: u64,
    current_interval_remaining_percent: f64,
    current_interval_status: u8,
    weekly_start_time: u64,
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
        let at = |millis| Some(UNIX_EPOCH + Duration::from_millis(millis));
        let window = |name: String, remaining: f64, status: u8, (start, end), limits: Models| Window {
            name,
            used: 1.0 - remaining / 100.0,
            detail: None,
            starts_at: at(start),
            resets_at: at(end),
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
                (self.start_time, self.end_time),
                five_hours,
            ),
            window(
                name("week"),
                self.current_weekly_remaining_percent,
                self.current_weekly_status,
                (self.weekly_start_time, self.weekly_end_time),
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

/// What Ablitron's `/v1/usage` reports: the key's plan, if it has one.
#[derive(Deserialize)]
struct AblitronUsage {
    plan: Option<AblitronPlan>,
}

/// The 5-hour window, the week and the month of an Ablitron plan, and the window that is
/// used up. That one is read loosely, since a key has not yet shown it: the website reads
/// it as `{"kind": "week", "resets": …}`.
#[derive(Deserialize)]
struct AblitronPlan {
    windows: AblitronWindows,
    #[serde(default)]
    exhausted: serde_json::Value,
}

#[derive(Deserialize)]
struct AblitronWindows {
    window: Option<AblitronWindow>,
    week: Option<AblitronWindow>,
    month: Option<AblitronWindow>,
}

/// The share of a window's limit that is used, and when it resets, in seconds since 1970.
#[derive(Deserialize)]
struct AblitronWindow {
    used: f64,
    resets_at: Option<u64>,
}

impl AblitronPlan {
    fn windows(self) -> Vec<Window> {
        let AblitronWindows { window, week, month } = self.windows;
        let windows = [
            ("window", "5 hours", window),
            ("week", "week", week),
            ("month", "month", month),
        ];
        (windows.into_iter())
            .filter_map(|(kind, name, window)| {
                let window = window?;
                Some(Window {
                    name: name.into(),
                    used: window.used.clamp(0.0, 1.0),
                    detail: None,
                    starts_at: None,
                    resets_at: window.resets_at.map(|at| UNIX_EPOCH + Duration::from_secs(at)),
                    exhausted: window.used >= 1.0 || self.exhausted["kind"] == kind,
                    limits: |_| true,
                })
            })
            .collect()
    }
}

#[derive(Deserialize)]
struct Token {
    data: TokenUsage,
}

/// What an OpenLux key spent and has left, in new-api's units.
#[derive(Deserialize)]
struct TokenUsage {
    total_granted: f64,
    total_used: f64,
    total_available: f64,
    unlimited_quota: bool,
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
        assert_eq!(
            url(Dialect::Ablitron, "https://ablitron.com/v1").as_deref(),
            Some("https://ablitron.com/v1/usage")
        );
        assert_eq!(
            url(Dialect::OpenLux, "https://api.openlux.ai/v1").as_deref(),
            Some("https://api.openlux.ai/api/usage/token/")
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
    fn opencode_go_leaves_each_model_its_share() {
        let meter = |status, percent| serde_json::json!({"status": status, "percent": percent, "resetsAt": "2026-12-07T00:00:00.000Z"});
        let usage = serde_json::json!({"usage": {"rolling": meter("ok", 40), "weekly": meter("ok", 10), "monthly": meter("ok", 5)}});
        let windows = read(Api::OpenCodeGo, usage);
        let model = |id: &str, kind: &str, go: serde_json::Value| serde_json::json!({"id": id, "type": kind, "go": {"monthly_usage": go, "zdr": true}});
        let list = serde_json::json!({"object": "list", "data": [
            model("kimi-k3", "chat", serde_json::json!({"go": 15, "go-plus": 60, "go-teams": 20})),
            model("glm-5.3", "chat", serde_json::json!({"go": 200, "go-plus": 400, "go-teams": 205})),
            model("beam-contributor", "chat", serde_json::Value::Null),
            model("text-embedding-3-small", "embedding", serde_json::json!({"go": 10})),
        ]});
        let models = Api::OpenCodeGo
            .read_models(&windows, list.to_string().as_bytes())
            .unwrap();
        let seen: Vec<_> = models.iter().map(|m| (m.model.as_str(), m.window.as_str())).collect();
        assert_eq!(
            seen,
            [("glm-5.3", "5 hours"), ("kimi-k3", "5 hours")],
            "chat models with a limit"
        );
        // 60% of the 5 hours are left, which are a fifth of the month.
        assert!((models[1].usd - 15.0 * 0.2 * 0.6).abs() < 1e-9, "{}", models[1].usd);
        assert!((models[0].usd - 200.0 * 0.12).abs() < 1e-9, "{}", models[0].usd);

        let mut used_up = windows;
        used_up[1].exhausted = true;
        let models = Api::OpenCodeGo
            .read_models(&used_up, list.to_string().as_bytes())
            .unwrap();
        assert_eq!((models[0].usd, models[0].window.as_str()), (0.0, "week"));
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
            (windows[1].starts_at, windows[1].resets_at),
            (
                Some(UNIX_EPOCH + Duration::from_millis(1_796_400_150_397)),
                Some(UNIX_EPOCH + Duration::from_millis(1_797_004_950_397))
            )
        );

        let refused = Api::MiniMaxPlan.read(
            br#"{"base_resp": {"status_code": 1004, "status_msg": "login fail"}}"#,
            SystemTime::now(),
        );
        assert!(matches!(refused, Err(Error::Reported(body)) if body.message == "login fail"));
    }

    #[test]
    fn ablitron_reports_three_windows() {
        // As seen live on 2026-12-06.
        let usage = |exhausted: serde_json::Value| {
            serde_json::json!({"plan": {"name": "Starter", "windows": {
                "window": {"used": 0.33183969, "resets_at": 1_796_591_067},
                "week": {"used": 0.09481134000000001, "resets_at": 1_797_177_867},
                "month": {"used": 0.028855625217391306, "resets_at": 1_799_251_166}
            }, "exhausted": exhausted}, "credit": {"available": true, "left": 0.9937561},
            "upgrade_url": "https://ablitron.com/app/settings/billing?upgrade=1"})
        };
        let windows = read(Api::AblitronPlan, usage(serde_json::Value::Null));
        let seen: Vec<_> = windows.iter().map(|w| (w.name.as_str(), w.exhausted)).collect();
        assert_eq!(seen, [("5 hours", false), ("week", false), ("month", false)]);
        assert!((windows[0].used - 0.33183969).abs() < 1e-9);
        assert_eq!(
            windows[1].resets_at,
            Some(UNIX_EPOCH + Duration::from_secs(1_797_177_867))
        );
        assert!(windows[2].limits("ablitron-core"));

        let week = read(
            Api::AblitronPlan,
            usage(serde_json::json!({"kind": "week", "resets": 1_797_177_867})),
        );
        let used_up: Vec<_> = week.iter().map(|w| w.exhausted).collect();
        assert_eq!(used_up, [false, true, false], "the window it names");
        let other = read(Api::AblitronPlan, usage(serde_json::json!("soon")));
        assert!(other.iter().all(|w| !w.exhausted), "a shape not known is no error");

        let full = read(
            Api::AblitronPlan,
            serde_json::json!({"plan": {"windows": {"window": {"used": 1.0000003, "resets_at": 1_796_591_067}}}}),
        );
        assert_eq!((full.len(), full[0].used, full[0].exhausted), (1, 1.0, true));
        let none = read(
            Api::AblitronPlan,
            serde_json::json!({"plan": null, "credit": {"left": 5}}),
        );
        assert!(none.is_empty(), "credit alone is no plan");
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

    // As seen live on 2026-12-06; the limited key from new-api's source.
    #[test]
    fn openlux_reports_what_its_key_spent() {
        let token = |unlimited: bool, granted: u64, used: u64, available: i64| {
            serde_json::json!({"data": {"expires_at": 0, "model_limits": {}, "model_limits_enabled": false,
                "name": "slopfarm", "object": "token_usage", "total_available": available,
                "total_granted": granted, "total_used": used, "unlimited_quota": unlimited},
                "message": "", "success": true})
        };
        let windows = read(Api::OpenLuxToken, token(true, 0, 649, -649));
        let spent = &windows[0];
        assert_eq!(
            (
                spent.name.as_str(),
                spent.used,
                spent.detail.as_deref(),
                spent.exhausted
            ),
            ("spent", 0.0, Some("0.0013 USD"), false),
            "a key without a limit is never used up"
        );
        assert!(spent.limits("gpt-6.1-terra"));

        let windows = read(Api::OpenLuxToken, token(false, 500_000, 125_000, 375_000));
        let limit = &windows[0];
        assert_eq!(
            (
                limit.name.as_str(),
                limit.used,
                limit.detail.as_deref(),
                limit.exhausted
            ),
            ("key limit", 0.25, Some("0.2500 of 1.0000 USD"), false)
        );
        let windows = read(Api::OpenLuxToken, token(false, 500_000, 500_000, 0));
        assert!(windows[0].exhausted && windows[0].used == 1.0);
    }
}
