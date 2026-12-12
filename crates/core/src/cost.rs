//! What requests cost. [`Prices`] finds what a provider's model costs and its share of a
//! plan; [`Pricing`] holds that, with how the provider is paid, for budgets and routing.
//!
//! Budgets count what an answer cost: as its provider reports it, else estimated from the
//! price, at the model's share of a plan. Routing compares what a request is expected to
//! cost on each candidate, as budgets would count it: its input at the price of cached
//! input, since requests go where their start is cached, and an answer as long as the
//! model's answers on average, at the price of output; at Artificial Analysis's price where
//! slopfarm knows none, a guess that budgets never make; on a plan, times the plan's pace.
//!
//! A plan's pace is how fast its windows are used for how fast they pass: of each window
//! that limits the model, the share of its time that is left over the share of its
//! allowance that is left, from 0.1 to 10. Below 1, the window would not be used up at this
//! rate, and what it leaves is paid for all the same; above 1, it runs out before it
//! resets. The longest window counts in full. The shorter ones, which limit bursts, only
//! nudge: their pace to the power of 0.1, from 0.79 to 1.26.
//!
//! A model counts its plan's pace to a power that grows with its price of uncached input:
//! 0.3 at 0.1 USD per million tokens or less, 1.3 at 1.50 USD or more, by doublings of the
//! price in between. A plan that would leave some of its allowance unused so makes its
//! dearer, better models cheaper by more than its cheap ones, and the allowance goes to
//! better answers, not only to more of them; a plan that would run out saves it on its
//! cheap ones. At a pace of 0.1, a model at 0.1 USD counts half its cost, one at 1.50 USD
//! a twentieth.

mod prices;

use std::cmp::Reverse;
use std::time::SystemTime;

use slopfarm_types::Usage;
use slopfarm_upstream::{Price, Window};

pub(crate) use self::prices::Prices;
pub use self::prices::{FetchedPrices, ListedPrice, ProviderPrices};
use crate::config::CostMultiplier;

/// The least and the most that a window's pace counts.
const PACE: (f64, f64) = (0.1, 10.0);
/// How much the shorter windows of a plan count: their pace to this power.
const NUDGE: f64 = 0.1;
/// The power to which a model counts its plan's pace at a price of input in USD per
/// million tokens: at the cheap one and below, and at the dear one and above.
const CHEAP: (f64, f64) = (0.1, 0.3);
const DEAR: (f64, f64) = (1.5, 1.3);

/// How the requests to a provider's model are paid, as [`Prices`] finds it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Pricing {
    /// What a million tokens cost, in USD; `None` if slopfarm knows no price.
    pub(crate) price: Option<Price>,
    /// What a USD at that price counts against a plan, for a model with a share of one.
    pub(crate) share: Option<f64>,
    /// Whether the provider is paid by a subscription.
    pub(crate) plan: bool,
    /// Whether the provider's answers report what they cost.
    pub(crate) reports: bool,
    pub(crate) multiplier: CostMultiplier,
    /// Artificial Analysis's price of the model, at which routing guesses what requests
    /// cost without a price.
    pub(crate) guess: Option<Price>,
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

impl Pricing {
    /// Free at a price of 0, else on a plan if the provider is or the model has a share of
    /// one.
    pub fn tier(&self) -> Tier {
        match self.price {
            Some(price) if price.free() => Tier::Free,
            _ if self.plan || self.share.is_some() => Tier::Plan,
            _ => Tier::Usage,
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
    /// reports it, else as [estimated](Self::estimate). A relay may pass on the cost of its
    /// own provider, which is not what it bills.
    pub(crate) fn cost(&self, usage: &Usage) -> Option<f64> {
        match usage.cost {
            Some(cost) if self.reported(usage) => Some(cost * self.multiplier.reported),
            _ => Some(self.estimate(usage)? * self.multiplier.estimated),
        }
    }

    /// What a request cost in USD by its tokens at the price, at the model's share of a
    /// plan, which is what it used of the plan; `None` without a price.
    pub(crate) fn estimate(&self, usage: &Usage) -> Option<f64> {
        Some(self.price?.estimate(usage) * self.share.unwrap_or(1.0))
    }

    /// What a million tokens would count against budgets, in USD: at the price, else at
    /// the guess, at the model's share of a plan, times the multiplier of the costs that
    /// its answers report, or else of those estimated; `None` without either price.
    pub fn rates(&self) -> Option<Price> {
        let multiplier = match self.reports {
            true => self.multiplier.reported,
            false => self.multiplier.estimated,
        };
        let factor = self.share.unwrap_or(1.0) * multiplier;
        (self.price.or(self.guess)).map(|price| Price {
            input: price.input * factor,
            output: price.output * factor,
            cached_input: price.cached_input.map(|cached| cached * factor),
        })
    }

    /// What a request with `tokens` of input, at the price of cached input or not, and an
    /// answer of `answer` tokens is expected to cost, with the windows that limit the target
    /// as they stand `now`.
    pub(crate) fn quote(&self, tokens: u64, cached: bool, answer: f64, windows: &[Window], now: SystemTime) -> Quote {
        let power = (self.price.or(self.guess)).map_or(1.0, |price| power(price.input));
        let input = |rates: Price| if cached { rates.cached() } else { rates.input };
        Quote {
            usd: (self.rates()).map(|rates| (tokens as f64 * input(rates) + answer * rates.output) / 1e6),
            pace: (self.tier() == Tier::Plan).then(|| pace(windows, now).powf(power)),
        }
    }
}

/// What a request is expected to cost on a target.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quote {
    /// What it would count against budgets, in USD; `None` without rates.
    pub usd: Option<f64>,
    /// The pace of the target's plan, to a power that grows with the model's price;
    /// `None` off a plan.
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
pub(crate) fn pace(windows: &[Window], now: SystemTime) -> f64 {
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

/// The power to which a model at this price of input, in USD per million tokens, counts
/// its plan's pace: from 0.3 at 0.1 USD or less to 1.3 at 1.50 USD or more, by doublings of
/// the price in between.
fn power(input: f64) -> f64 {
    let at = ((input / CHEAP.0).log2() / (DEAR.0 / CHEAP.0).log2()).clamp(0.0, 1.0);
    CHEAP.1 + (DEAR.1 - CHEAP.1) * at
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use slopfarm_upstream::Dialect;

    use super::*;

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
        let plan = Pricing {
            price: Some(Price {
                input: 2.0,
                output: 10.0,
                cached_input: Some(0.2),
            }),
            share: Some(1.0 / 6.0),
            ..Pricing::default()
        };
        let fast = [window(now, 30 * 24, 0.5, 0.7)];
        // 300,000 tokens at 0.2 USD a million and 1,000 at 10, a sixth of that on the plan,
        // at its pace of 5/3 to the power of 1.3 for a model at 2 USD: 1.94.
        let quote = plan.quote(300_000, true, 1_000.0, &fast, now);
        let usd = (0.06 + 0.01) / 6.0;
        assert!((quote.usd.unwrap() - usd).abs() < 1e-12, "{quote:?}");
        assert!((quote.paced().unwrap() - usd * 1.9427).abs() < 1e-6, "{quote:?}");

        let usage = Pricing {
            share: None,
            multiplier: CostMultiplier {
                estimated: 2.0,
                reported: 1.0,
            },
            ..plan
        };
        let quote = usage.quote(300_000, true, 1_000.0, &fast, now);
        assert_eq!((usage.tier(), quote.pace), (Tier::Usage, None), "paid by use: no pace");
        assert!((quote.paced().unwrap() - 0.14).abs() < 1e-12, "{quote:?}");
        let reports = Pricing { reports: true, ..usage };
        assert!((reports.quote(300_000, true, 1_000.0, &[], now).usd.unwrap() - 0.07).abs() < 1e-12);

        let guessed = Pricing {
            price: None,
            guess: usage.price,
            ..usage
        };
        assert_eq!(guessed.quote(300_000, true, 1_000.0, &[], now), quote, "at the guess");
        assert!(guessed.costless(), "which budgets never count");
    }

    #[test]
    fn a_dearer_model_counts_its_plans_pace_more() {
        // 0.3 at 0.1 USD a million tokens of input and less, 1.3 at 1.50 and more, by
        // doublings of the price in between: 0.8 halfway, at 0.39 USD.
        let halfway = (0.1f64 * 1.5).sqrt();
        for (input, expected) in [(0.0, 0.3), (0.1, 0.3), (halfway, 0.8), (1.5, 1.3), (50.0, 1.3)] {
            assert!((power(input) - expected).abs() < 1e-12, "{input}");
        }
        // A month nearly gone with nothing used counts at 0.1: a model at 0.1 USD at half
        // its cost, one at 1.50 USD at a twentieth. One used up at once counts at 10: twice
        // and 20 times.
        let now = UNIX_EPOCH + Duration::from_secs(1_796_500_000);
        let pace = |input, windows: &[Window]| {
            let price = Price {
                input,
                output: input * 5.0,
                cached_input: None,
            };
            let plan = Pricing {
                price: Some(price),
                plan: true,
                ..Pricing::default()
            };
            plan.quote(1_000, true, 100.0, windows, now).pace.unwrap()
        };
        for (through, used, cheap, dear) in [(0.99, 0.0, 0.5, 0.05), (0.0, 0.999, 2.0, 20.0)] {
            let month = [window(now, 30 * 24, through, used)];
            for (input, expected) in [(0.1, cheap), (1.5, dear)] {
                let paced = pace(input, &month);
                assert!((paced / expected - 1.0).abs() < 0.01, "{input} USD: {paced}");
            }
        }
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
            ..Pricing::default()
        };
        let estimated = 0.6 * 3.0 + 0.4 * 0.3 + 0.1 * 15.0;
        let usd = pricing.cost(&usage).unwrap();
        assert!((usd - estimated).abs() < 1e-9, "{usd}");
        assert!(!pricing.reported(&usage));
        let usd = Pricing { multiplier, ..pricing }.cost(&usage).unwrap();
        assert!((usd - estimated * 0.5).abs() < 1e-9, "{usd}");
        let usd = Pricing {
            share: Some(0.25),
            ..pricing
        }
        .cost(&usage)
        .unwrap();
        assert!((usd - estimated * 0.25).abs() < 1e-9, "at its share of a plan: {usd}");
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
