//! What requests cost. Budgets count what an answer cost: as its provider reports it, else
//! estimated from the price of the model that [`pricing`](crate::pricing) finds; on a plan
//! whose provider publishes no allowance, at the model's share of the plan that its dialect
//! knows. Routing compares what a request is expected to cost on each candidate, as budgets
//! would count it: its input at the price of cached input, since requests go where their
//! start is cached, and an answer as long as the model's answers on average, at the price
//! of output; on a plan, times the plan's pace.
//!
//! A plan's pace is how fast its windows are used for how fast they pass: of each window
//! that limits the model, the share of its time that is left over the share of its
//! allowance that is left, from 0.1 to 10. Below 1, the window would not be used up at this
//! rate, and what it leaves is paid for all the same; above 1, it runs out before it
//! resets. The longest window counts in full. The shorter ones, which limit bursts, only
//! nudge: their pace to the power of 0.1, from 0.79 to 1.26.

use std::cmp::Reverse;
use std::time::SystemTime;

use slopfarm_types::Usage;
use slopfarm_upstream::{Offer, Price, Window};

use crate::config::CostMultiplier;
use crate::gateway::Provider;

/// The least and the most that a window's pace counts.
const PACE: (f64, f64) = (0.1, 10.0);
/// How much the shorter windows of a plan count: their pace to this power.
const NUDGE: f64 = 0.1;

/// What a request to a model counts against its provider's plan, in USD of the plan per
/// USD of its API price, where the provider publishes no allowance: the share that its
/// dialect knows.
pub(crate) fn plan_share(provider: &Provider, model: &str) -> Option<f64> {
    let shares = provider.dialect.plan_shares();
    let share = shares.iter().find(|(name, _)| *name == model);
    share.map(|(_, share)| *share).filter(|_| provider.plan)
}

/// How the requests to a provider's model count against budgets.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Pricing {
    pub(crate) price: Option<Price>,
    /// Whether the provider's answers report what they cost.
    pub(crate) reports: bool,
    pub(crate) multiplier: CostMultiplier,
}

impl Pricing {
    /// How the requests to a provider's model at `price` count: costs estimated from the
    /// price at the model's share of the provider's plan, if slopfarm knows one.
    pub(crate) fn new(provider: &Provider, model: &str, price: Option<Price>) -> Self {
        let share = plan_share(provider, model).unwrap_or(1.0);
        Self {
            price,
            reports: provider.dialect.reports_costs(),
            multiplier: CostMultiplier {
                estimated: provider.multiplier.estimated * share,
                ..provider.multiplier
            },
        }
    }

    /// Whether slopfarm cannot tell what a request costs: without a price, from a provider
    /// that reports no costs.
    pub(crate) fn costless(&self) -> bool {
        self.price.is_none() && !self.reports
    }

    /// Whether the cost of an answer is as its provider reports it, rather than estimated
    /// from the price.
    pub(crate) fn reported(&self, usage: &Usage) -> bool {
        self.reports && usage.cost.is_some()
    }

    /// What a request cost in USD, times its multiplier: as a provider that reports costs
    /// reports it, else estimated from the price. A relay may pass on the cost of its own
    /// provider, which is not what it bills.
    pub(crate) fn cost(&self, usage: &Usage) -> Option<f64> {
        match usage.cost {
            Some(cost) if self.reported(usage) => Some(cost * self.multiplier.reported),
            _ => Some(self.price?.estimate(usage) * self.multiplier.estimated),
        }
    }
}

/// How the requests to a model are paid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Free,
    /// By a subscription, such as OpenCode Go.
    Plan,
    /// By use.
    Usage,
}

/// What the requests to a routing model's candidate cost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cost {
    pub tier: Tier,
    /// What a million tokens count against budgets on this target, in USD: at its price,
    /// else at Artificial Analysis's, times its share of a plan and its cost multiplier;
    /// `None` if neither says.
    pub rates: Option<Price>,
    /// How many tokens the model's answers took on average over the last 7 days, at any
    /// provider; every model's average if it has none, and 0 while there are none.
    pub answer: f64,
}

impl Cost {
    /// What the requests to a provider's model cost: at its price, else at `listed`, times
    /// its share of a plan and the cost `multiplier` that applies. It is free at a price of
    /// 0, and on a plan if its provider is (`plan`) or it has a share of one.
    pub(crate) fn new(offer: &Offer, plan: bool, multiplier: f64, listed: Option<Price>) -> Self {
        let tier = match offer.price {
            Some(price) if price.input == 0.0 && price.output == 0.0 => Tier::Free,
            _ if plan || offer.plan_share.is_some() => Tier::Plan,
            _ => Tier::Usage,
        };
        let share = offer.plan_share.unwrap_or(1.0) * multiplier;
        let rates = (offer.price.or(listed)).map(|p| Price {
            input: p.input * share,
            output: p.output * share,
            cached_input: p.cached_input.map(|cached| cached * share),
        });
        Self {
            tier,
            rates,
            answer: 0.0,
        }
    }

    /// What a request with `tokens` of input is expected to cost here, with the windows
    /// that limit the target as they stand `now`.
    pub(crate) fn quote(&self, tokens: u64, windows: &[Window], now: SystemTime) -> Quote {
        Quote {
            usd: self.rates.map(|rates| {
                let cached = rates.cached_input.unwrap_or(rates.input);
                (tokens as f64 * cached + self.answer * rates.output) / 1e6
            }),
            pace: (self.tier == Tier::Plan).then(|| pace(windows, now)),
        }
    }
}

/// What a request is expected to cost on a target.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quote {
    /// What it counts against budgets, in USD; `None` without rates.
    pub usd: Option<f64>,
    /// The pace of the target's plan; `None` off a plan.
    pub pace: Option<f64>,
}

impl Quote {
    /// What routing compares: the USD at the plan's pace.
    pub fn paced(&self) -> Option<f64> {
        Some(self.usd? * self.pace.unwrap_or(1.0))
    }
}

/// The pace of a plan with these windows `now`: the longest window's times the others' to
/// the power of [`NUDGE`]; 1 where no window says when it began and resets.
fn pace(windows: &[Window], now: SystemTime) -> f64 {
    let mut paces: Vec<_> = (windows.iter())
        .filter_map(|window| {
            let (start, end) = (window.starts_at?, window.resets_at?);
            let length = end.duration_since(start).ok()?;
            let left = end.duration_since(now).ok().filter(|left| !left.is_zero())?;
            let time = (left.as_secs_f64() / length.as_secs_f64()).min(1.0);
            Some((length, (time / (1.0 - window.used)).clamp(PACE.0, PACE.1)))
        })
        .collect();
    paces.sort_by_key(|(length, _)| Reverse(*length));
    let mut paces = paces.into_iter().map(|(_, pace)| pace);
    paces.next().unwrap_or(1.0) * paces.map(|pace| pace.powf(NUDGE)).product::<f64>()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use slopfarm_upstream::Dialect;

    use super::*;
    use crate::secret::Watched;

    /// A window of `hours` at `now`, `through` of its time gone and `used` of it used.
    fn window(now: SystemTime, hours: u64, through: f64, used: f64) -> Window {
        let length = Duration::from_secs(hours * 60 * 60);
        let mut window = Dialect::Exa.credit(0.0, now).unwrap();
        window.starts_at = now.checked_sub(length.mul_f64(through));
        window.resets_at = window.starts_at.map(|start| start + length);
        window.used = used;
        window
    }

    #[test]
    fn a_plan_costs_more_the_faster_its_windows_are_used() {
        let now = UNIX_EPOCH + Duration::from_secs(1_796_500_000);
        let month = |through, used| window(now, 30 * 24, through, used);
        let pace = |windows: &[Window]| (pace(windows, now) * 100.0).round() / 100.0;
        // The share of the time left over the share of the allowance left, from 0.1 to 10.
        for (through, used, paced) in [
            (0.1, 0.0, 0.9),
            (0.5, 0.3, 0.71),
            (0.5, 0.7, 1.67),
            (0.9, 0.3, 0.14),
            (0.2, 0.9, 8.0),
            (0.99, 0.0, 0.1),
            (0.0, 0.999, 10.0),
        ] {
            assert_eq!(pace(&[month(through, used)]), paced, "{through} through, {used} used");
        }
        // The month counts in full, 5 hours used fast only nudge: 8 to the power of 0.1 is
        // 1.23.
        assert_eq!(pace(&[window(now, 5, 0.2, 0.9), month(0.5, 0.3)]), 0.88);
        let mut unknown = month(0.5, 0.7);
        unknown.starts_at = None;
        assert_eq!(pace(&[unknown]), 1.0, "no start, no pace");
        assert_eq!(pace(&[]), 1.0);
    }

    #[test]
    fn a_request_costs_its_cached_input_and_an_average_answer_at_the_pace_of_a_plan() {
        let now = UNIX_EPOCH + Duration::from_secs(1_796_500_000);
        let price = Price {
            input: 2.0,
            output: 10.0,
            cached_input: Some(0.2),
        };
        let offer = Offer {
            model: "kimi-k3.1-pro".into(),
            context: None,
            price: Some(price),
            efforts: None,
            plan_share: Some(1.0 / 6.0),
            lacks: Vec::new(),
        };
        let fast = [window(now, 30 * 24, 0.5, 0.7)];
        let mut plan = Cost::new(&offer, false, 1.0, None);
        plan.answer = 1_000.0;
        // 300,000 tokens at 0.2 USD a million and 1,000 at 10, a sixth of that on the plan.
        let quote = plan.quote(300_000, &fast, now);
        let usd = (0.06 + 0.01) / 6.0;
        assert!((quote.usd.unwrap() - usd).abs() < 1e-12, "{quote:?}");
        assert!((quote.paced().unwrap() - usd * 5.0 / 3.0).abs() < 1e-12, "{quote:?}");

        let mut usage = Cost::new(
            &Offer {
                plan_share: None,
                ..offer
            },
            false,
            2.0,
            None,
        );
        usage.answer = 1_000.0;
        let quote = usage.quote(300_000, &fast, now);
        assert_eq!((usage.tier, quote.pace), (Tier::Usage, None), "paid by use: no pace");
        assert!((quote.paced().unwrap() - 0.14).abs() < 1e-12, "{quote:?}");
    }

    /// A MiniMax plan counts its models at the shares seen live; paid by use, at their
    /// API prices.
    #[test]
    fn plan_shares_are_the_dialects() {
        let client = slopfarm_upstream::Client::new("http://127.0.0.1:9/v1").unwrap();
        let mut provider = Provider {
            name: "minimax".into(),
            dialect: Dialect::MiniMax,
            multiplier: CostMultiplier::default(),
            plan: true,
            plan_price: Some(55.0),
            client: Watched::new(Vec::new(), move |_| Ok(client.clone())).unwrap(),
            models: Default::default(),
        };
        assert_eq!(plan_share(&provider, "MiniMax-M4"), Some(0.45));
        assert_eq!(plan_share(&provider, "MiniMax-M3"), None, "no share known");
        provider.plan = false;
        assert_eq!(plan_share(&provider, "MiniMax-M4"), None);
    }

    #[test]
    fn costs_come_from_the_provider_or_the_price_times_their_multiplier() {
        let usage: Usage = serde_json::from_value(serde_json::json!({
            "prompt_tokens": 1_000_000, "completion_tokens": 100_000,
            "prompt_tokens_details": {"cached_tokens": 400_000}
        }))
        .unwrap();
        let price = Price {
            input: 3.0,
            output: 15.0,
            cached_input: Some(0.3),
        };
        let multiplier = CostMultiplier {
            estimated: 0.5,
            reported: 2.0,
        };
        let pricing = Pricing {
            price: Some(price),
            reports: true,
            multiplier: CostMultiplier::default(),
        };
        let estimated = 0.6 * 3.0 + 0.4 * 0.3 + 0.1 * 15.0;
        let usd = pricing.cost(&usage).unwrap();
        assert!((usd - estimated).abs() < 1e-9, "{usd}");
        assert!(!pricing.reported(&usage));
        let usd = Pricing { multiplier, ..pricing }.cost(&usage).unwrap();
        assert!((usd - estimated * 0.5).abs() < 1e-9, "{usd}");
        assert_eq!(Pricing::default().cost(&usage), None);

        let mut reported = usage;
        reported.cost = Some(0.42);
        assert_eq!(pricing.cost(&reported), Some(0.42), "the provider knows best");
        assert!(pricing.reported(&reported));
        assert_eq!(Pricing { multiplier, ..pricing }.cost(&reported), Some(0.84));
        let silent = Pricing {
            reports: false,
            ..pricing
        };
        let usd = silent.cost(&reported).unwrap();
        assert!(
            (usd - estimated).abs() < 1e-9,
            "a provider that reports no costs: {usd}"
        );
        assert!(!silent.reported(&reported));
    }
}
