//! The usage limits of a key as its provider reports them, in one shape for every
//! provider. Each provider has an API of its own; see `docs/providers.md`.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use slopfarm_types::ErrorBody;

use crate::client::origin;
use crate::price::GO_PRICE;
use crate::stream::parse;
use crate::{Dialect, Error};

/// OpenCode Go's windows, in the order of its meters, with their shares of the monthly
/// allowance.
const GO_WINDOWS: [(&str, f64); 3] = [("5 hours", 0.2), ("week", 0.5), ("month", 1.0)];

/// When the 5 hours, the week and the month that reset at a time began, a month by the
/// calendar in UTC: OpenCode Go and Ablitron say only when these windows reset.
const BEGAN: [fn(SystemTime) -> Option<SystemTime>; 3] = [
    |end| end.checked_sub(Duration::from_secs(5 * 60 * 60)),
    |end| end.checked_sub(Duration::from_secs(7 * 24 * 60 * 60)),
    |end| (chrono::DateTime::<chrono::Utc>::from(end).checked_sub_months(chrono::Months::new(1))).map(SystemTime::from),
];

/// What the 5 hours and the week of a MiniMax plan hold, as shares of what the plan costs
/// a month: the week its share of a month, and the 5 hours a tenth of the week (seen live
/// on 2026-12-08).
const MINIMAX_WINDOWS: [f64; 2] = [0.023, 0.23];

/// A month, as plans count it: a twelfth of 365.25 days.
const MONTH: Duration = Duration::from_secs(2_629_800);

/// new-api's units of spending per USD, as OpenLux counts them.
pub(crate) const QUOTA_PER_USD: f64 = 500_000.0;

/// One usage limit of a key.
#[derive(Debug, Clone)]
pub struct Window {
    /// What it limits, such as `5 hours`, `week` or `free models per day`.
    pub name: String,
    /// How much of it is used, from 0 to 1; 1 once the provider refuses the models it
    /// limits.
    pub used: f64,
    /// What is used of what, where the provider counts more than a share, such as
    /// `12 of 50 requests`.
    pub detail: Option<String>,
    /// When it began, if the provider says, or as long before it resets as it lasts where
    /// the provider says only that.
    pub starts_at: Option<SystemTime>,
    /// When it is whole again, if the provider says.
    pub resets_at: Option<SystemTime>,
    /// Whether the provider refuses the models it limits until it resets.
    pub exhausted: bool,
    /// What it holds in USD of the plan, where slopfarm knows: its share of what the plan
    /// costs a month.
    pub holds: Option<f64>,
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

impl Dialect {
    /// The URL of the API that reports the usage limits of a key at `base`, if the
    /// provider has one.
    pub(crate) fn usage_url(self, base: &str) -> Option<String> {
        match self {
            // OpenCode Go's usage meters; Zen, paid as you go, has none.
            Self::OpenCode => {
                let go = base.find("/inference/go/")? + "/inference/go".len();
                Some(format!("{}/v1/usage", &base[..go]))
            }
            Self::MiniMax => Some(format!("{base}/token_plan/remains")),
            // The key's budget and its free-model requests.
            Self::OpenRouter => Some(format!("{base}/key")),
            Self::Ablitron => Some(format!("{base}/usage")),
            // What the key spent, of its limit if it has one.
            Self::OpenLux => Some(format!("{}/api/usage/token/", origin(base))),
            // The credits of the account's plan, and the key's own limit.
            Self::Tavily => Some(format!("{base}/usage")),
            // The credits of the team's plan in its billing month.
            Self::Firecrawl => Some(format!("{base}/team/credit-usage")),
            // The windows of the ChatGPT plan, as the Codex CLI shows them.
            Self::Codex => Some(format!("{}/backend-api/wham/usage", origin(base))),
            _ => None,
        }
    }

    /// The limits in the answer of its usage API, for a plan that costs `plan_price` a
    /// month in USD where the provider publishes no allowance. A window that the
    /// provider refuses requests for counts as used up whole.
    pub(crate) fn read_usage(
        self,
        body: &[u8],
        now: SystemTime,
        plan_price: Option<f64>,
    ) -> Result<Vec<Window>, Error> {
        let mut windows = match self {
            Self::OpenCode => {
                let GoUsage { usage } = parse(body)?;
                let meters = [usage.rolling, usage.weekly, usage.monthly];
                (GO_WINDOWS.iter().zip(BEGAN).zip(meters))
                    .map(|(((name, share), began), meter)| {
                        let resets_at = rfc3339(&meter.resets_at);
                        Window {
                            name: (*name).into(),
                            used: meter.percent / 100.0,
                            detail: None,
                            starts_at: resets_at.and_then(began),
                            resets_at,
                            exhausted: meter.status == "rate-limited",
                            holds: Some(share * GO_PRICE),
                            limits: |_| true,
                        }
                    })
                    .collect()
            }
            // Only the `general` group holds the text models; the others limit none of them.
            Self::MiniMax => {
                let remains: Remains = parse(body)?;
                remains.base_resp.check()?;
                (remains.model_remains.into_iter())
                    .filter(|group| group.model_name == "general")
                    .flat_map(|group| group.windows(plan_price))
                    .collect()
            }
            Self::OpenRouter => {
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
                    holds: None,
                    limits: |model| !model.ends_with(":free"),
                });
                let free = data.free_model_daily_requests.map(|free| Window {
                    name: "free models per day".into(),
                    used: share(free.used as f64, free.limit as f64),
                    detail: Some(format!("{} of {} requests", free.used, free.limit)),
                    starts_at: None,
                    resets_at: next_utc_midnight(now),
                    exhausted: free.remaining <= 0,
                    holds: None,
                    limits: |model| model.ends_with(":free"),
                });
                budget.into_iter().chain(free).collect()
            }
            Self::Ablitron => {
                let AblitronUsage { plan } = parse(body)?;
                plan.map(AblitronPlan::windows).unwrap_or_default()
            }
            // A key without a limit is never used up; its window shows what it spent.
            Self::OpenLux => {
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
                    holds: None,
                    limits: |_| true,
                }]
            }
            // The plan's credits come again on the first of each month. Past them, credits
            // paid as you go cost money, so the plan counts as used up there.
            Self::Tavily => {
                let TavilyUsage { key, account } = parse(body)?;
                let credits = |name: &str, used: f64, limit: f64, period: Option<(SystemTime, SystemTime)>| Window {
                    name: name.into(),
                    used: share(used, limit),
                    detail: Some(format!("{used} of {limit} credits")),
                    starts_at: period.map(|(start, _)| start),
                    resets_at: period.map(|(_, end)| end),
                    exhausted: used >= limit,
                    holds: None,
                    limits: |_| true,
                };
                let plan = (account.plan_limit).map(|limit| credits("month", account.plan_usage, limit, month(now)));
                let own = (key.limit).map(|limit| credits("key limit", key.usage, limit, None));
                plan.into_iter().chain(own).collect()
            }
            Self::Firecrawl => {
                let FirecrawlUsage { data } = parse(body)?;
                // Credits bought on top leave more than the plan grants.
                let used = (data.plan_credits - data.remaining_credits).max(0.0);
                vec![Window {
                    name: "month".into(),
                    used: share(used, data.plan_credits),
                    detail: Some(format!("{used} of {} credits", data.plan_credits)),
                    starts_at: data.billing_period_start.as_deref().and_then(rfc3339),
                    resets_at: data.billing_period_end.as_deref().and_then(rfc3339),
                    exhausted: data.remaining_credits <= 0.0,
                    holds: None,
                    limits: |_| true,
                }]
            }
            // A plan has a window of 5 hours, a week, or both. Past them, Codex may spend the
            // account's credits, so the fullest window counts as used up where the limit
            // is reached. The longest window holds its part of what the plan costs a month;
            // what a shorter one holds is unknown.
            Self::Codex => {
                let CodexUsage { rate_limit } = parse(body)?;
                let Some(limit) = rate_limit else {
                    return Ok(Vec::new());
                };
                let reached = limit.limit_reached || !limit.allowed;
                let windows = [limit.primary_window, limit.secondary_window].into_iter().flatten();
                let fullest = windows.clone().map(|window| window.used_percent).fold(0.0, f64::max);
                let longest = windows.clone().map(|window| window.limit_window_seconds).max();
                windows
                    .map(|window| {
                        let resets_at = UNIX_EPOCH + Duration::from_secs(window.reset_at);
                        let length = Duration::from_secs(window.limit_window_seconds);
                        Window {
                            name: span(length),
                            used: window.used_percent / 100.0,
                            detail: None,
                            starts_at: resets_at.checked_sub(length),
                            resets_at: Some(resets_at),
                            exhausted: window.used_percent >= 100.0 || reached && window.used_percent >= fullest,
                            holds: (plan_price.filter(|_| Some(window.limit_window_seconds) == longest))
                                .map(|price| price * length.as_secs_f64() / MONTH.as_secs_f64()),
                            limits: |_| true,
                        }
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        for window in &mut windows {
            window.used = if window.exhausted {
                1.0
            } else {
                window.used.clamp(0.0, 1.0)
            };
        }
        Ok(windows)
    }

    /// The window of the credit that the provider grants each calendar month (UTC) where it
    /// reports what each request costs but not what is left, with what slopfarm `spent` of
    /// it this month: Exa's free plan grants 10 USD. It never counts as used up, since the
    /// key may have more or spend elsewhere too; the provider refuses once it is gone.
    pub fn credit(self, spent: f64, now: SystemTime) -> Option<Window> {
        let credit = match self {
            Self::Exa => 10.0,
            _ => return None,
        };
        let (start, end) = month(now)?;
        Some(Window {
            name: "month".into(),
            used: share(spent, credit),
            detail: Some(format!("{spent:.2} of {credit:.2} USD")),
            starts_at: Some(start),
            resets_at: Some(end),
            exhausted: false,
            holds: None,
            limits: |_| true,
        })
    }
}

/// The name of a window of this length, such as `5 hours` or `week`.
fn span(length: Duration) -> String {
    match length.as_secs() {
        604_800 => "week".into(),
        86_400 => "day".into(),
        seconds if seconds % 3600 == 0 => format!("{} hours", seconds / 3600),
        seconds => format!("{} minutes", seconds / 60),
    }
}

#[derive(Deserialize)]
struct CodexUsage {
    rate_limit: Option<RateLimit>,
}

#[derive(Deserialize)]
struct RateLimit {
    allowed: bool,
    limit_reached: bool,
    primary_window: Option<CodexWindow>,
    secondary_window: Option<CodexWindow>,
}

/// A window of a ChatGPT plan; `reset_at` in seconds since 1970.
#[derive(Clone, Deserialize)]
struct CodexWindow {
    used_percent: f64,
    limit_window_seconds: u64,
    reset_at: u64,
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
pub(crate) struct BaseResp {
    status_code: i64,
    #[serde(default)]
    status_msg: String,
}

impl BaseResp {
    /// The error that MiniMax reports, if it reports one.
    pub(crate) fn check(self) -> Result<(), Error> {
        match self.status_code {
            0 => Ok(()),
            _ => Err(Error::Reported(Box::new(ErrorBody::new("api_error", self.status_msg)))),
        }
    }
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
    /// MiniMax-M4 counts toward the week alone. The windows hold their shares of the
    /// plan's price.
    fn windows(self, plan_price: Option<f64>) -> [Window; 2] {
        let at = |millis| Some(UNIX_EPOCH + Duration::from_millis(millis));
        let window = |name: &str, remaining: f64, status: u8, (start, end), limits: Models, share: f64| Window {
            name: name.into(),
            used: 1.0 - remaining / 100.0,
            detail: None,
            starts_at: at(start),
            resets_at: at(end),
            exhausted: status == 2,
            holds: plan_price.map(|price| share * price),
            limits,
        };
        [
            window(
                "5 hours",
                self.current_interval_remaining_percent,
                self.current_interval_status,
                (self.start_time, self.end_time),
                |model| !model.starts_with("MiniMax-M4"),
                MINIMAX_WINDOWS[0],
            ),
            window(
                "week",
                self.current_weekly_remaining_percent,
                self.current_weekly_status,
                (self.weekly_start_time, self.weekly_end_time),
                |_| true,
                MINIMAX_WINDOWS[1],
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
        (windows.into_iter().zip(BEGAN))
            .filter_map(|((kind, name, window), began)| {
                let window = window?;
                let resets_at = window.resets_at.map(|at| UNIX_EPOCH + Duration::from_secs(at));
                Some(Window {
                    name: name.into(),
                    used: window.used,
                    detail: None,
                    starts_at: resets_at.and_then(began),
                    resets_at,
                    exhausted: window.used >= 1.0 || self.exhausted["kind"] == kind,
                    holds: None,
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

/// What Tavily's `/usage` reports: the credits of the key, and of the account's plan
/// in the month.
#[derive(Deserialize)]
struct TavilyUsage {
    key: TavilyCredits,
    account: TavilyPlan,
}

#[derive(Deserialize)]
struct TavilyCredits {
    usage: f64,
    limit: Option<f64>,
}

#[derive(Deserialize)]
struct TavilyPlan {
    plan_usage: f64,
    plan_limit: Option<f64>,
}

#[derive(Deserialize)]
struct FirecrawlUsage {
    data: FirecrawlCredits,
}

/// The credits of a Firecrawl team's plan in its billing month.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FirecrawlCredits {
    remaining_credits: f64,
    plan_credits: f64,
    billing_period_start: Option<String>,
    billing_period_end: Option<String>,
}

/// `used` of `limit`, from 0 to 1; all of a limit of 0.
fn share(used: f64, limit: f64) -> f64 {
    if limit > 0.0 { (used / limit).min(1.0) } else { 1.0 }
}

fn rfc3339(text: &str) -> Option<SystemTime> {
    chrono::DateTime::parse_from_rfc3339(text).ok().map(SystemTime::from)
}

/// When the calendar month of `at` began, and when the next begins, in UTC.
fn month(at: SystemTime) -> Option<(SystemTime, SystemTime)> {
    use chrono::Datelike;
    let first = chrono::DateTime::<chrono::Utc>::from(at).date_naive().with_day(1)?;
    let midnight = |day: chrono::NaiveDate| Some(SystemTime::from(day.and_hms_opt(0, 0, 0)?.and_utc()));
    Some((
        midnight(first)?,
        midnight(first.checked_add_months(chrono::Months::new(1))?)?,
    ))
}

fn next_utc_midnight(now: SystemTime) -> Option<SystemTime> {
    const DAY: u64 = 86_400;
    let today = now.duration_since(UNIX_EPOCH).ok()?.as_secs() / DAY;
    Some(UNIX_EPOCH + Duration::from_secs((today + 1) * DAY))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(dialect: Dialect, body: serde_json::Value) -> Vec<Window> {
        let now = UNIX_EPOCH + Duration::from_secs(1_796_500_000);
        dialect
            .read_usage(body.to_string().as_bytes(), now, Some(55.0))
            .unwrap()
    }

    #[test]
    fn each_provider_has_its_url() {
        let url = |dialect: Dialect, base| dialect.usage_url(base);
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
        assert_eq!(
            url(Dialect::Tavily, "https://api.tavily.com").as_deref(),
            Some("https://api.tavily.com/usage")
        );
        assert_eq!(
            url(Dialect::Firecrawl, "https://api.firecrawl.dev/v2").as_deref(),
            Some("https://api.firecrawl.dev/v2/team/credit-usage")
        );
        assert_eq!(
            url(Dialect::Codex, "https://chatgpt.com/backend-api/codex").as_deref(),
            Some("https://chatgpt.com/backend-api/wham/usage")
        );
        assert_eq!(url(Dialect::OpenAi, "https://api.openai.com/v1"), None);
    }

    // As seen live on 2026-12-16, with a window of 5 hours added as the Codex CLI reads it.
    #[test]
    fn codex_reports_the_windows_of_the_plan() {
        let window = |used, seconds, at| {
            serde_json::json!({"used_percent": used,
            "limit_window_seconds": seconds, "reset_after_seconds": 0, "reset_at": at})
        };
        let usage = |reached: bool, secondary| {
            serde_json::json!({"plan_type": "pro", "rate_limit": {
            "allowed": !reached, "limit_reached": reached,
            "primary_window": window(80, 604_800, 1_797_890_775), "secondary_window": secondary},
            "credits": {"has_credits": true, "balance": "100"}})
        };
        let windows = read(Dialect::Codex, usage(false, window(100, 18_000, 1_796_510_000)));
        let seen: Vec<_> = windows.iter().map(|w| (w.name.as_str(), w.used, w.exhausted)).collect();
        assert_eq!(seen, [("week", 0.8, false), ("5 hours", 1.0, true)]);
        // A plan of 55 USD a month: the week holds 7 days of 365.25 / 12.
        let holds: Vec<_> = windows
            .iter()
            .map(|w| w.holds.map(|usd| (usd * 1000.0).round()))
            .collect();
        assert_eq!(holds, [Some(12_649.0), None]);
        let at = |secs| Some(UNIX_EPOCH + Duration::from_secs(secs));
        assert_eq!(
            (windows[0].starts_at, windows[0].resets_at),
            (at(1_797_285_975), at(1_797_890_775))
        );

        let reached = read(Dialect::Codex, usage(true, serde_json::Value::Null));
        assert_eq!((reached.len(), reached[0].exhausted), (1, true), "the fullest window");
        assert!(read(Dialect::Codex, serde_json::json!({"rate_limit": null})).is_empty());
    }

    // Answers as seen live on 2026-12-05.

    #[test]
    fn opencode_go_reports_three_meters() {
        let meter = |status, percent, at| serde_json::json!({"status": status, "percent": percent, "resetsAt": at});
        let windows = read(
            Dialect::OpenCode,
            serde_json::json!({"usage": {
                "rolling": meter("rate-limited", 97, "2026-12-05T17:42:33.000Z"),
                "weekly": meter("ok", 40, "2026-12-07T00:00:00.000Z"),
                "monthly": meter("ok", 120, "2027-01-05T12:10:16.000Z"),
            }}),
        );
        let seen: Vec<_> = windows.iter().map(|w| (w.name.as_str(), w.used, w.exhausted)).collect();
        // A meter that is rate-limited is used up, whatever its percent; one past 100
        // percent is all used.
        assert_eq!(
            seen,
            [("5 hours", 1.0, true), ("week", 0.4, false), ("month", 1.0, false)]
        );
        let at = |secs| Some(UNIX_EPOCH + Duration::from_secs(secs));
        assert_eq!(
            (windows[1].starts_at, windows[1].resets_at),
            (at(1_795_996_800), at(1_796_601_600)),
            "a week before it resets"
        );
        assert!(windows[0].limits("kimi-k3"));
    }

    #[test]
    fn minimax_reports_a_used_up_week() {
        let windows = read(
            Dialect::MiniMax,
            serde_json::json!({"model_remains": [{
                "model_name": "general", "start_time": 1_796_491_315_429_u64, "end_time": 1_796_509_315_429_u64,
                "current_interval_total_count": 0, "current_interval_usage_count": 0,
                "current_interval_status": 1, "current_interval_remaining_percent": 99,
                "weekly_start_time": 1_796_400_150_397_u64, "weekly_end_time": 1_797_004_950_397_u64,
                "current_weekly_total_count": 0, "current_weekly_usage_count": 0,
                "current_weekly_status": 2, "current_weekly_remaining_percent": 0
            }, {
                "model_name": "speech-hd", "start_time": 1_796_491_315_429_u64, "end_time": 1_796_509_315_429_u64,
                "current_interval_status": 1, "current_interval_remaining_percent": 100,
                "weekly_start_time": 1_796_400_150_397_u64, "weekly_end_time": 1_797_004_950_397_u64,
                "current_weekly_status": 1, "current_weekly_remaining_percent": 100
            }], "base_resp": {"status_code": 0, "status_msg": "success"}}),
        );
        // A group of other models limits none of the text models.
        let seen: Vec<_> = windows.iter().map(|w| (w.name.as_str(), w.exhausted)).collect();
        assert_eq!(seen, [("5 hours", false), ("week", true)]);
        assert!((windows[0].used - 0.01).abs() < 1e-9);
        assert!(!windows[0].limits("MiniMax-M4"), "M4 counts toward the week alone");
        assert!(windows[1].limits("MiniMax-M4"));
        let holds: Vec<_> = windows
            .iter()
            .map(|w| (w.holds.unwrap() * 1000.0).round() / 1000.0)
            .collect();
        assert_eq!(holds, [1.265, 12.65], "of a plan for 55 USD a month");
        assert_eq!(
            (windows[1].starts_at, windows[1].resets_at),
            (
                Some(UNIX_EPOCH + Duration::from_millis(1_796_400_150_397)),
                Some(UNIX_EPOCH + Duration::from_millis(1_797_004_950_397))
            )
        );

        let refused = Dialect::MiniMax.read_usage(
            br#"{"base_resp": {"status_code": 1004, "status_msg": "login fail"}}"#,
            SystemTime::now(),
            None,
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
        let windows = read(Dialect::Ablitron, usage(serde_json::Value::Null));
        let seen: Vec<_> = windows.iter().map(|w| (w.name.as_str(), w.exhausted)).collect();
        assert_eq!(seen, [("5 hours", false), ("week", false), ("month", false)]);
        assert!((windows[0].used - 0.33183969).abs() < 1e-9);
        let at = |secs| Some(UNIX_EPOCH + Duration::from_secs(secs));
        let times: Vec<_> = windows.iter().map(|w| (w.starts_at, w.resets_at)).collect();
        assert_eq!(
            times,
            [
                (at(1_796_573_067), at(1_796_591_067)),
                (at(1_796_573_067), at(1_797_177_867)),
                (at(1_796_572_766), at(1_799_251_166)),
            ],
            "5 hours, a week and a calendar month before they reset"
        );
        assert!(windows[2].limits("ablitron-core"));

        let week = read(
            Dialect::Ablitron,
            usage(serde_json::json!({"kind": "week", "resets": 1_797_177_867})),
        );
        let used_up: Vec<_> = week.iter().map(|w| w.exhausted).collect();
        assert_eq!(used_up, [false, true, false], "the window it names");
        let other = read(Dialect::Ablitron, usage(serde_json::json!("soon")));
        assert!(other.iter().all(|w| !w.exhausted), "a shape not known is no error");

        let full = read(
            Dialect::Ablitron,
            serde_json::json!({"plan": {"windows": {"window": {"used": 1.0000003, "resets_at": 1_796_591_067}}}}),
        );
        assert_eq!((full.len(), full[0].used, full[0].exhausted), (1, 1.0, true));
        let none = read(
            Dialect::Ablitron,
            serde_json::json!({"plan": null, "credit": {"left": 5}}),
        );
        assert!(none.is_empty(), "credit alone is no plan");
    }

    #[test]
    fn openrouter_reports_its_budget_and_free_requests() {
        let windows = read(
            Dialect::OpenRouter,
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
        let windows = read(Dialect::OpenLux, token(true, 0, 649, -649));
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

        let windows = read(Dialect::OpenLux, token(false, 500_000, 125_000, 375_000));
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
        let windows = read(Dialect::OpenLux, token(false, 500_000, 500_000, 0));
        assert!(windows[0].exhausted && windows[0].used == 1.0);
    }

    // As seen live on 2026-12-10, and with a key that has a limit of its own.
    #[test]
    fn tavily_reports_the_credits_of_the_month() {
        let usage = |used: u32, key_limit: Option<u32>| {
            serde_json::json!({"key": {"usage": used, "limit": key_limit, "search_usage": used},
                "account": {"current_plan": "Researcher", "plan_usage": used, "plan_limit": 1000,
                    "paygo_usage": 0, "paygo_limit": null}})
        };
        let windows = read(Dialect::Tavily, usage(250, None));
        let month = &windows[0];
        assert_eq!(
            (
                month.name.as_str(),
                month.used,
                month.detail.as_deref(),
                month.exhausted
            ),
            ("month", 0.25, Some("250 of 1000 credits"), false)
        );
        let first = UNIX_EPOCH + Duration::from_secs(1_798_761_600);
        assert_eq!(
            month.resets_at,
            Some(first),
            "on 2027-01-01, the first of the next month"
        );
        assert!(month.limits("search"));
        let windows = read(Dialect::Tavily, usage(1000, Some(1000)));
        let seen: Vec<_> = windows.iter().map(|w| (w.name.as_str(), w.exhausted)).collect();
        assert_eq!(seen, [("month", true), ("key limit", true)]);
    }

    #[test]
    fn exa_has_the_credit_of_a_month_that_slopfarm_counts() {
        let now = UNIX_EPOCH + Duration::from_secs(1_796_500_000);
        let month = Dialect::Exa.credit(2.5, now).unwrap();
        assert_eq!(
            (month.name.as_str(), month.used, month.detail.as_deref()),
            ("month", 0.25, Some("2.50 of 10.00 USD"))
        );
        let at = |secs| Some(UNIX_EPOCH + Duration::from_secs(secs));
        assert_eq!(
            (month.starts_at, month.resets_at),
            (at(1_796_083_200), at(1_798_761_600)),
            "from 2026-12-01 to 2027-01-01, in UTC"
        );
        let last = Dialect::Exa
            .credit(0.0, UNIX_EPOCH + Duration::from_secs(1_796_083_199))
            .unwrap();
        assert_eq!(
            last.starts_at,
            at(1_793_491_200),
            "2026-11-01, a second before December"
        );
        assert!(
            !Dialect::Exa.credit(12.0, now).unwrap().exhausted,
            "past it, Exa refuses"
        );
        assert!(Dialect::Tavily.credit(0.0, now).is_none(), "Tavily reports its credits");
    }

    // As seen live on 2026-12-10.
    #[test]
    fn firecrawl_reports_the_credits_of_its_billing_month() {
        let usage = |left: u32| {
            serde_json::json!({"success": true, "data": {"remainingCredits": left, "planCredits": 1000,
                "billingPeriodStart": "2026-12-09T23:22:15.053Z", "billingPeriodEnd": "2027-01-09T23:22:15.053Z"}})
        };
        let windows = read(Dialect::Firecrawl, usage(750));
        let month = &windows[0];
        assert_eq!(
            (
                month.name.as_str(),
                month.used,
                month.detail.as_deref(),
                month.exhausted
            ),
            ("month", 0.25, Some("250 of 1000 credits"), false)
        );
        assert_eq!(month.resets_at, rfc3339("2027-01-09T23:22:15.053Z"));
        assert!(read(Dialect::Firecrawl, usage(0))[0].exhausted);
        let more = &read(Dialect::Firecrawl, usage(1200))[0];
        assert_eq!(
            (more.used, more.detail.as_deref()),
            (0.0, Some("0 of 1000 credits")),
            "credits bought on top"
        );
    }
}
