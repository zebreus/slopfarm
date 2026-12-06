//! What requests cost: as the provider reports it, else estimated from the price of the
//! model, which the configuration sets or the provider publishes.

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use slopfarm_types::Usage;
use slopfarm_upstream::Dialect;

use crate::config::{Config, CostMultiplier, Price, matches};

/// The prices that providers publish, by dialect, then by patterns of models.
static PUBLISHED: LazyLock<HashMap<Dialect, BTreeMap<String, Price>>> =
    LazyLock::new(|| toml::from_str(include_str!("prices.toml")).expect("prices.toml is valid"));

/// The price of `name` among prices by patterns of names: its own, else that of the
/// longest pattern that matches.
fn lookup<'a>(prices: &'a BTreeMap<String, Price>, name: &str) -> Option<&'a Price> {
    prices.get(name).or_else(|| {
        prices
            .iter()
            .filter(|(pattern, _)| matches(pattern, name))
            .max_by_key(|(pattern, _)| pattern.len())
            .map(|(_, price)| price)
    })
}

/// Prices by patterns of `<provider>/<model>`, as configured.
#[derive(Debug, Clone, Default)]
pub(crate) struct Prices(pub(crate) BTreeMap<String, Price>);

impl Prices {
    /// The price of a provider's model: as configured, else as the provider publishes it.
    pub(crate) fn of(&self, provider: &str, dialect: Dialect, model: &str) -> Option<Price> {
        lookup(&self.0, &format!("{provider}/{model}"))
            .or_else(|| lookup(PUBLISHED.get(&dialect)?, model))
            .copied()
    }
}

/// How the requests to a provider's model count against budgets.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Pricing {
    pub(crate) price: Option<Price>,
    pub(crate) multiplier: CostMultiplier,
}

impl Pricing {
    /// What a request cost in USD, times its multiplier: as the provider reports it,
    /// else estimated from the price.
    pub(crate) fn cost(&self, usage: &Usage) -> Option<f64> {
        if let Some(cost) = usage.cost {
            return Some(cost * self.multiplier.reported);
        }
        Some(self.price?.estimate(usage) * self.multiplier.estimated)
    }
}

impl Price {
    /// What the tokens of a request cost at this price, in USD.
    pub(crate) fn estimate(&self, usage: &Usage) -> f64 {
        let cached = usage
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens)
            .unwrap_or(0)
            .min(usage.prompt_tokens);
        let usd = |per_million: f64, tokens: u64| per_million * tokens as f64 / 1e6;
        usd(self.input, usage.prompt_tokens - cached)
            + usd(self.cached_input.unwrap_or(self.input), cached)
            + usd(self.output, usage.completion_tokens)
    }
}

/// A price as it applies to models of a provider.
#[derive(Debug, Clone, PartialEq)]
pub struct ListedPrice {
    /// A pattern of `<provider>/<model>`, such as `ollama/*`.
    pub pattern: String,
    pub price: Price,
    /// Whether the provider publishes the price, rather than the configuration setting it.
    pub published: bool,
}

impl Config {
    /// The prices that apply: the configured ones, then those that the providers
    /// publish for models without a configured price.
    pub fn price_list(&self) -> Vec<ListedPrice> {
        let configured = self.prices.iter().map(|(pattern, price)| ListedPrice {
            pattern: pattern.clone(),
            price: *price,
            published: false,
        });
        let published = self
            .providers
            .iter()
            .filter_map(|(name, provider)| Some((name, PUBLISHED.get(&provider.dialect())?)))
            .flat_map(|(name, prices)| {
                prices.iter().map(move |(model, price)| ListedPrice {
                    pattern: format!("{name}/{model}"),
                    price: *price,
                    published: true,
                })
            })
            .filter(|listed| lookup(&self.prices, &listed.pattern).is_none());
        configured.chain(published).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Source;

    fn price(input: f64) -> Price {
        Price {
            input,
            output: 0.0,
            cached_input: None,
        }
    }

    #[test]
    fn published_prices_are_whole() {
        assert!(!PUBLISHED.is_empty());
        for (dialect, prices) in PUBLISHED.iter() {
            for (model, price) in prices {
                assert!(price.input > 0.0 && price.output > 0.0, "{dialect} {model}");
                assert!(price.cached_input.is_none_or(|c| c < price.input), "{dialect} {model}");
            }
        }
    }

    #[test]
    fn the_most_specific_configured_price_counts_before_the_published_one() {
        let prices = Prices(BTreeMap::from([
            ("openrouter/*".to_owned(), price(1.0)),
            ("openrouter/anthropic/*".to_owned(), price(2.0)),
            ("openrouter/anthropic/claude".to_owned(), price(3.0)),
            ("plan/MiniMax-M4".to_owned(), price(0.1)),
        ]));
        let of = |provider, dialect, model| prices.of(provider, dialect, model).map(|p| p.input);
        assert_eq!(of("openrouter", Dialect::OpenRouter, "anthropic/claude"), Some(3.0));
        assert_eq!(of("openrouter", Dialect::OpenRouter, "anthropic/other"), Some(2.0));
        assert_eq!(of("openrouter", Dialect::OpenRouter, "mistral/x"), Some(1.0));
        assert_eq!(of("ollama", Dialect::Ollama, "x"), None);
        assert_eq!(of("mm", Dialect::MiniMax, "MiniMax-M4"), Some(0.8), "published");
        assert_eq!(of("mm", Dialect::MiniMax, "MiniMax-M2"), None, "no longer listed");
        assert_eq!(of("plan", Dialect::MiniMax, "MiniMax-M4"), Some(0.1), "configured");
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
            multiplier: CostMultiplier::default(),
        };
        let estimated = 0.6 * 3.0 + 0.4 * 0.3 + 0.1 * 15.0;
        let usd = pricing.cost(&usage).unwrap();
        assert!((usd - estimated).abs() < 1e-9, "{usd}");
        let usd = Pricing { multiplier, ..pricing }.cost(&usage).unwrap();
        assert!((usd - estimated * 0.5).abs() < 1e-9, "{usd}");
        assert_eq!(Pricing::default().cost(&usage), None);

        let mut reported = usage;
        reported.cost = Some(0.42);
        assert_eq!(pricing.cost(&reported), Some(0.42), "the provider knows best");
        assert_eq!(Pricing { multiplier, ..pricing }.cost(&reported), Some(0.84));
    }

    #[test]
    fn the_price_list_has_what_applies() {
        let config = Config::parse(
            r#"
            [providers.mm]
            base_url = "https://api.minimax.io/v1"
            [providers.local]
            base_url = "http://127.0.0.1:11434/v1"
            [prices]
            "mm/MiniMax-M4" = { input = 0.1, output = 0.2 }
            "local/*" = { input = 0, output = 0 }
            "#,
            Source::Builtin,
        )
        .unwrap();
        let list: Vec<_> = config
            .price_list()
            .into_iter()
            .map(|l| (l.pattern, l.price.input, l.published))
            .collect();
        assert_eq!(
            list,
            [
                ("local/*".to_owned(), 0.0, false),
                ("mm/MiniMax-M4".to_owned(), 0.1, false),
                ("mm/MiniMax-M3".to_owned(), 0.3, true),
                ("mm/MiniMax-M3.1-Flash".to_owned(), 0.15, true),
            ]
        );
    }
}
