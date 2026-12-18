//! Routes consumer requests to providers.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::iter;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::future::{join, join_all};
use serde_json::json;
use slopfarm_downstream::{
    Answer, Deliver, Error, Generate, Limit, ModelLimits, Reply, Service, StatusCode, Stored, seconds,
};
use slopfarm_types::{ChatRequest, Decision, DecisionRequest, Model, ModelList, ReasoningEffort, Reported, Streamed};
use slopfarm_upstream::{
    Capabilities, Chunks, Client, Dialect, Feature, Offer, Price, Tape, Uncensored, Web, Window, Wire,
};
use tokio::sync::mpsc;

use crate::benchmarks::Benchmarks;
use crate::blobs::Blobs;
use crate::budget::{Budgets, Exceeded, Layer, Pace, Paced, Spending};
use crate::config::{self, Config, ConfigError, CostMultiplier, INTERNAL, Judge, capture, instant, matches};
use crate::cooldown::Cooldowns;
use crate::cost::{FetchedPrices, Prices, Pricing};
use crate::decisionbench::DecisionBench;
use crate::directory::Directory;
use crate::emulate::{self, Emulate, FanIn, Fixed, fix_whole, merge, take_reasoning};
use crate::hiding::{Hidden, Secrets};
use crate::images;
use crate::journal::{GONE, Journal, Record, Store};
use crate::judge;
use crate::lists::Lists;
use crate::meter::{Asked, Ticket, Within};
use crate::metrics::Metrics;
use crate::prefixes::{self, Prefixes};
use crate::quota::{Learned, Limits, Quotas};
use crate::recommend::{Recommender, Role, Shared};
use crate::search::Searcher;
use crate::secret::{Watched, create_key};
use crate::signin::SignIns;
use crate::turn::{self, Delivery, Sent, driven};
use crate::{lock, tokens};

/// The most choices that a request may ask for. Where a provider lacks `n`, slopfarm sends
/// a copy of the request for each choice, all at once.
const MAX_CHOICES: u32 = 128;

/// The most targets that one request tries, so that a long list of failing targets
/// cannot run away.
const MAX_ATTEMPTS: u32 = 10;

/// The gateway. It serves the consumer API through [`slopfarm_downstream::router`].
#[derive(Debug)]
pub struct Gateway {
    providers: HashMap<String, Arc<Provider>>,
    aliases: HashMap<String, Vec<AliasTarget>>,
    /// `None` if the API is open.
    clients: Option<Clients>,
    journal: Journal,
    store: Store,
    /// Fetches images for providers that take them only inline.
    web: Web,
    /// Searches the web for every model; `None` where no provider searches.
    /// Who searches the web: for each routing model the providers that name it to search,
    /// for other names every provider that searches.
    searchers: HashMap<Option<String>, Searcher>,
    /// `None` if secrets are not hidden.
    secrets: Option<Secrets>,
    budgets: Arc<Budgets>,
    quotas: Arc<Quotas>,
    cooldowns: Arc<Cooldowns>,
    /// What the providers likely have in their prompt caches.
    prefixes: Arc<Prefixes>,
    /// The blobs of encrypted reasoning that slopfarm delivered.
    blobs: Arc<Blobs>,
    metrics: Metrics,
    prices: Prices,
    /// The model list of each provider.
    models: Arc<Lists<Vec<Model>>>,
    benchmarks: Option<Benchmarks>,
    /// The routing models that some provider names, if the benchmarks of Artificial
    /// Analysis are configured.
    routers: Vec<Recommender>,
    /// models.dev's list, if it is configured.
    directory: Option<Directory>,
    /// The decision model that tells refusals in answers, if it is configured.
    judge: Option<Judge>,
    /// The providers whose key is a sign-in to an account.
    sign_ins: SignIns,
}

/// The clients by API key.
type Clients = Watched<HashMap<String, Arc<Caller>>>;

#[derive(Debug)]
pub(crate) struct Provider {
    pub(crate) name: Arc<str>,
    pub(crate) dialect: Dialect,
    /// How much its requests count against budgets.
    pub(crate) multiplier: CostMultiplier,
    /// Whether it is paid by a subscription.
    pub(crate) plan: bool,
    /// What its plan costs a month, if configured.
    pub(crate) plan_price: Option<f64>,
    /// What slopfarm's requests used of its plan, where slopfarm learns the plan's share.
    pub(crate) learned: Mutex<Learned>,
    pub(crate) client: Watched<slopfarm_upstream::Client>,
    /// What all its models answer that most models refuse, as configured.
    pub(crate) uncensored: Vec<Uncensored>,
    /// What its model list does not say of its models.
    pub(crate) models: BTreeMap<String, config::Model>,
}

impl Provider {
    /// What its plan costs a month where slopfarm learns what a USD at API price uses of
    /// it: with a `plan_price`, of a dialect that knows no shares of plans, such as Codex.
    pub(crate) fn learning(&self) -> Option<f64> {
        self.plan_price.filter(|_| self.dialect.plan_shares().is_empty())
    }

    /// What a USD at API price uses of its plan, in USD of it, where slopfarm learns it:
    /// from what the dialect estimates, else from its API price.
    pub(crate) fn learned_share(&self) -> Option<f64> {
        let estimate = self.dialect.estimated_share().unwrap_or(1.0);
        Some(lock(&self.learned).share(self.learning()?, estimate))
    }

    /// What a request to the model counts against the provider's plan, in USD of the plan
    /// per USD at API price: the share that its model list states (`listed`), else the one
    /// that the dialect knows, else the one that slopfarm learns; none off a plan.
    pub(crate) fn plan_share(&self, model: &str, listed: Option<f64>) -> Option<f64> {
        let known = self.dialect.plan_shares().iter().find(|(name, _)| *name == model);
        listed.or_else(|| (known.map(|(_, share)| *share).or_else(|| self.learned_share())).filter(|_| self.plan))
    }

    /// What its model list says about a model, with what the configuration says of it:
    /// what it lacks besides, the context it takes, and what it answers that most models
    /// refuse.
    pub(crate) fn offer(&self, model: &Model) -> Offer {
        let mut offer = self.dialect.offer(model);
        offer.uncensored.extend(&self.uncensored);
        if let Some(configured) = self.models.get(&model.id) {
            offer.lacks.extend(&configured.lacks);
            offer.context = configured.context.or(offer.context);
            offer.uncensored.extend(&configured.uncensored);
        }
        offer
    }

    /// What it supports of a model that lacks `lacks` beyond what the provider lacks.
    pub(crate) fn capabilities(&self, lacks: &[Feature]) -> Capabilities {
        let mut capabilities = self.client.get().capabilities().clone();
        capabilities.remove(lacks.iter().copied());
        capabilities
    }

    /// Does `work` with the provider's client, again with a new key where the provider
    /// rejects the one it had.
    pub(crate) async fn keyed<T, F>(&self, work: impl Fn(Arc<Client>) -> F) -> Result<T, slopfarm_upstream::Error>
    where
        F: Future<Output = Result<T, slopfarm_upstream::Error>>,
    {
        let mut used = self.client.get();
        loop {
            match work(Arc::clone(&used)).await {
                Err(error) if self.rekey(&mut used, &error) => {}
                result => return result,
            }
        }
    }

    /// Whether to send again after `error`: where the provider rejected the key of `used`
    /// and the key file has another one now, also one that another request read, which
    /// `used` then takes.
    fn rekey(&self, used: &mut Arc<Client>, error: &slopfarm_upstream::Error) -> bool {
        let rejected = matches!(
            error,
            slopfarm_upstream::Error::Api {
                status: StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN,
                ..
            }
        );
        if !rejected || Arc::ptr_eq(used, &self.client.reload()) {
            return false;
        }
        tracing::info!(
            provider = &*self.name,
            "the provider rejected the key; trying the new one"
        );
        *used = self.client.get();
        true
    }
}

/// A target of an alias, as configured.
#[derive(Debug)]
struct AliasTarget {
    provider: String,
    model: String,
}

/// A provider's model to try for a request.
#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub(crate) provider: Arc<Provider>,
    pub(crate) model: String,
    /// What the model lacks beyond what its provider lacks.
    pub(crate) lacks: Vec<Feature>,
    /// How the routing model sends the request and shows the answer; `None` for others.
    pub(crate) routed: Option<Routed>,
}

/// How the routing model sends a request to a target and shows its answer: the same
/// whichever provider answers and however it is paid.
#[derive(Debug, Clone)]
pub(crate) struct Routed {
    /// The effort sent in place of the consumer's settings; `None` to send none.
    pub(crate) effort: Option<ReasoningEffort>,
    /// The model's name as answers give it.
    pub(crate) name: String,
    /// The list price that a free model's answers count at, for the budgets of the routing
    /// model and of the client; others count what they cost.
    pub(crate) price: Option<Price>,
    /// The request's tokens as slopfarm counts them, which its answers report as input.
    pub(crate) tokens: u64,
}

impl Target {
    fn new(provider: &Arc<Provider>, model: String) -> Self {
        Self {
            provider: provider.clone(),
            model,
            lacks: Vec::new(),
            routed: None,
        }
    }

    /// Its `<provider>/<model>`.
    fn name(&self) -> String {
        format!("{}/{}", self.provider.name, self.model)
    }

    /// What it supports: what its provider supports, but for what its model lacks.
    fn capabilities(&self) -> Capabilities {
        self.provider.capabilities(&self.lacks)
    }
}

/// A client of the API, as its key identifies it.
#[derive(Debug)]
pub struct Caller {
    name: Arc<str>,
    models: Vec<String>,
    expires: Option<SystemTime>,
    internal: bool,
}

impl Caller {
    fn may_use(&self, model: &str) -> bool {
        match model.starts_with(INTERNAL) {
            true => self.internal,
            false => self.models.iter().any(|pattern| matches(pattern, model)),
        }
    }
}

/// Why the gateway cannot start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("cannot read the database: {0}")]
    Store(#[from] turso::Error),
}

impl Gateway {
    /// Sets up the providers and clients of `config`, reading their secrets and
    /// creating missing client keys, and reads what the store kept for them and fetches
    /// what it did not.
    pub async fn new(config: &Config, journal: Journal, store: Store) -> Result<Self, StartError> {
        let mut providers = HashMap::new();
        for (name, provider) in &config.providers {
            let base = base_client(name, provider)?;
            tracing::debug!(provider = name, dialect = ?provider.dialect(), lacks = ?base.capabilities().lacks().collect::<Vec<_>>(), "provider");
            // The key file first, then the files of the secret headers, in this order.
            let has_key = provider.api_key_file.is_some();
            let secret_names: Vec<String> = provider.secret_headers.keys().cloned().collect();
            let files = provider
                .api_key_file
                .iter()
                .chain(provider.secret_headers.values())
                .cloned()
                .collect();
            let owner = name.clone();
            let invalid =
                |name: &str, e: slopfarm_upstream::Error| ConfigError::Invalid(format!("provider {name}: {e}"));
            let client = Watched::new(files, move |secrets| {
                let (key, values) = secrets.split_at(usize::from(has_key));
                let mut client = base.clone();
                if let Some(key) = key.first() {
                    client = client.api_key(key).map_err(|e| invalid(&owner, e))?;
                }
                for (header, value) in secret_names.iter().zip(values) {
                    client = client.secret_header(header, value).map_err(|e| invalid(&owner, e))?;
                }
                Ok(client)
            })?;
            providers.insert(
                name.clone(),
                Arc::new(Provider {
                    name: name.as_str().into(),
                    dialect: provider.dialect(),
                    multiplier: provider.cost_multiplier,
                    plan: provider.on_plan(),
                    plan_price: provider.plan_price,
                    learned: Mutex::default(),
                    client,
                    uncensored: provider.uncensored.clone(),
                    models: provider.models.clone(),
                }),
            );
        }
        let signing_in = providers.values().filter(|provider| provider.dialect.signs_in());
        let sign_ins = SignIns::new(store.clone(), signing_in.cloned()).await;

        let names = config.clients.keys().map(String::as_str);
        let budgets =
            Arc::new(Budgets::new(&config.budgets, names, config.retention().records).map_err(ConfigError::Invalid)?);
        budgets.load(&store).await?;
        let prices = Prices::new(config.prices.clone(), providers.values(), store.clone()).await;
        let fetch = |client: Arc<Client>| Box::pin(async move { client.models().await.map(|list| list.data) }) as _;
        let models = Arc::new(Lists::new("model_lists", fetch, providers.values(), store.clone()).await);
        let quotas = Arc::new(Quotas::new(
            providers.values().cloned().collect(),
            models.clone(),
            store.clone(),
        ));
        quotas.load().await?;
        let cooldowns = Arc::<Cooldowns>::default();
        let lives = (config.providers.iter())
            .flat_map(|(name, provider)| provider.models.iter().map(move |(model, m)| (name, model, m)))
            .filter_map(|(name, model, m)| Some((format!("{name}/{model}"), m.cache_life?)))
            .collect();
        let blobs = Arc::new(Blobs::load(&store).await);
        let prefixes = Arc::new(Prefixes::load(&store, &blobs, lives, SystemTime::now()).await);
        let metrics = Metrics::new(budgets.clone(), quotas.clone(), cooldowns.clone());
        let shared = match &config.artificial_analysis {
            Some(aa) => Some(Shared {
                prices: prices.clone(),
                benchmarks: Benchmarks::new(aa.base_url.as_deref(), aa.api_key_file.clone(), store.clone()).await,
                ratings: aa.ratings.clone(),
                chats: config.recommended_option.chat_scoring(),
                decisions: match &config.decision_bench {
                    Some(bench) => Some((
                        DecisionBench::new(bench.url.as_deref(), store.clone()).await,
                        config.recommended_option.decision_scoring(),
                    )),
                    None => None,
                },
                quotas: quotas.clone(),
                models: models.clone(),
                budgets: budgets.clone(),
                cooldowns: cooldowns.clone(),
                prefixes: prefixes.clone(),
                blobs: blobs.clone(),
                store: store.clone(),
            }),
            None => None,
        };
        let names: BTreeSet<_> = (config.providers.values())
            .flat_map(|p| p.routing_models.keys())
            .collect();
        let routers = (shared.iter())
            .flat_map(|shared| names.iter().map(move |name| (*name, shared)))
            .filter_map(|(name, shared)| {
                let named: Vec<_> = (config.providers.iter())
                    .filter(|(_, provider)| provider.dialect().serves_models())
                    .filter_map(|(provider, p)| {
                        Some((providers[provider].clone(), p.routing_models.get(name)?.clone()))
                    })
                    .collect();
                (!named.is_empty()).then(|| Recommender::new(name.clone(), named, shared.clone()))
            })
            .collect();
        let searchers = (iter::once(None).chain(names.into_iter().map(Some)))
            .filter_map(|scope| {
                let named = (config.providers.iter())
                    .filter(|(_, p)| {
                        scope.is_none_or(|name| p.routing_models.get(name).is_some_and(|r| r.contains(&Role::Search)))
                    })
                    .map(|(name, _)| &providers[name]);
                Some((scope.cloned(), Searcher::new(named, quotas.clone(), cooldowns.clone())?))
            })
            .collect();
        let secrets = match config.hide_secrets {
            true => Some(Secrets::load(store.clone()).await?),
            false => None,
        };
        let directory = match &config.models_dev {
            Some(models_dev) => Some(Directory::new(models_dev.url.as_deref(), store.clone()).await),
            None => None,
        };
        let gateway = Self {
            searchers,
            providers,
            aliases: aliases(config)?,
            clients: clients(config)?,
            journal,
            store,
            web: Web::public(config.image_networks.clone()),
            secrets,
            budgets,
            quotas,
            cooldowns,
            prefixes,
            blobs,
            metrics,
            models,
            benchmarks: shared.map(|shared| shared.benchmarks),
            routers,
            directory,
            prices,
            judge: config.judge.clone(),
            sign_ins,
        };
        if let Some(judge) = &gateway.judge
            && gateway.router(&judge.model).is_none()
            && gateway.route(&judge.model).is_err()
        {
            let message = format!("[judge] names the model {:?}, which no provider serves", judge.model);
            return Err(ConfigError::Invalid(message).into());
        }
        gateway.sign_ins.keep_fresh();
        gateway.fetch().await;
        Ok(gateway)
    }

    /// Fetches what requests read once it is due, and waits for what the store did not
    /// keep: the providers' model lists, price lists and limits, up to 10 seconds, and the
    /// routing models' first candidates, up to a minute. Requests never wait for a fetch.
    async fn fetch(&self) {
        let providers = self.providers.values().map(|provider| {
            let lists = join(self.models.wait(provider), self.prices.fetched().ready(provider));
            join(lists, self.quotas.ready(provider))
        });
        let routers = self.routers.iter().map(Recommender::ready);
        join(join_all(providers), join_all(routers)).await;
    }

    /// The providers to try for a requested model, with the providers' model names: an
    /// `internal/<provider>/<model>`, else an alias, else the most specific alias with a
    /// `*` that matches (the longest, then the last by name).
    fn route(&self, model: &str) -> Result<Vec<Target>, Error> {
        if let Some(direct) = model.strip_prefix(INTERNAL) {
            return self.direct(direct).ok_or_else(|| model_not_found(model));
        }
        let alias = self.aliases.get(model).map(|targets| (targets, "")).or_else(|| {
            self.aliases
                .iter()
                .filter_map(|(pattern, targets)| Some((pattern, targets, capture(pattern, model)?)))
                .max_by_key(|(pattern, ..)| (pattern.len(), *pattern))
                .map(|(_, targets, captured)| (targets, captured))
        });
        let (targets, captured) = alias.ok_or_else(|| model_not_found(model))?;
        Ok(targets
            .iter()
            .map(|t| Target::new(&self.providers[&t.provider], t.model.replacen('*', captured, 1)))
            .collect())
    }

    /// The targets of a model other than a routing model, each with what its model lacks.
    fn targets(&self, model: &str) -> Result<Vec<Target>, Error> {
        let mut targets = self.route(model)?;
        for target in &mut targets {
            target.lacks = self.models.offer(&target.provider, &target.model).lacks;
        }
        Ok(targets)
    }

    /// How the requests to a target are paid.
    fn pricing(&self, target: &Target) -> Pricing {
        (self.prices).pricing(&target.provider, &self.models.offer(&target.provider, &target.model))
    }

    /// Names in a model's entry in the model list the input that some of its targets take.
    fn describe(&self, model: &mut Model) {
        if let Ok(targets) = self.targets(&model.id) {
            advertise(model, &targets.iter().map(Target::capabilities).collect::<Vec<_>>());
        }
    }

    /// The routing model of this name, if some provider names it.
    fn router(&self, model: &str) -> Option<&Recommender> {
        self.routers.iter().find(|router| router.name() == model)
    }

    /// The provider of a `<provider>/<model>`, with its model name.
    fn direct(&self, model: &str) -> Option<Vec<Target>> {
        let (provider, model) = model.split_once('/')?;
        Some(vec![Target::new(self.providers.get(provider)?, model.to_owned())])
    }

    /// Where to list stored completions: the provider of the `model` query parameter.
    fn stored_list(&self, caller: Option<&Arc<Caller>>, query: &str) -> Result<(Arc<Provider>, String), Error> {
        if caller.is_some() {
            // The provider's list holds the completions of all clients.
            return Err(Error::forbidden("with client keys, read stored chat completions by ID"));
        }
        let pairs: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes()).into_owned().collect();
        let model = pairs
            .iter()
            .find(|(name, _)| name == "model")
            .map(|(_, value)| value.as_str());
        let model =
            model.ok_or_else(|| Error::bad_request("listing stored chat completions needs the model parameter"))?;
        let target = self.route(model)?.swap_remove(0);
        let mut rewritten = form_urlencoded::Serializer::new(String::new());
        for (name, value) in &pairs {
            rewritten.append_pair(name, if name == "model" { &target.model } else { value });
        }
        Ok((target.provider, format!("?{}", rewritten.finish())))
    }
}

impl Config {
    /// Checks the configuration as far as it can without the files it names, which
    /// it neither reads nor creates; for example while a deployment is built.
    pub fn check(&self) -> Result<(), ConfigError> {
        for (name, provider) in &self.providers {
            base_client(name, provider)?;
        }
        aliases(self)?;
        for (name, client) in &self.clients {
            expiry(name, client)?;
        }
        let names = self.clients.keys().map(String::as_str);
        Budgets::new(&self.budgets, names, self.retention().records).map_err(ConfigError::Invalid)?;
        Ok(())
    }
}

/// A provider's client before its secrets: its URL, headers, dialect and timeouts.
fn base_client(name: &str, provider: &config::Provider) -> Result<slopfarm_upstream::Client, ConfigError> {
    let invalid = |reason: String| ConfigError::Invalid(format!("provider {name}: {reason}"));
    if name.contains('/') || ["internal", "slopfarm"].contains(&name) {
        return Err(ConfigError::Invalid(format!(
            "provider name {name:?} contains '/' or is the reserved `internal` or `slopfarm`"
        )));
    }
    let named = provider.routing_models.keys();
    if let Some(model) = named
        .into_iter()
        .find(|model| model.strip_prefix("slopfarm/").is_none_or(str::is_empty))
    {
        return Err(invalid(format!("routing model {model:?} is not slopfarm/<name>")));
    }
    let CostMultiplier { estimated, reported } = provider.cost_multiplier;
    if [estimated, reported].iter().any(|m| m.is_nan() || *m < 0.0) {
        return Err(invalid("a cost multiplier is not a number of 0 or more".into()));
    }
    if provider
        .plan_price
        .is_some_and(|price| !(price > 0.0 && price.is_finite()))
    {
        return Err(invalid("a plan price is not a number over 0".into()));
    }
    if provider.dialect().signs_in() && (provider.api_key_file.is_some() || !provider.secret_headers.is_empty()) {
        return Err(invalid("signs in on the dashboard and takes no key files".into()));
    }
    if provider.plan && provider.plan_price.is_none() && !provider.dialect().plan_shares().is_empty() {
        return Err(invalid(
            "the provider publishes no allowance for its plans, so a plan needs `plan_price`: what it costs a month in USD".into(),
        ));
    }
    let mut base = slopfarm_upstream::Client::new(&provider.base_url)
        .map_err(|e| invalid(e.to_string()))?
        .with_dialect(provider.dialect())
        .with_capabilities(provider.capabilities());
    if let Some(timeout) = provider.timeout {
        base = base.timeout(timeout);
    }
    if let Some(idle_timeout) = provider.idle_timeout {
        base = base.idle_timeout(idle_timeout);
    }
    for (header, value) in &provider.headers {
        base = base.header(header, value).map_err(|e| invalid(e.to_string()))?;
    }
    Ok(base)
}

/// The targets of each alias, each a model of a configured provider. An alias with a
/// `*` stands for every name that matches it, and the `*` of its targets for what the
/// alias's `*` matched.
fn aliases(config: &Config) -> Result<HashMap<String, Vec<AliasTarget>>, ConfigError> {
    let mut aliases = HashMap::new();
    for (alias, targets) in &config.aliases {
        if [INTERNAL, "slopfarm/"].iter().any(|own| alias.starts_with(own)) {
            return Err(ConfigError::Invalid(format!(
                "alias {alias}: names below internal/ and slopfarm/ are slopfarm's own"
            )));
        }
        let stars = alias.matches('*').count();
        let wrong = match stars {
            0 => targets.list().iter().find(|t| t.contains('*')),
            1 => targets.list().iter().find(|t| t.matches('*').count() > 1),
            _ => Some(alias),
        };
        if let Some(wrong) = wrong {
            return Err(ConfigError::Invalid(format!(
                "alias {alias}: {wrong:?} has a `*` that the alias does not match with one of its own"
            )));
        }
        let targets = targets
            .list()
            .iter()
            .map(|target| {
                target
                    .split_once('/')
                    .filter(|(provider, _)| config.providers.contains_key(*provider))
                    .map(|(provider, model)| AliasTarget {
                        provider: provider.into(),
                        model: model.into(),
                    })
                    .ok_or_else(|| ConfigError::Invalid(format!("alias {alias}: {target:?} is not <provider>/<model>")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if targets.is_empty() {
            return Err(ConfigError::Invalid(format!("alias {alias} has no targets")));
        }
        aliases.insert(alias.clone(), targets);
    }
    Ok(aliases)
}

/// When a client's key stops working, if it does.
fn expiry(name: &str, client: &config::Client) -> Result<Option<SystemTime>, ConfigError> {
    client
        .expires
        .as_ref()
        .map(|date| {
            instant(date)
                .ok_or_else(|| ConfigError::Invalid(format!("client {name}: expires needs a date, such as 2027-01-31")))
        })
        .transpose()
}

/// The clients by key, creating keys that do not exist yet; `None` without clients.
fn clients(config: &Config) -> Result<Option<Clients>, ConfigError> {
    if config.clients.is_empty() {
        return Ok(None);
    }
    let mut files: Vec<PathBuf> = Vec::new();
    let mut callers = Vec::new();
    for (name, client) in &config.clients {
        let expires = expiry(name, client)?;
        let file = config.key_file(name);
        if create_key(&file)? {
            tracing::info!(client = name, file = %file.display(), "created a new key");
        }
        files.push(file);
        callers.push(Arc::new(Caller {
            name: name.as_str().into(),
            models: client.models.clone(),
            expires,
            internal: client.internal,
        }));
    }
    let table = Watched::new(files, move |keys| {
        let mut table = HashMap::new();
        for (key, caller) in keys.iter().zip(&callers) {
            if table.insert(key.clone(), caller.clone()).is_some() {
                return Err(ConfigError::Invalid(format!(
                    "client {} shares its key with another client",
                    caller.name
                )));
            }
        }
        Ok(table)
    })?;
    Ok(Some(table))
}

/// What an endpoint does on the one path that every request takes, [`Gateway::generate`]:
/// chat and text completions, which stream and which slopfarm emulates, and decisions.
pub(crate) trait Serve: Wire + Deliver + Sync + Sized + 'static {
    /// What one attempt produces.
    type Produced: Send;
    /// Where the answer of a turn goes: whole, or as a stream.
    type Out: Send;

    /// Whether the consumer asked for a stream.
    fn streams(&self) -> bool {
        false
    }

    /// How many choices the consumer asked for.
    fn choices(&self) -> u32 {
        1
    }

    /// The request as a chat, for what only chats have, such as web search and reasoning
    /// efforts.
    fn chat(&mut self) -> Option<&mut ChatRequest> {
        None
    }

    /// The first feature that a target with these capabilities lacks and slopfarm cannot
    /// emulate, if any.
    fn missing(&self, capabilities: &Capabilities, stream: bool) -> Option<Feature> {
        capabilities.first_missing(self.features_when(stream))
    }

    /// Serves the request with one target; `start` begins the attempt once the request is
    /// ready to go. Returns what the target produced and the hints that were left out.
    fn attempt(
        gateway: &Arc<Gateway>,
        provider: &Provider,
        capabilities: &Capabilities,
        request: &mut Self,
        stream: bool,
        ticket: &mut Ticket,
        start: impl FnOnce(&mut Ticket) -> Option<Tape> + Send,
    ) -> impl Future<Output = Result<(Self::Produced, Vec<Feature>), Error>> + Send;

    /// Answers the request by its turn, whole or as a stream.
    fn reply(gateway: &Arc<Gateway>, turn: Turn<Self>) -> impl Future<Output = Result<Reply<Self>, Error>> + Send;

    /// Hands the consumer what an attempt produced, as far as it can no longer turn out a
    /// refusal, and ends the turn; fails if the attempt failed or refused before its end.
    fn settle(
        gateway: &Arc<Gateway>,
        produced: Self::Produced,
        turn: &mut Turn<Self>,
        out: &mut Self::Out,
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Ends the turn with the last refusal as an ordinary answer, if the endpoint can give
    /// one.
    fn refused(turn: &mut Turn<Self>, out: &mut Self::Out, refusal: &Error) -> impl Future<Output = bool> + Send;
}

/// Where the answer of a chat or text completion goes.
pub(crate) enum Out<E: Emulate> {
    Whole(Option<E::Response>),
    Stream(Box<Delivery<E>>),
}

impl<E: Emulate> Serve for E {
    type Produced = Produced<E>;
    type Out = Out<E>;

    fn streams(&self) -> bool {
        self.stream().unwrap_or(false)
    }

    fn choices(&self) -> u32 {
        Emulate::choices(self)
    }

    fn chat(&mut self) -> Option<&mut ChatRequest> {
        Emulate::chat(self)
    }

    fn missing(&self, capabilities: &Capabilities, stream: bool) -> Option<Feature> {
        emulate::plan(self, capabilities, stream).err()
    }

    async fn attempt(
        gateway: &Arc<Gateway>,
        provider: &Provider,
        capabilities: &Capabilities,
        request: &mut Self,
        stream: bool,
        ticket: &mut Ticket,
        start: impl FnOnce(&mut Ticket) -> Option<Tape> + Send,
    ) -> Result<(Produced<E>, Vec<Feature>), Error> {
        // An attempt asks for the usage at the end of streams; the next attempt and the
        // answer see what the consumer asked.
        let options = request.stream_options_mut().clone();
        let attempted = (gateway.attempt(provider, capabilities, request, stream, ticket, start)).await;
        *request.stream_options_mut() = options;
        attempted
    }

    async fn reply(gateway: &Arc<Gateway>, mut turn: Turn<E>) -> Result<Reply<E>, Error> {
        if !turn.stream {
            let mut out = Out::Whole(None);
            gateway.run(&mut turn, &mut out).await?;
            let Out::Whole(Some(answer)) = out else {
                unreachable!("a turn that ends well has an answer")
            };
            let (ignored, caller) = (turn.ignored, turn.caller.as_deref());
            return Ok(gateway.reply(Answer::Complete(answer), ignored, caller, &turn.model));
        }
        // The turn runs as the consumer reads; until the first chunk, an error is the
        // response.
        let options = turn.request.stream_options_mut().as_ref();
        let forward_usage = options.and_then(|options| options.include_usage) == Some(true);
        let pace = turn.pace.take();
        let (sender, sent) = mpsc::channel(1);
        let mut out = Out::Stream(Box::new(Delivery::new(sender, turn.hidden.clone(), forward_usage)));
        let (running, caller, model) = (gateway.clone(), turn.caller.clone(), turn.model.clone());
        let mut sent = Box::pin(driven(sent, async move {
            if let (Err(error), Out::Stream(delivery)) = (running.run(&mut turn, &mut out).await, &mut out) {
                delivery.fail(error).await;
            }
        }));
        let ignored = match sent.next().await {
            Some(Sent::Ignored(ignored)) => ignored,
            Some(Sent::Failed(error)) => return Err(error),
            Some(Sent::Chunk(_)) | None => unreachable!("a turn says what it left out before its first chunk"),
        };
        let chunks = sent.filter_map(|sent| {
            std::future::ready(match sent {
                Sent::Chunk(chunk) => Some(Ok(chunk)),
                Sent::Failed(error) => Some(Err(error)),
                Sent::Ignored(_) => None,
            })
        });
        let chunks: slopfarm_downstream::Chunks<E::Chunk> = match pace {
            Some(pace) => Box::pin(Paced::new(chunks, pace)),
            None => Box::pin(chunks),
        };
        Ok(gateway.reply(Answer::Stream(chunks), ignored, caller.as_deref(), &model))
    }

    async fn settle(
        gateway: &Arc<Gateway>,
        produced: Produced<E>,
        turn: &mut Turn<E>,
        out: &mut Out<E>,
    ) -> Result<(), Error> {
        match (produced, out) {
            (Produced::Stream(chunks), Out::Stream(delivery)) => {
                delivery.ignored.clone_from(&turn.ignored);
                match turn::stream(gateway, chunks, &mut turn.ticket, delivery).await {
                    Ok(()) => {
                        delivery.end(&mut turn.ticket).await;
                        Ok(())
                    }
                    Err(error) => {
                        delivery.failed(&mut turn.ticket).await;
                        Err(error)
                    }
                }
            }
            (Produced::Whole(mut answer), Out::Whole(whole_answer)) => {
                turn.ticket.arrived(&mut answer);
                if let Some(refusal) = turn::refusal(gateway, &mut turn.ticket, &mut answer).await {
                    return Err(refusal);
                }
                *whole_answer = Some(whole(answer, &mut turn.ticket, &turn.hidden, turn.pace.as_ref()).await);
                Ok(())
            }
            _ => unreachable!("an attempt answers as the consumer asked"),
        }
    }

    async fn refused(turn: &mut Turn<E>, out: &mut Out<E>, refusal: &Error) -> bool {
        match out {
            Out::Stream(delivery) => delivery.refusal(&mut turn.ticket, &turn.model, refusal).await,
            Out::Whole(whole_answer) => {
                let mut answer = None;
                E::accumulate(
                    &mut answer,
                    turn::stopped(turn::blank(&turn.model), &refusal.body.message),
                );
                let answer = answer.expect("a chunk makes an answer");
                turn.ticket.refused(refusal);
                *whole_answer = Some(whole(answer, &mut turn.ticket, &turn.hidden, turn.pace.as_ref()).await);
            }
        }
        true
    }
}

/// Keeps the targets that can serve a request, with what the gateway emulates, checking
/// once for each set of capabilities. If none can, returns the feature that the last
/// lacks.
pub(crate) fn retain_serving<T, E: Serve>(
    targets: &mut Vec<T>,
    capabilities: impl Fn(&T) -> Capabilities,
    request: &E,
    stream: bool,
) -> Result<(), Feature> {
    let mut planned = HashMap::new();
    let mut lacking = None;
    targets.retain(|target| {
        let missing = *(planned.entry(capabilities(target))).or_insert_with_key(|c| request.missing(c, stream));
        lacking = missing.or(lacking);
        missing.is_none()
    });
    match lacking {
        Some(feature) if targets.is_empty() => Err(feature),
        _ => Ok(()),
    }
}

/// Where a decision goes, and the last that declined every question.
#[derive(Default)]
pub(crate) struct Decided {
    answer: Option<Decision>,
    refused: Option<Decision>,
}

/// Decisions: a target that takes them answers each whole, and nothing is emulated. One
/// that declined every question refused the request.
impl Serve for DecisionRequest {
    type Produced = Decision;
    type Out = Decided;

    async fn attempt(
        _: &Arc<Gateway>,
        provider: &Provider,
        _: &Capabilities,
        request: &mut Self,
        _: bool,
        ticket: &mut Ticket,
        start: impl FnOnce(&mut Ticket) -> Option<Tape> + Send,
    ) -> Result<(Decision, Vec<Feature>), Error> {
        let tape = start(ticket);
        let (request, tape) = (&*request, &tape);
        let decision = (provider
            .keyed(|client| async move { Client::clone(&client).with_tape(tape.clone()).send(request).await }))
        .await
        .map_err(upstream_error)?;
        Ok((decision, Vec::new()))
    }

    async fn reply(gateway: &Arc<Gateway>, mut turn: Turn<Self>) -> Result<Reply<Self>, Error> {
        let mut out = Decided::default();
        gateway.run(&mut turn, &mut out).await?;
        let answer = out.answer.expect("a turn that ends well has an answer");
        Ok(gateway.reply(answer, turn.ignored, turn.caller.as_deref(), &turn.model))
    }

    async fn settle(
        _: &Arc<Gateway>,
        mut decision: Decision,
        turn: &mut Turn<Self>,
        out: &mut Decided,
    ) -> Result<(), Error> {
        turn.ticket.arrived(&mut decision);
        if let Some(refusal) = slopfarm_upstream::refusal(&decision) {
            out.refused = Some(decision);
            return Err(upstream_error(refusal));
        }
        out.answer = Some(whole(decision, &mut turn.ticket, &turn.hidden, turn.pace.as_ref()).await);
        Ok(())
    }

    async fn refused(turn: &mut Turn<Self>, out: &mut Decided, refusal: &Error) -> bool {
        let Some(decision) = out.refused.take() else {
            return false;
        };
        turn.ticket.refused(refusal);
        out.answer = Some(whole(decision, &mut turn.ticket, &turn.hidden, turn.pace.as_ref()).await);
        true
    }
}

/// A whole answer as the consumer gets it: with its secrets back, metered, and at the pace
/// of a throttled request. It ends the turn.
async fn whole<R: Reported>(mut response: R, ticket: &mut Ticket, hidden: &Hidden, pace: Option<&Pace>) -> R {
    hidden.reveal(&mut response);
    ticket.answered(&mut response);
    if let Some(usage) = response.usage_mut() {
        ticket.shown(usage);
    }
    ticket.deliver(&response);
    ticket.finish(Ok(()));
    if let Some(pace) = pace {
        pace.deliver(&response).await;
    }
    response
}

/// What a provider produced for one attempt.
pub(crate) enum Produced<E: Streamed> {
    Whole(E::Response),
    Stream(Chunks<E::Chunk>),
}

/// Sends a request to a provider, again with a new key where it rejects the one it had.
async fn call<E: Emulate>(
    provider: &Provider,
    request: &mut E,
    stream: bool,
    tape: Option<&Tape>,
) -> Result<Produced<E>, slopfarm_upstream::Error> {
    let mut used = provider.client.get();
    loop {
        let client = Client::clone(&used).with_tape(tape.cloned());
        let produced = match stream {
            true => client.stream(request).await.map(Produced::Stream),
            false => {
                (*request.stream_mut(), *request.stream_options_mut()) = (None, None);
                client.send(request).await.map(Produced::Whole)
            }
        };
        match produced {
            Err(error) if provider.rekey(&mut used, &error) => {}
            produced => return produced,
        }
    }
}

/// The answer of a stream, read whole. What the provider reported before it failed is
/// paid for.
async fn read_whole<E: Streamed>(
    mut chunks: Chunks<E::Chunk>,
    ticket: &mut Ticket,
) -> Result<E::Response, slopfarm_upstream::Error> {
    let mut whole = None;
    while let Some(chunk) = chunks.next().await {
        match chunk {
            Ok(chunk) => E::accumulate(&mut whole, chunk),
            Err(error) => {
                if let Some(usage) = whole.as_mut().and_then(|w| w.usage_mut().as_ref()) {
                    ticket.lose(usage);
                }
                return Err(error);
            }
        }
    }
    whole.ok_or(slopfarm_upstream::Error::Empty)
}

/// Checks that the caller may use the model.
fn permit(caller: Option<&Arc<Caller>>, model: &str) -> Result<(), Error> {
    match caller {
        Some(caller) if !caller.may_use(model) => Err(Error::forbidden(format!(
            "client {} may not use the model {model:?}",
            caller.name
        ))),
        _ => Ok(()),
    }
}

/// The error for a request whose target's provider reports its limit used up. Consumers
/// see the limit as one of the model they requested, and never the provider.
fn quota_used_up(model: &str, window: &Window) -> Error {
    let wait = (window.resets_at).and_then(|at| at.duration_since(SystemTime::now()).ok());
    let resets = wait.map_or(String::new(), |wait| format!("; it resets in {} s", seconds(wait)));
    let message = format!("the limit `{}` of {model} is used up{resets}", window.name);
    used_up(message, "quota_exceeded", wait)
}

/// The error for a target whose cost a budget would count, but slopfarm cannot tell.
fn unpriced(model: &str, target: &str, why: &str) -> Error {
    Error::internal(format!(
        "a budget would count what {model} costs through {target}, but slopfarm cannot tell; {why}"
    ))
}

/// The error for a request whose budget is used up. Consumers see a budget as one of their
/// key or of the model they requested, and never its pattern, which may name other
/// clients, models or providers.
fn over_budget(model: &str, exceeded: &Exceeded) -> Error {
    let whose = match exceeded.layer {
        Layer::Client => "the key",
        Layer::Downstream | Layer::Upstream => model,
    };
    let message = format!(
        "the budget of {whose}, {} USD per {}, is used up; it takes requests again in {} s",
        exceeded.limit,
        exceeded.window,
        seconds(exceeded.retry)
    );
    used_up(message, "budget_exceeded", Some(exceeded.retry))
}

/// The error for a limit that is used up, to try again after `wait`.
fn used_up(message: String, code: &str, wait: Option<Duration>) -> Error {
    let mut error = Error::new(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", message).with_code(code);
    error.retry_after = wait;
    error
}

/// Whether the consumer went away, which says nothing about the target.
pub(crate) fn gone(error: &Error) -> bool {
    error.status.as_u16() == GONE
}

/// Whether the consumer got the request wrong, so that every provider would refuse it.
pub(crate) fn wrong(error: &Error) -> bool {
    matches!(error.status.as_u16(), 400 | 422) && !unserved(error)
}

/// Whether a target cannot serve the request, which another may: it lacks a feature,
/// refuses what the request asks, or takes less input or a smaller body.
pub(crate) fn unserved(error: &Error) -> bool {
    let code = error.body.code.as_ref().and_then(|c| c.as_str());
    error.status == StatusCode::PAYLOAD_TOO_LARGE
        || matches!(
            code,
            Some("unsupported_feature" | "content_policy_violation" | "context_length_exceeded")
        )
}

/// Whether the error is that a provider refused what the request asks, which another may
/// answer.
fn censored(error: &Error) -> bool {
    error.body.code.as_ref().and_then(|c| c.as_str()) == Some("content_policy_violation")
}

/// Whether a provider did not answer in time: slopfarm's timeouts, and a gateway's, in
/// the status or as the code of an error that a provider reports, as OpenRouter's
/// `code: 504` in a stream.
pub(crate) fn timed_out(error: &Error) -> bool {
    let code = (error.body.code.as_ref()).and_then(serde_json::Value::as_u64);
    (code.into_iter())
        .chain([u64::from(error.status.as_u16())])
        .any(|code| matches!(code, 504 | 524))
}

/// The error for a feature that a model lacks and slopfarm cannot emulate, for the
/// model as the message names it, such as `the model openrouter/x`.
fn unsupported(model: &str, feature: Feature) -> Error {
    let message = format!("{model} does not support {feature}, and slopfarm cannot emulate it");
    Error::unsupported(feature, message)
}

/// What a message may carry besides text, as model lists name it. slopfarm cannot emulate
/// any of them for a model that lacks it.
const MEDIA: [(Feature, &str); 3] = [
    (Feature::Images, "image"),
    (Feature::AudioInput, "audio"),
    (Feature::Files, "file"),
];

/// The input that some of `targets` take, as model lists name it: text and media.
pub(crate) fn input(targets: &[Capabilities]) -> Vec<&'static str> {
    let media = MEDIA
        .iter()
        .filter(|(feature, _)| targets.iter().any(|c| c.supports(*feature)));
    ["text"].into_iter().chain(media.map(|(_, name)| *name)).collect()
}

/// Names in a model's entry in the model list the input that some of its targets take,
/// as OpenRouter's list does, in `architecture.input_modalities`.
pub(crate) fn advertise(model: &mut Model, targets: &[Capabilities]) {
    let architecture = model.extra.entry("architecture").or_insert_with(|| json!({}));
    if !architecture.is_object() {
        *architecture = json!({});
    }
    architecture["input_modalities"] = input(targets).into();
}

/// A provider's model as the model list shows it, named `id`: as the provider lists it,
/// with the context if its list or the configuration tells, and the input that slopfarm
/// passes on to it.
fn entry(provider: &Provider, model: &Model, id: String) -> Model {
    let offer = provider.offer(model);
    let mut entry = Model { id, ..model.clone() };
    if let Some(context) = offer.context {
        entry.extra.insert("context_length".into(), context.into());
    }
    advertise(&mut entry, &[provider.capabilities(&offer.lacks)]);
    entry
}

impl<E: Serve> Generate<E> for Gateway {
    /// Answers a request, trying the targets of the model in order.
    async fn generate(self: Arc<Self>, caller: Option<Arc<Caller>>, request: E) -> Result<Reply<E>, Error> {
        self.generate_within(caller, None, request).await
    }
}

/// A request on its way to its answer, which one or more attempts write: what they need,
/// and the ticket that meters them.
pub(crate) struct Turn<E> {
    pub(crate) request: E,
    /// The model as the consumer named it.
    pub(crate) model: String,
    caller: Option<Arc<Caller>>,
    /// The client and the model whose budgets count what the request costs.
    client: Option<Arc<str>>,
    counted: String,
    pub(crate) stream: bool,
    pub(crate) ticket: Ticket,
    /// The targets left to try, in order.
    targets: std::vec::IntoIter<Target>,
    /// The abliterated targets, which come first once one refused.
    uncensored: Option<Vec<String>>,
    /// The effort that the consumer asked a routing model for, in whatever spelling.
    asked: Option<Option<ReasoningEffort>>,
    /// What the request starts with, for the providers' prompt caches.
    starts: Vec<prefixes::Start>,
    pub(crate) hidden: Hidden,
    pub(crate) pace: Option<Pace>,
    /// The hints that the target that answered left out.
    pub(crate) ignored: Vec<String>,
}

impl Gateway {
    /// Answers a request of a consumer, or one that slopfarm asks `within` another's
    /// attempt, trying the targets of the model in order.
    pub(crate) async fn generate_within<E: Serve>(
        self: &Arc<Self>,
        caller: Option<Arc<Caller>>,
        within: Option<Within>,
        mut request: E,
    ) -> Result<Reply<E>, Error> {
        let model = request.model_mut().clone();
        // What the consumer sent, before routing changes it: what a provider has cached of
        // the prompt depends on the request as it came.
        let sent = serde_json::to_value(&request).expect("wire types always serialize");
        let starts = prefixes::starts(&sent, &self.blobs);
        // A request within another was let in with it, and the budgets of the other's client
        // and model count what it costs.
        let (nested, client, counted) = match &within {
            Some(within) => (true, within.client.clone(), within.model.clone()),
            None => (false, caller.as_ref().map(|caller| caller.name.clone()), model.clone()),
        };
        let asked = match within {
            Some(within) => Asked::Within(within),
            None => Asked::Consumer((self.journal.keeps_bodies()).then(|| sent.to_string().into_bytes())),
        };
        let stream = request.streams();
        let mut ticket = Ticket::new(
            self.journal.clone(),
            self.budgets.clone(),
            self.cooldowns.clone(),
            self.blobs.clone(),
            self.metrics.clone(),
            Record {
                client: caller.as_ref().map(|c| c.name.clone()),
                stream,
                ..Record::new(SystemTime::now(), E::PATH, model.clone())
            },
            asked,
        );
        let prepared = async {
            permit(caller.as_ref(), &model)?;
            if request.choices() > MAX_CHOICES {
                return Err(Error::bad_request(format!("`n` may be at most {MAX_CHOICES}")).with_param("n"));
            }
            let router = self.router(&model);
            // Where a provider searches the web, slopfarm searches itself, the same for
            // every model, so that no model is asked to: for a routing model the providers
            // that name it to search, for other names every one.
            let searcher = self.searchers.get(&router.map(|router| router.name().to_owned()));
            let search = searcher.and_then(|_| request.chat()?.web_search_options.take());
            // A routing model sends its targets an effort of its own: the consumer's, in
            // whatever spelling, or the nearest the target takes; else its best setting's.
            // The targets are those that can serve the request; the abliterated ones, named
            // in their own order, come first once one refused it.
            let (targets, uncensored, asked) = match router {
                Some(router) => {
                    let asked = request.chat().and_then(take_reasoning);
                    let budgeted = self.budgeted(client.as_deref());
                    let effort = asked.clone().flatten();
                    let tokens = tokens::count(&sent, &self.blobs);
                    let (targets, route, uncensored) =
                        router.route(&request, nested, tokens, &starts, effort, budgeted)?;
                    ticket.route(route);
                    (targets, uncensored, asked)
                }
                None => {
                    let mut targets = self.targets(&model)?;
                    let last = targets.last().map(Target::name).unwrap_or_default();
                    retain_serving(&mut targets, Target::capabilities, &request, stream)
                        .map_err(|feature| unsupported(&format!("the model {last}"), feature))?;
                    let abliterated = |t: &&Target| {
                        (self.models.offer(&t.provider, &t.model).uncensored).contains(&Uncensored::Abliterated)
                    };
                    let uncensored = targets.iter().filter(abliterated).map(Target::name).collect();
                    (targets, uncensored, None)
                }
            };
            let pace = match nested {
                true => None,
                false => self.admit(client.as_deref(), &model, &targets).await?,
            };
            // Secrets never reach a provider, nor a search provider; the answer gets them back.
            let hidden = match &self.secrets {
                Some(secrets) => (secrets.hide(&mut request))
                    .map_err(|e| Error::internal(format!("cannot hide the secrets of the request: {e}")))?,
                None => Hidden::default(),
            };
            // The judge reads what the user asked, without what the search adds. A routing
            // model's answers go to its own judge, if a provider judges for it; other names'
            // to the judge's model. A request within another is the judge's.
            let judging = match router {
                Some(router) => router.judged().then(|| model.clone()),
                None => self.judge.as_ref().map(|judge| judge.model.clone()),
            };
            if let (Some(_), Some(judging), Some(chat)) = (&self.judge, judging, request.chat()) {
                ticket.asks(judging, judge::question(chat));
            }
            if let (Some(searcher), Some(options), Some(chat)) = (searcher, &search, request.chat()) {
                let started = SystemTime::now();
                let searched = searcher.answer(chat, options).await;
                if let Some(result) = searched.as_ref().copied().transpose() {
                    ticket.searched(started, result);
                }
                searched?;
            }
            Ok((targets, uncensored, asked, pace, hidden))
        };
        let (targets, uncensored, asked, pace, hidden) = match prepared.await {
            Ok(prepared) => prepared,
            Err(error) => {
                ticket.finish(Err(&error));
                return Err(error);
            }
        };
        ticket.throttle(pace.is_some());
        // Targets that failed recently go last, and only the one that cools down soonest is
        // tried.
        let targets: Vec<_> = (self.cooldowns.order(targets, Target::name, SystemTime::now())).collect();
        let turn = Turn {
            request,
            model,
            caller,
            client,
            counted,
            stream,
            ticket,
            targets: targets.into_iter(),
            uncensored: Some(uncensored),
            asked,
            starts,
            hidden,
            pace,
            ignored: Vec::new(),
        };
        E::reply(self, turn).await
    }

    /// The reply of an answer, with the hints that were left out and the limits of the
    /// caller's key and the model.
    fn reply<E: Serve>(
        &self,
        answer: E::Answer,
        ignored: Vec<String>,
        caller: Option<&Caller>,
        model: &str,
    ) -> Reply<E> {
        let limits = slopfarm_downstream::Limits {
            key: self.key_limits(caller),
            model: self.model_limits(model),
        };
        Reply {
            answer,
            ignored,
            limits,
        }
    }

    /// Tries the targets of a turn in order until one answers, and hands the consumer
    /// what each attempt produced, as far as it can. Every target refused when the last
    /// error is a refusal: the consumer gets that as an ordinary answer where it can. Fails
    /// with the last error otherwise.
    pub(crate) async fn run<E: Serve>(self: &Arc<Self>, turn: &mut Turn<E>, out: &mut E::Out) -> Result<(), Error> {
        // Of the targets past a limit, the refusal of the one that is free again first.
        let mut first_free: Option<Error> = None;
        // A target that timed out without cooling down is tried once more before the next.
        let mut again = None;
        // The last refusal, which the consumer gets as the answer if no target answers.
        let mut refusal = None;
        let mut attempts = 0;
        let model = turn.model.clone();
        let error = loop {
            let Some(next) = again.take().or_else(|| turn.targets.next()) else {
                unreachable!("a turn ends with its last target")
            };
            let retry = next.clone();
            let target = next.name();
            let pricing = self.pricing(&next);
            let uncounted = self.uncounted(turn.client.as_deref(), &turn.counted, &next, &pricing);
            let Target {
                provider,
                model: upstream_model,
                lacks,
                routed,
            } = next;
            let provider = &provider;
            let capabilities = provider.capabilities(&lacks);
            // A target past its budget is skipped, as is one past a limit that its provider
            // reports, or whose cost a budget would count but its provider's price list does
            // not tell.
            let past = match (self.budgets).admit([(Layer::Upstream, target.as_str())], SystemTime::now()) {
                Err(exceeded) => Some(over_budget(&model, &exceeded)),
                Ok(()) if uncounted => {
                    let why = self.prices.fetched().missing(&provider.name);
                    Some(unpriced(&model, &target, &why))
                }
                Ok(()) => (self.quotas)
                    .used_up(provider, &upstream_model)
                    .map(|window| quota_used_up(&model, &window)),
            };
            if let Some(error) = past {
                tracing::info!(target, reason = error.body.message, "a target is past a limit");
                // Past every target's limit, the consumer may try again once one is free.
                let later = |error: &Error| (error.retry_after.is_none(), error.retry_after);
                let error = match first_free.take() {
                    Some(earlier) if later(&earlier) < later(&error) => earlier,
                    _ => error,
                };
                if turn.targets.len() == 0 {
                    break error;
                }
                first_free = Some(error);
                continue;
            }
            // The routing model's effort reaches the provider if the endpoint and the
            // provider take one.
            let effort = routed.as_ref().map(|routed| routed.effort.clone());
            let sent = match (&effort, turn.request.chat()) {
                (Some(effort), Some(chat)) => {
                    chat.reasoning_effort.clone_from(effort);
                    effort
                        .as_ref()
                        .filter(|_| capabilities.supports(Feature::ReasoningEffort))
                }
                _ => None,
            };
            turn.request.model_mut().clone_from(&upstream_model);
            let start = |ticket: &mut Ticket| {
                let share = pricing.share.unwrap_or(1.0);
                let watching = self.quotas.watch(&provider.name, &upstream_model, share);
                ticket.attempt(provider, &upstream_model, sent, pricing, routed, watching)
            };
            let (request, ticket) = (&mut turn.request, &mut turn.ticket);
            let attempted = E::attempt(self, provider, &capabilities, request, turn.stream, ticket, start).await;
            let settled = match attempted {
                Ok((produced, mut ignored)) => {
                    // Once a target refused, the others took it only for that.
                    (self.prefixes).note(&target, &turn.starts, turn.uncensored.is_none(), SystemTime::now());
                    // The routing model picks the effort: it counts as ignored where the
                    // consumer asked for another or for none, as with a budget of thinking
                    // tokens, or the provider left it out.
                    if let Some(picked) = &effort {
                        let dropped = ignored.contains(&Feature::ReasoningEffort);
                        ignored.retain(|i| *i != Feature::ReasoningEffort);
                        if (turn.asked.as_ref()).is_some_and(|asked| dropped || asked.is_none() || asked != picked) {
                            ignored.push(Feature::ReasoningEffort);
                        }
                    }
                    if !ignored.is_empty() {
                        tracing::debug!(
                            provider = &*provider.name,
                            ?ignored,
                            "left out hints the provider lacks"
                        );
                    }
                    turn.ignored = ignored.iter().map(ToString::to_string).collect();
                    E::settle(self, produced, turn, out).await
                }
                Err(error) => Err(error),
            };
            let Err(mut error) = settled else { return Ok(()) };
            if let Some(message) = turn.hidden.reveal_text(&error.body.message) {
                error.body.message = message;
            }
            turn.ticket.fail(&error);
            attempts += 1;
            self.quotas.refused(&provider.name, &error);
            // Once a target refused what the request asks, the abliterated targets that are
            // left come first.
            if censored(&error) {
                if let Some(uncensored) = turn.uncensored.take() {
                    let mut left: Vec<Target> = turn.targets.by_ref().collect();
                    left.sort_by_cached_key(|t| {
                        (uncensored.iter().position(|name| *name == t.name())).unwrap_or(usize::MAX)
                    });
                    let left: Vec<_> = (self.cooldowns.order(left, Target::name, SystemTime::now())).collect();
                    turn.targets = left.into_iter();
                }
                refusal = Some(error.clone());
            }
            // A target that timed out for the first time in a row does not cool down: it may
            // have been slow once, and likely holds the prompt in its cache.
            if timed_out(&error) && self.cooldowns.of(&target, SystemTime::now()).is_none() {
                again = Some(retry);
            }
            // A request that the consumer got wrong fails with every provider; one that
            // a provider cannot serve may work with the next, up to `MAX_ATTEMPTS`.
            if (again.is_none() && turn.targets.len() == 0) || wrong(&error) || attempts == MAX_ATTEMPTS {
                break error;
            }
            tracing::warn!(provider = &*provider.name, %error, "trying the next provider");
        };
        // Once every target refused, or failed after one refused, the consumer gets the
        // refusal as its answer, where the endpoint can give one.
        if let Some(refusal) = refusal
            && E::refused(turn, out, &refusal).await
        {
            return Ok(());
        }
        turn.ticket.finish(Err(&error));
        Err(error)
    }

    /// Whether a budget limits what a client's requests are charged.
    fn budgeted(&self, client: Option<&str>) -> bool {
        client.is_some_and(|client| self.budgets.limit(Layer::Client, client))
    }

    /// Whether a budget counts what a client's requests for a model are charged: one of
    /// the model as requested, or of the client.
    fn charged(&self, client: Option<&str>, model: &str) -> bool {
        self.budgets.limit(Layer::Downstream, model) || self.budgeted(client)
    }

    /// Whether a budget would count what a target costs, but slopfarm cannot tell: a budget
    /// counts a target at its price, or at the cost its provider reports.
    fn uncounted(&self, client: Option<&str>, model: &str, target: &Target, pricing: &Pricing) -> bool {
        pricing.costless() && (self.charged(client, model) || self.budgets.limit(Layer::Upstream, &target.name()))
    }

    /// Lets a request go ahead if the budgets of its model and of its client have money
    /// left, and if slopfarm can tell what each target that a budget limits will cost, or
    /// its provider publishes prices that may still come; the budgets of each target count
    /// when it is tried, and a routing model leaves out what the budgets cannot count. Past
    /// a budget that throttles, the request waits for its turn and gets the pace to answer
    /// at.
    async fn admit(&self, client: Option<&str>, model: &str, targets: &[Target]) -> Result<Option<Pace>, Error> {
        let unknown =
            |t: &&Target| !t.provider.dialect.publishes_prices() && self.uncounted(client, model, t, &self.pricing(t));
        if let Some(t) = targets.iter().find(unknown) {
            return Err(unpriced(model, &t.name(), "give it a price under [prices]"));
        }
        let names = || (client.map(|client| (Layer::Client, client)).into_iter()).chain([(Layer::Downstream, model)]);
        let Err(exceeded) = self.budgets.admit(names(), SystemTime::now()) else {
            return Ok(None);
        };
        let Some(throttle) = exceeded.throttle.clone() else {
            return Err(over_budget(model, &exceeded));
        };
        tracing::info!(model, budget = exceeded.pattern, "throttling a request past its budget");
        let pace = Pace::take(throttle).await;
        // After the wait, the budget may take requests again, or a budget that refuses may
        // have run out.
        match self.budgets.admit(names(), SystemTime::now()) {
            Ok(()) => Ok(None),
            Err(exceeded) if exceeded.throttle.is_none() => Err(over_budget(model, &exceeded)),
            Err(_) => Ok(Some(pace)),
        }
    }

    /// The limits of a client's key, as consumers see them: its budgets.
    fn key_limits(&self, caller: Option<&Caller>) -> Vec<Limit> {
        caller.map_or_else(Vec::new, |caller| {
            (self.budgets).limits(Layer::Client, &caller.name, SystemTime::now())
        })
    }

    /// The limits of a model as consumers request it: its budgets, and for a model with
    /// one target, that target's budgets and the limits its provider reports, as the
    /// model's own. Consumers see no other limits of providers.
    fn model_limits(&self, model: &str) -> Vec<Limit> {
        let now = SystemTime::now();
        let mut limits = self.budgets.limits(Layer::Downstream, model, now);
        if self.router(model).is_none()
            && let Ok([target]) = self.route(model).as_deref()
        {
            limits.extend(self.budgets.limits(Layer::Upstream, &target.name(), now));
            limits.extend(self.quotas.limits(&target.provider, &target.model));
        }
        limits
    }

    /// The budgets, for the dashboard.
    /// The judge of answers, if one is configured.
    pub(crate) fn judge(&self) -> Option<&Judge> {
        self.judge.as_ref()
    }

    pub fn spending(&self) -> Spending {
        Spending(self.budgets.clone())
    }

    /// The benchmarks of Artificial Analysis, if it is configured.
    pub fn benchmarks(&self) -> Option<Benchmarks> {
        self.benchmarks.clone()
    }

    /// The routing models that some provider names, if the benchmarks are configured.
    pub fn routers(&self) -> Vec<Recommender> {
        self.routers.clone()
    }

    /// models.dev's list, if it is configured.
    pub fn directory(&self) -> Option<Directory> {
        self.directory.clone()
    }

    /// The prices that providers publish for their keys, for the dashboard.
    pub fn fetched_prices(&self) -> FetchedPrices {
        self.prices.fetched().clone()
    }

    /// The providers whose key is a sign-in to an account, for the dashboard.
    pub fn sign_ins(&self) -> SignIns {
        self.sign_ins.clone()
    }

    /// The usage limits that the providers report, for the dashboard.
    pub fn limits(&self) -> Limits {
        Limits::new(self.quotas.clone(), self.cooldowns.clone())
    }

    /// Serves a request with one target, emulating what the target lacks; `start` begins
    /// the attempt once the request is ready to go. Returns the answer and the hints that
    /// were left out.
    async fn attempt<E: Emulate>(
        &self,
        provider: &Provider,
        capabilities: &Capabilities,
        request: &mut E,
        stream: bool,
        ticket: &mut Ticket,
        start: impl FnOnce(&mut Ticket) -> Option<Tape> + Send,
    ) -> Result<(Produced<E>, Vec<Feature>), Error> {
        // A provider that takes images only inline gets them so, and later attempts too.
        if emulate::fetches_images(capabilities)
            && let Some(chat) = request.chat()
        {
            images::inline(&self.web, chat).await?;
        }
        let choices = request.choices();
        let name = format!("{}/{}", provider.name, request.model_mut());
        let (mut adapted, mut plan) = emulate::plan(&*request, capabilities, stream)
            .map_err(|feature| unsupported(&format!("the model {name}"), feature))?;
        // A target gets back only the encrypted reasoning that it wrote.
        if request.chat().is_some_and(|chat| self.blobs.foreign(chat, &name)) {
            let copy = adapted.get_or_insert_with(|| request.clone());
            if let Some(chat) = copy.chat() {
                self.blobs.take_foreign(chat, &name);
            }
        }
        let target = match &mut adapted {
            Some(adapted) => adapted,
            None => &mut *request,
        };
        let tape = start(ticket);
        let tape = tape.as_ref();
        let upstream_streams = plan.upstream_streams(stream);
        ticket.sends(target.settings(), choices, upstream_streams);
        // A stream ends with the usage, to record it; it is hidden again if the consumer
        // did not ask.
        let usage_at_end = upstream_streams && capabilities.supports(Feature::StreamUsage);
        if usage_at_end {
            target.stream_options_mut().get_or_insert_default().include_usage = Some(true);
        }

        let copies = if plan.copies > 1 {
            join_all((0..plan.copies).map(|i| {
                let mut copy = target.clone();
                // Copies with one seed would answer alike.
                if let Some(seed) = copy.seed_mut() {
                    *seed = seed.wrapping_add(i.into());
                }
                async move { call(provider, &mut copy, upstream_streams, tape).await }
            }))
            .await
        } else {
            vec![call(provider, target, upstream_streams, tape).await]
        };
        // A consumer that wants the answer whole gets streams read whole, so that they fail
        // as whole answers do.
        let copies = match stream {
            true => copies,
            false => {
                let mut whole = Vec::with_capacity(copies.len());
                for copy in copies {
                    whole.push(match copy {
                        Ok(Produced::Stream(chunks)) => read_whole::<E>(chunks, ticket).await.map(Produced::Whole),
                        copy => copy,
                    });
                }
                whole
            }
        };
        let (copies, failed): (Vec<_>, Vec<_>) = copies.into_iter().partition(Result::is_ok);
        let copies: Vec<_> = copies.into_iter().flatten().collect();
        // A copy that failed fails them all. The copies that answered whole are paid for.
        // Streams end unread, and the provider may bill them too.
        if let Some(error) = failed.into_iter().find_map(Result::err) {
            for copy in copies {
                if let Produced::Whole(mut answer) = copy
                    && let Some(usage) = answer.usage_mut()
                {
                    ticket.lose(usage);
                }
            }
            return Err(upstream_error(error));
        }
        let mut copies = copies.into_iter();
        let produced = if plan.copies <= 1 {
            copies.next().expect("one copy")
        } else if stream && upstream_streams {
            let streams = copies.filter_map(|copy| match copy {
                Produced::Stream(chunks) => Some(chunks),
                Produced::Whole(_) => None,
            });
            Produced::Stream(Box::pin(FanIn::new(streams.collect())))
        } else {
            let answers = copies.filter_map(|copy| match copy {
                Produced::Whole(answer) => Some(answer),
                Produced::Stream(_) => None,
            });
            Produced::Whole(merge(answers.collect()).expect("there are copies"))
        };

        // The answer in the form the consumer asked for, fixed as the plan says.
        let produced = match produced {
            Produced::Whole(answer) if stream => {
                Produced::Stream(Box::pin(futures_util::stream::iter([Ok(E::into_chunk(answer))])))
            }
            produced => produced,
        };
        let ignored = std::mem::take(&mut plan.ignored);
        let produced = match produced {
            Produced::Whole(mut answer) => {
                fix_whole(&plan, &mut answer);
                Produced::Whole(answer)
            }
            Produced::Stream(chunks) if plan.fixes_answers() => {
                Produced::Stream(Box::pin(Fixed::new(chunks, plan, choices, usage_at_end)))
            }
            produced => produced,
        };
        Ok((produced, ignored))
    }
}

impl Service for Gateway {
    type Caller = Option<Arc<Caller>>;

    fn authenticate(&self, api_key: Option<&str>) -> Result<Self::Caller, Error> {
        let Some(clients) = &self.clients else { return Ok(None) };
        let table = clients.get();
        let caller = api_key
            .and_then(|key| table.get(key))
            .ok_or_else(|| Error::unauthorized("invalid or missing API key"))?;
        if caller.expires.is_some_and(|expires| SystemTime::now() >= expires) {
            return Err(Error::unauthorized("the API key has expired"));
        }
        Ok(Some(caller.clone()))
    }

    async fn models(&self, caller: Self::Caller) -> Result<ModelList, Error> {
        let listed: Vec<_> = (self.providers.values())
            .flat_map(|provider| {
                let models = self.models.get(provider).value.map(|(_, models)| models);
                let models = models.unwrap_or_default();
                (models.iter())
                    .map(|model| entry(provider, model, format!("{}/{}", provider.name, model.id)))
                    .collect::<Vec<_>>()
            })
            .collect();
        // An alias with a `*` lists the models of its first target with a `*`.
        let expanded = self
            .aliases
            .iter()
            .filter(|(alias, _)| alias.contains('*'))
            .flat_map(|(alias, targets)| {
                let pattern = targets
                    .iter()
                    .find(|t| t.model.contains('*'))
                    .map(|t| format!("{}/{}", t.provider, t.model));
                listed.iter().filter_map(move |model| {
                    let captured = capture(pattern.as_deref()?, &model.id)?;
                    Some(Model {
                        id: alias.replacen('*', captured, 1),
                        ..model.clone()
                    })
                })
            });
        let named = (self.aliases.keys())
            .filter(|alias| !alias.contains('*'))
            .map(|alias| Model::new(alias, "slopfarm"));
        let mut aliases: Vec<_> = (expanded.chain(named))
            .filter(|model| permit(caller.as_ref(), &model.id).is_ok())
            .collect();
        aliases.iter_mut().for_each(|alias| self.describe(alias));
        let budgeted = self.budgeted(caller.as_ref().map(|caller| &*caller.name));
        let routers = self.routers.iter().map(|router| router.listed(budgeted));
        let aliases = aliases.into_iter().chain(routers);
        // Internal clients, and all without clients, see each provider's models under
        // `internal/`.
        let internal = caller.as_ref().is_none_or(|c| c.internal);
        let direct: Vec<_> = (listed.iter())
            .filter(|_| internal)
            .map(|model| Model {
                id: format!("{INTERNAL}{}", model.id),
                ..model.clone()
            })
            .collect();
        let mut models: Vec<_> = aliases
            .chain(direct)
            .filter(|model| permit(caller.as_ref(), &model.id).is_ok())
            .collect();
        models.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(ModelList::new(models))
    }

    async fn quotas(&self, caller: Self::Caller) -> Result<slopfarm_downstream::Quotas, Error> {
        let listed = self.models(caller.clone()).await?;
        let models = (listed.data.into_iter())
            .map(|model| ModelLimits {
                limits: self.model_limits(&model.id),
                id: model.id,
            })
            .filter(|model| !model.limits.is_empty())
            .collect();
        let expires = caller.as_ref().and_then(|caller| caller.expires);
        Ok(slopfarm_downstream::Quotas {
            name: caller.as_ref().map(|caller| caller.name.to_string()),
            expires_at: expires
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs()),
            limits: self.key_limits(caller.as_deref()),
            models,
        })
    }

    async fn model(&self, caller: Self::Caller, id: String) -> Result<Model, Error> {
        permit(caller.as_ref(), &id)?;
        if let Some(router) = self.router(&id) {
            return Ok(router.listed(self.budgeted(caller.as_ref().map(|caller| &*caller.name))));
        }
        let mut model = match self.aliases.contains_key(&id) {
            true => Model::new(id, "slopfarm"),
            false => {
                let target = self.route(&id)?.swap_remove(0);
                let latest = self.models.get(&target.provider);
                let Some((_, models)) = latest.value else {
                    let why = latest.error.unwrap_or_else(|| "it has not come yet".into());
                    return Err(Error::bad_gateway(format!(
                        "cannot read the model list of {}: {why}",
                        target.provider.name
                    )));
                };
                let found = models.iter().find(|model| model.id == target.model);
                entry(&target.provider, found.ok_or_else(|| model_not_found(&id))?, id)
            }
        };
        self.describe(&mut model);
        Ok(model)
    }

    async fn stored(&self, caller: Self::Caller, request: Stored) -> Result<Bytes, Error> {
        let (provider, path_and_query) = if request.path.trim_matches('/').is_empty() {
            self.stored_list(caller.as_ref(), request.query.as_deref().unwrap_or_default())?
        } else {
            let id = request
                .path
                .trim_start_matches('/')
                .split('/')
                .next()
                .unwrap_or_default();
            // The record of a completion answered a moment ago may still wait for the writer.
            self.journal.sync().await;
            let record = self
                .store
                .find(id)
                .await
                .map_err(|e| Error::internal(format!("cannot read the journal: {e}")))?;
            // Clients only see their own completions; others get the answer for unknown IDs.
            let owner = |record: &Record| {
                caller
                    .as_ref()
                    .is_none_or(|c| record.client.as_deref() == Some(&*c.name))
            };
            let provider = (record.filter(owner)).and_then(|record| self.providers.get(&*record.provider).cloned());
            let provider = provider.ok_or_else(|| Error::not_found(format!("no stored chat completion {id:?}")))?;
            let query = request.query.map(|q| format!("?{q}")).unwrap_or_default();
            (provider, format!("{}{query}", request.path))
        };
        let body = match &self.secrets {
            Some(secrets) => secrets.hide_body(request.body),
            None => request.body,
        };
        let path = &path_and_query;
        let answer = provider
            .keyed(|client| {
                let (method, body) = (request.method.clone(), body.clone());
                async move { client.stored(method, path, body).await }
            })
            .await
            .map_err(upstream_error)?;
        Ok(match &self.secrets {
            Some(secrets) => secrets.reveal_body(answer),
            None => answer,
        })
    }
}

fn model_not_found(model: &str) -> Error {
    let message = match model.starts_with("slopfarm/") {
        true => format!(
            "no routing model {model:?}; one exists if a provider names it in routing_models and \
             [artificial_analysis] is configured"
        ),
        false => format!("unknown model {model:?}; use a routing model, an alias or internal/<provider>/<model>"),
    };
    Error::not_found(message).with_code("model_not_found")
}

/// The error that consumers see for a failed upstream request.
pub(crate) fn upstream_error(error: slopfarm_upstream::Error) -> Error {
    use slopfarm_upstream::Error as Upstream;
    match error {
        // The provider rejected the gateway's credentials, not the consumer's.
        Upstream::Api {
            status: StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN,
            body,
            ..
        } => Error::bad_gateway(format!("the provider rejected the gateway: {}", body.message)),
        Upstream::Api {
            status,
            body,
            retry_after,
        } if status.is_client_error() || status.is_server_error() => Error {
            status,
            body,
            retry_after,
        },
        Upstream::Api { status, body, .. } => Error::bad_gateway(format!(
            "the provider answered {status}; check its base_url: {}",
            body.message
        )),
        Upstream::Reported(body) => Error::from_body(StatusCode::BAD_GATEWAY, body),
        // However the provider spelled it, a refusal gets OpenAI's code, and another model
        // may answer. None is to answer for sexual content with minors: that fails as it is.
        Upstream::Censored(body) => {
            let error = Error::from_body(StatusCode::BAD_REQUEST, body);
            match slopfarm_upstream::about_minors(&error.body) {
                true => error,
                false => error.with_code("content_policy_violation"),
            }
        }
        // However the provider spelled it, an input too long gets OpenAI's code, and a
        // model that takes more may answer.
        Upstream::TooLong(body) => Error::from_body(StatusCode::BAD_REQUEST, body).with_code("context_length_exceeded"),
        Upstream::Unsupported(feature) => unsupported("this model", feature),
        Upstream::Timeout => Error::gateway_timeout("the provider did not answer in time"),
        Upstream::Stalled => Error::gateway_timeout("the provider stopped sending"),
        Upstream::Empty => Error::bad_gateway("the provider streamed no answer"),
        other => Error::bad_gateway(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::Gateway;
    use crate::config::{Config, Source};
    use crate::journal::Store;

    #[tokio::test]
    async fn a_database_it_cannot_read_stops_the_start() {
        let config = Config::parse("", Source::Builtin).unwrap();
        let store = Store::open(&crate::temp_dir().join("db")).await.unwrap();
        (store.connect().unwrap())
            .execute("DROP TABLE requests", ())
            .await
            .unwrap();
        let (journal, _writer) = store.journal(config.retention()).unwrap();
        let error = Gateway::new(&config, journal, store).await.unwrap_err().to_string();
        assert!(error.starts_with("cannot read the database"), "{error}");
    }

    #[test]
    fn timeouts_are_told_by_their_status_or_the_code_a_provider_reports() {
        use slopfarm_downstream::{Error, StatusCode};
        use slopfarm_types::ErrorBody;
        assert!(super::timed_out(&Error::gateway_timeout(
            "the provider did not answer in time"
        )));
        // OpenRouter's in a stream, seen live on 2026-12-11.
        let reported = ErrorBody {
            code: Some(504.into()),
            ..ErrorBody::new("server_error", "A Timeout Occurred")
        };
        assert!(super::timed_out(&Error::from_body(
            StatusCode::BAD_GATEWAY,
            Box::new(reported)
        )));
        assert!(!super::timed_out(&Error::bad_gateway(
            "the provider streamed no answer"
        )));
    }

    #[test]
    fn checking_neither_reads_nor_creates_files() {
        let dir = crate::temp_dir();
        let check = |text: &str| {
            let text = text.replace("$DIR", &dir.display().to_string());
            Config::parse(&text, Source::Builtin)
                .unwrap()
                .check()
                .map_err(|e| e.to_string())
        };
        let valid = r#"
            [providers.go]
            base_url = "https://opencode.ai/inference/go/openai/v1"
            api_key_file = "$DIR/missing.key"
            [providers.minimax]
            base_url = "https://api.minimax.io/v1"
            plan_price = 55
            [aliases]
            coder = ["go/glm-5.3"]
            [clients.alice]
            key_file = "$DIR/alice"
            [budgets.upstream]
            "go/*" = { "5h" = 2 }
        "#;
        assert_eq!(check(valid), Ok(()));
        assert!(!dir.join("alice").exists(), "no client key is created");
        for (wrong, reason) in [
            ("[aliases]\ncoder = [\"nowhere/m\"]", "is not <provider>/<model>"),
            ("[providers.x]\nbase_url = \"ftp://x\"", "not an http(s) URL"),
            ("[budgets.downstream]\nsmart = { \"1w\" = 1 }", "no window"),
            ("[aliases]\n\"internal/x\" = \"nowhere/m\"", "slopfarm's own"),
            ("[aliases]\n\"slopfarm/x\" = \"nowhere/m\"", "slopfarm's own"),
            ("[providers.x]\nbase_url = \"nope\"", "provider x"),
            (
                "[providers.codex]\nbase_url = \"https://chatgpt.com/backend-api/codex\"\napi_key_file = \"/k\"",
                "signs in on the dashboard",
            ),
            ("[aliases]\na = \"nope/x\"", "alias a"),
            (
                "[providers.x]\nbase_url = \"http://x\"\n[aliases]\na = \"x/*\"",
                "has a `*`",
            ),
            (
                "[providers.x]\nbase_url = \"http://x\"\n[aliases]\n\"a/*/*\" = \"x/*\"",
                "has a `*`",
            ),
            ("[providers.\"a/b\"]\nbase_url = \"http://x\"", "contains '/'"),
            ("[providers.internal]\nbase_url = \"http://x\"", "reserved"),
            (
                "[providers.x]\nbase_url = \"http://x\"\nrouting_models = { \"garden\" = [\"chats\"] }",
                "is not slopfarm/<name>",
            ),
            (
                "[providers.x]\nbase_url = \"http://x\"\ncost_multiplier = { estimated = -1 }",
                "cost multiplier",
            ),
            (
                "[providers.minimax]\nbase_url = \"https://api.minimax.io/v1\"\nplan = true",
                "needs `plan_price`",
            ),
        ] {
            let error = check(wrong).unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
