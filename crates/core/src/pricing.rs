//! What requests cost: as the provider reports it, else estimated from the price of the
//! model, which the configuration sets or the provider publishes; for a plan with a
//! price, at the share of it that slopfarm learns from the provider's windows.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use slopfarm_types::{PromptTokensDetails, Usage};
use slopfarm_upstream::{Dialect, ModelLeft, Price, Window};

use crate::cache::{Cache, Fetch, Latest};
use crate::config::{Config, CostMultiplier, matches};
use crate::gateway::Provider;
use crate::journal::Store;
use crate::lock;

/// The prices that providers publish, by dialect, then by patterns of models.
static PUBLISHED: LazyLock<HashMap<Dialect, BTreeMap<String, Price>>> =
    LazyLock::new(|| toml::from_str(include_str!("prices.toml")).expect("prices.toml is valid"));

/// How long prices fetched from a provider count as current.
const CURRENT: Duration = Duration::from_secs(600);
/// How long after a failed fetch the prices are fetched again.
const RETRY: Duration = Duration::from_secs(60);
/// How long the first request to a provider waits for its prices.
const WAIT: Duration = Duration::from_secs(10);
/// How much of a window must be used before slopfarm learns from it what the window
/// holds: with whole percents, to within a tenth.
const LEARNED: f64 = 0.05;
/// An average month.
const MONTH: Duration = Duration::from_secs(2_629_800);

/// What a request to a provider's model counts against its plans per USD of its API price,
/// as its dialect knows it.
fn known_share(provider: &Provider, model: &str) -> Option<f64> {
    let shares = provider.dialect.plan_shares();
    shares.iter().find(|(name, _)| *name == model).map(|(_, share)| *share)
}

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

/// The windows of a provider's plan, by name: their length and, once learned, what they
/// hold in USD of the plan at the shares that the provider's dialect knows.
type Held = BTreeMap<String, (Duration, Option<f64>)>;

/// The prices of the providers' models.
#[derive(Debug, Clone)]
pub(crate) struct Prices {
    /// By patterns of `<provider>/<model>`, as configured.
    configured: BTreeMap<String, Price>,
    fetched: FetchedPrices,
    held: Arc<Mutex<HashMap<Arc<str>, Held>>>,
    store: Store,
}

impl Prices {
    /// The configured prices, and those that the providers publish, kept in `store` and
    /// read from it at once.
    pub(crate) async fn new<'a>(
        configured: BTreeMap<String, Price>,
        providers: impl Iterator<Item = &'a Arc<Provider>>,
        store: Store,
    ) -> Self {
        Self {
            configured,
            fetched: FetchedPrices::new(providers, store.clone()).await,
            held: Arc::default(),
            store,
        }
    }

    /// The price of a provider's model, by the name the provider prices it under: as
    /// configured, else as the provider publishes it for its key, else as slopfarm knows
    /// the provider publishes it.
    fn of(&self, provider: &str, dialect: Dialect, model: &str) -> Option<Price> {
        let model = dialect.priced_as(model);
        (lookup(&self.configured, &format!("{provider}/{model}")).copied())
            .or_else(|| self.fetched.get(provider, model))
            .or_else(|| lookup(PUBLISHED.get(&dialect)?, model).copied())
    }

    /// How the requests to a provider's model count against budgets: costs estimated from
    /// prices at the model's share of the provider's plan, if slopfarm knows one.
    pub(crate) fn pricing(&self, provider: &Provider, model: &str) -> Pricing {
        let share = self.plan_share(provider, model).unwrap_or(1.0);
        Pricing {
            price: self.of(&provider.name, provider.dialect, model),
            reports: provider.dialect.reports_costs(),
            multiplier: CostMultiplier {
                estimated: provider.multiplier.estimated * share,
                ..provider.multiplier
            },
        }
    }

    /// What a request to a model counts against its provider's plan, in USD of the plan per
    /// USD of its API price, where the provider publishes no allowance: the share that its
    /// dialect knows, times the plan's price for as much of a month as its longest window
    /// lasts, over what that window holds at the known shares, once slopfarm learned it.
    /// That makes the share right whatever the plan's tier, and keeps it so when the
    /// provider changes its limits.
    pub(crate) fn plan_share(&self, provider: &Provider, model: &str) -> Option<f64> {
        let known = known_share(provider, model).filter(|_| provider.plan)?;
        let held = lock(&self.held);
        let windows = held.get(&provider.name).into_iter().flat_map(BTreeMap::values);
        Some(match (provider.plan_price, windows.max_by_key(|(length, _)| *length)) {
            (Some(price), Some((length, Some(holds)))) => known * price * length.div_duration_f64(MONTH) / holds,
            _ => known,
        })
    }

    /// What a provider's windows leave of each model that its dialect knows a share of, at
    /// its API price, as far as slopfarm learned what the windows hold.
    pub(crate) fn left(&self, provider: &Provider, windows: &[Window]) -> Vec<ModelLeft> {
        let held = lock(&self.held);
        let Some(held) = held.get(&provider.name) else {
            return Vec::new();
        };
        (provider.dialect.plan_shares().iter())
            .filter_map(|(model, share)| {
                (windows.iter())
                    .filter(|window| window.limits(model))
                    .filter_map(|window| {
                        let holds = held.get(&window.name)?.1?;
                        Some(((1.0 - window.used) * holds / share, &window.name))
                    })
                    .min_by(|(a, _), (b, _)| a.total_cmp(b))
                    .map(|(usd, window)| ModelLeft {
                        model: (*model).into(),
                        usd,
                        window: window.clone(),
                    })
            })
            .collect()
    }

    /// Learns what the windows of a provider's plan hold from limits just read, where its
    /// dialect knows the shares of the plan that its models take: of each window that says
    /// when it began and is used to [`LEARNED`] or more, what slopfarm spent in it, over the
    /// share of the window that is used. What the key was used for past slopfarm counts
    /// too, which makes requests look dearer. What was learned last stays while a window is
    /// used too little.
    pub(crate) async fn learn(&self, provider: &Provider, windows: &[Window]) {
        if !provider.plan || provider.dialect.plan_shares().is_empty() {
            return;
        }
        for window in windows {
            let (Some(start), Some(end)) = (window.starts_at, window.resets_at) else {
                continue;
            };
            let spent = match window.used >= LEARNED {
                true => self.spent(provider, window, start).await,
                false => None,
            };
            let length = end.duration_since(start).unwrap_or_default();
            let mut held = lock(&self.held);
            let windows = held.entry(provider.name.clone()).or_default();
            let learned = windows.entry(window.name.clone()).or_insert((length, None));
            *learned = (length, spent.map(|usd| usd / window.used).or(learned.1));
        }
    }

    /// What slopfarm spent at a provider since `start` on the models that a window limits,
    /// at API prices, each model at its known share of the plan; none if the share of one
    /// is not known.
    async fn spent(&self, provider: &Provider, window: &Window, start: SystemTime) -> Option<f64> {
        let spent = self.store.spent(&provider.name, start).await.ok()?;
        let limited = spent.iter().filter(|totals| window.limits(&totals.model));
        let usd = limited.map(|totals| {
            let usage = Usage {
                prompt_tokens: totals.prompt_tokens,
                completion_tokens: totals.completion_tokens,
                prompt_tokens_details: Some(PromptTokensDetails {
                    cached_tokens: totals.cached_tokens,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let price = self.of(&provider.name, provider.dialect, &totals.model);
            Some(price?.estimate(&usage) * known_share(provider, &totals.model)?)
        });
        usd.sum::<Option<f64>>().filter(|usd| *usd > 0.0)
    }

    /// The prices that providers publish for their keys.
    pub(crate) fn fetched(&self) -> &FetchedPrices {
        &self.fetched
    }
}

/// The prices that providers publish for their keys, such as OpenLux. They are fetched
/// at the first request to the provider, which waits for them unless they are stored
/// from before, and again in the background once they are 10 minutes old while the
/// provider is used. A failed fetch keeps the prices fetched before, and is tried again
/// after a minute.
#[derive(Debug, Clone)]
pub struct FetchedPrices(Arc<Lists>);

/// A provider's prices by model.
type PriceList = Arc<BTreeMap<String, Price>>;

#[derive(Debug)]
struct Lists {
    /// Where each provider's list is stored as fetched last.
    store: Store,
    /// The lists of the providers that publish prices, by provider.
    lists: HashMap<Arc<str>, Arc<Cache<PriceList>>>,
}

/// The prices that a provider publishes for its key, as fetched last.
#[derive(Debug, Clone)]
pub struct ProviderPrices {
    pub provider: String,
    /// When they were fetched, and the prices by model; `None` before a fetch succeeded.
    pub prices: Option<(SystemTime, PriceList)>,
    /// Why the latest fetch failed, if it did.
    pub error: Option<String>,
}

impl FetchedPrices {
    /// The lists of the providers that publish prices, as stored last.
    async fn new<'a>(providers: impl Iterator<Item = &'a Arc<Provider>>, store: Store) -> Self {
        let stored = store.lists::<BTreeMap<String, Price>>("price_lists").await;
        let mut stored = stored.unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read the stored price lists");
            HashMap::new()
        });
        let lists = (providers.filter(|p| p.dialect.publishes_prices()))
            .map(|provider| {
                let list = stored
                    .remove(&*provider.name)
                    .map(|(at, prices)| (at, Arc::new(prices)));
                let due = list.as_ref().map_or(UNIX_EPOCH, |(at, _)| *at + CURRENT);
                (provider.name.clone(), Cache::new(list, due))
            })
            .collect();
        Self(Arc::new(Lists { store, lists }))
    }

    /// Fetches the prices of a provider that publishes them, if they are not current: in
    /// the background, or, while it has none yet, waiting for them.
    pub(crate) async fn ready(&self, provider: &Arc<Provider>) {
        if let Some(list) = self.0.lists.get(&provider.name) {
            list.wait(|_| fetch(provider.clone(), self.0.store.clone()), WAIT).await;
        }
    }

    /// The price of a model as its provider published it last.
    fn get(&self, provider: &str, model: &str) -> Option<Price> {
        let (_, prices) = self.0.lists.get(provider)?.latest().value?;
        prices.get(model).copied()
    }

    /// Why a provider that publishes prices has none for a model, for an error.
    pub(crate) fn missing(&self, provider: &str) -> String {
        let Latest { value, error } = (self.0.lists.get(provider)).map_or(
            Latest {
                value: None,
                error: None,
            },
            |list| list.latest(),
        );
        if value.is_some() {
            let failed = error.map_or(String::new(), |e| format!(" (its latest fetch failed: {e})"));
            format!("the price list of {provider} has no price for it; give it one under [prices]{failed}")
        } else if let Some(error) = error {
            format!("the price list of {provider} could not be fetched: {error}")
        } else {
            format!("the price list of {provider} has not come yet")
        }
    }

    /// What each provider that publishes prices published last, for the dashboard.
    pub fn status(&self) -> Vec<ProviderPrices> {
        let mut status: Vec<_> = (self.0.lists.iter())
            .map(|(provider, list)| {
                let Latest { value, error } = list.latest();
                ProviderPrices {
                    provider: provider.to_string(),
                    prices: value,
                    error,
                }
            })
            .collect();
        status.sort_by(|a, b| a.provider.cmp(&b.provider));
        status
    }
}

/// Fetches a provider's prices, and stores them.
async fn fetch(provider: Arc<Provider>, store: Store) -> Fetch<PriceList> {
    let fetched = provider.client.get().prices().await.map_err(|e| e.to_string());
    if let Ok(prices) = &fetched
        && let Err(error) = (store.save_list("price_lists", &provider.name, SystemTime::now(), prices)).await
    {
        tracing::warn!(%error, provider = %provider.name, "cannot store the price list");
    }
    Fetch {
        next: if fetched.is_ok() { CURRENT } else { RETRY },
        value: fetched.map(Arc::new),
    }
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
    /// Whether slopfarm cannot tell what a request costs: without a price, from a provider
    /// that reports no costs.
    pub(crate) fn costless(&self) -> bool {
        self.price.is_none() && !self.reports
    }

    /// What a request cost in USD, times its multiplier: as a provider that reports costs
    /// reports it, else estimated from the price. A relay may pass on the cost of its own
    /// provider, which is not what it bills.
    pub(crate) fn cost(&self, usage: &Usage) -> Option<f64> {
        match usage.cost.filter(|_| self.reports) {
            Some(cost) => Some(cost * self.multiplier.reported),
            None => Some(self.price?.estimate(usage) * self.multiplier.estimated),
        }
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
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use super::*;
    use crate::config::Source;
    use crate::journal::Store;
    use crate::secret::Watched;

    fn price(input: f64) -> Price {
        Price {
            input,
            output: 0.0,
            cached_input: None,
        }
    }

    /// OpenLux, whose price list fails while `down` is set; counts the fetches.
    async fn openlux(down: Arc<AtomicBool>, fetches: Arc<AtomicU32>) -> Arc<Provider> {
        use axum::routing::get;
        let list = move || async move {
            fetches.fetch_add(1, Ordering::Relaxed);
            let list = serde_json::json!({"data": [{"model_name": "m", "model_ratio": 1, "completion_ratio": 2,
                "enable_groups": ["g"]}], "group_ratio": {"g": 0.5}});
            match down.load(Ordering::Relaxed) {
                true => Err(axum::http::StatusCode::SERVICE_UNAVAILABLE),
                false => Ok(axum::Json(list)),
            }
        };
        let groups = || async { axum::Json(serde_json::json!({"group": "g"})) };
        let router = axum::Router::new()
            .route("/api/pricing", get(list))
            .route("/v1/dashboard/billing/subscription", get(groups));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = slopfarm_upstream::Client::new(&base)
            .unwrap()
            .with_dialect(Dialect::OpenLux);
        Arc::new(Provider {
            name: "lux".into(),
            dialect: Dialect::OpenLux,
            multiplier: CostMultiplier::default(),
            plan: false,
            plan_price: None,
            client: Watched::new(Vec::new(), move |_| Ok(client.clone())).unwrap(),
        })
    }

    /// A MiniMax plan counts its models at the shares seen live until slopfarm learned what
    /// its longest window holds, never at a shorter window: the week caps the 5 hours.
    #[tokio::test]
    async fn plan_shares_follow_the_longest_window_once_learned() {
        let store = Store::open(&crate::temp_dir().join("db")).await.unwrap();
        let prices = Prices::new(BTreeMap::new(), std::iter::empty(), store).await;
        let client = slopfarm_upstream::Client::new("http://127.0.0.1:9/v1").unwrap();
        let provider = Provider {
            name: "minimax".into(),
            dialect: Dialect::MiniMax,
            multiplier: CostMultiplier::default(),
            plan: true,
            plan_price: Some(55.0),
            client: Watched::new(Vec::new(), move |_| Ok(client.clone())).unwrap(),
        };
        let learned = |window: &str, hours: u64, holds: Option<f64>| {
            let mut held = lock(&prices.held);
            let windows = held.entry("minimax".into()).or_default();
            windows.insert(window.into(), (Duration::from_secs(hours * 3600), holds));
        };
        let share = |model| (prices.plan_share(&provider, model)).map(|share| (share * 1000.0).round() / 1000.0);

        assert_eq!(share("MiniMax-M4"), Some(0.45));
        learned("5 hours", 5, Some(1.0));
        learned("week", 168, None);
        assert_eq!(share("MiniMax-M4"), Some(0.45), "the week is not learned yet");
        // A week is 0.23 of a month: 12.65 USD of the plan, and it holds half that.
        learned("week", 168, Some(55.0 * 0.23 / 2.0));
        assert_eq!(share("MiniMax-M4"), Some(0.9));
        assert_eq!(share("MiniMax-M3.1-Flash"), Some(0.194));
        assert_eq!(share("MiniMax-M3"), None, "no share known");
    }

    #[tokio::test]
    async fn fetched_prices_outlast_failures_and_restarts() {
        let (down, fetches) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicU32::new(0)));
        let provider = openlux(down.clone(), fetches.clone()).await;
        let store = Store::open(&crate::temp_dir().join("db")).await.unwrap();
        let prices = Prices::new(BTreeMap::new(), std::iter::once(&provider), store.clone()).await;
        let (fetched, input) = (prices.fetched(), || {
            prices.of("lux", Dialect::OpenLux, "m").map(|p| p.input)
        });
        let error = || fetched.status()[0].error.clone();
        let list = &fetched.0.lists["lux"];

        fetched.ready(&provider).await;
        assert_eq!(input(), None);
        assert!(error().is_some_and(|e| e.contains("503")), "{:?}", error());
        assert!(fetched.missing("lux").contains("could not be fetched"));
        fetched.ready(&provider).await;
        assert_eq!(fetches.load(Ordering::Relaxed), 1, "not again within a minute");

        down.store(false, Ordering::Relaxed);
        list.outdate();
        fetched.ready(&provider).await;
        assert_eq!(input(), Some(1.0), "2 USD per million at a ratio of 0.5");
        assert_eq!(error(), None);
        let configured = Prices {
            configured: BTreeMap::from([("lux/*".to_owned(), price(0.3))]),
            ..prices.clone()
        };
        let counted = configured.of("lux", Dialect::OpenLux, "m");
        assert_eq!(counted.map(|p| p.input), Some(0.3), "a configured price counts first");

        down.store(true, Ordering::Relaxed);
        fetched.ready(&provider).await;
        assert_eq!(fetches.load(Ordering::Relaxed), 2, "current for 10 minutes");
        list.outdate();
        fetched.ready(&provider).await;
        list.settled().await;
        assert_eq!(fetches.load(Ordering::Relaxed), 3, "fetched again in the background");
        assert_eq!(input(), Some(1.0), "the prices fetched before stay");
        assert!(error().is_some());
        let missing = fetched.missing("lux");
        assert!(
            missing.contains("has no price for it") && missing.contains("503"),
            "{missing}"
        );

        // After a restart, the prices stored last count at once.
        let restarted = Prices::new(BTreeMap::new(), std::iter::once(&provider), store).await;
        restarted.fetched().ready(&provider).await;
        let input = restarted.of("lux", Dialect::OpenLux, "m").map(|p| p.input);
        assert_eq!(input, Some(1.0), "the prices stored last");
        assert_eq!(fetches.load(Ordering::Relaxed), 3, "current still");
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

    #[tokio::test]
    async fn the_most_specific_configured_price_counts_before_the_published_one() {
        let store = Store::open(&crate::temp_dir().join("db")).await.unwrap();
        let prices = Prices::new(
            BTreeMap::from([
                ("openrouter/*".to_owned(), price(1.0)),
                ("openrouter/anthropic/*".to_owned(), price(2.0)),
                ("openrouter/anthropic/claude".to_owned(), price(3.0)),
                ("plan/MiniMax-M4".to_owned(), price(0.1)),
                ("lux/gpt-6.1-terra".to_owned(), price(0.06)),
            ]),
            std::iter::empty(),
            store,
        )
        .await;
        let of = |provider, dialect, model| prices.of(provider, dialect, model).map(|p| p.input);
        assert_eq!(of("openrouter", Dialect::OpenRouter, "anthropic/claude"), Some(3.0));
        assert_eq!(of("openrouter", Dialect::OpenRouter, "anthropic/other"), Some(2.0));
        assert_eq!(of("openrouter", Dialect::OpenRouter, "mistral/x"), Some(1.0));
        assert_eq!(of("ollama", Dialect::Ollama, "x"), None);
        assert_eq!(of("mm", Dialect::MiniMax, "MiniMax-M4"), Some(0.8), "published");
        assert_eq!(of("mm", Dialect::MiniMax, "MiniMax-M2"), None, "no longer listed");
        assert_eq!(of("plan", Dialect::MiniMax, "MiniMax-M4"), Some(0.1), "configured");
        assert_eq!(
            of("lux", Dialect::OpenLux, "gpt-6.1-terra:floor"),
            Some(0.06),
            "OpenLux prices a model without its priority"
        );
        assert_eq!(of("lux", Dialect::OpenLux, "gpt-5"), None, "nothing fetched");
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
        let usd = Pricing { multiplier, ..pricing }.cost(&usage).unwrap();
        assert!((usd - estimated * 0.5).abs() < 1e-9, "{usd}");
        assert_eq!(Pricing::default().cost(&usage), None);

        let mut reported = usage;
        reported.cost = Some(0.42);
        assert_eq!(pricing.cost(&reported), Some(0.42), "the provider knows best");
        assert_eq!(Pricing { multiplier, ..pricing }.cost(&reported), Some(0.84));
        let usd = Pricing {
            reports: false,
            ..pricing
        }
        .cost(&reported)
        .unwrap();
        assert!(
            (usd - estimated).abs() < 1e-9,
            "a provider that reports no costs: {usd}"
        );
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
