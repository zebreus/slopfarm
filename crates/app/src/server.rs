//! The server: command line, logging, and serving the API next to the dashboard.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::Extension;
use dioxus::cli_config;
use slopfarm_core::{
    BUILTIN, Benchmarks, Config, DatabaseError, FetchedPrices, Gateway, Limits, ModelTotals, Place, Recommender,
    Source, Spending, Store, Tier, Usability,
};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::api::{
    AttemptRow, BenchmarkRow, BenchmarksView, BodiesView, BodyRow, BudgetRow, CandidateRow, ClientRow, CoolingRow,
    Dashboard, FetchedRow, LimitsRow, ModelRow, PriceRow, ProviderRow, RecommendedView, RequestDetail, RequestRow,
    Setup, Totals, WindowRow,
};

const USAGE: &str = "usage: slopfarm [CONFIG]\n       slopfarm --check CONFIG\n";

type BoxError = Box<dyn std::error::Error + Send + Sync>;

pub fn launch() {
    let (path, check) = arguments().unwrap_or_else(|code| std::process::exit(code));
    let (config, source) = Config::load(path.as_deref()).unwrap_or_else(|error| fail(error));
    if check {
        config.check().unwrap_or_else(|error| fail(error));
        println!("{source} is valid");
        return;
    }
    init_logging(&config.log).unwrap_or_else(|error| fail(format!("invalid log filter {:?}: {error}", config.log)));
    let runtime = tokio::runtime::Runtime::new().unwrap_or_else(|error| fail(error));
    if let Err(error) = runtime.block_on(serve(config, source)) {
        tracing::error!(%error, "slopfarm stopped");
        std::process::exit(1);
    }
}

/// The configuration file from the command line, and whether only to check it; or
/// the exit code.
fn arguments() -> Result<(Option<PathBuf>, bool), i32> {
    let mut args = std::env::args_os().skip(1);
    match (args.next(), args.next(), args.next()) {
        (None, ..) => Ok((None, false)),
        (Some(arg), None, _) if arg == "-h" || arg == "--help" => {
            print!("{}", help());
            Err(0)
        }
        (Some(arg), None, _) if !arg.to_string_lossy().starts_with('-') => Ok((Some(arg.into()), false)),
        (Some(arg), Some(path), None) if arg == "--check" => Ok((Some(path.into()), true)),
        _ => {
            eprint!("{USAGE}");
            Err(2)
        }
    }
}

fn help() -> String {
    let paths: Vec<_> = slopfarm_core::standard_paths()
        .map(|p| format!("  {}", p.display()))
        .collect();
    format!(
        "slopfarm, an OpenAI-compatible LLM gateway\n\n{USAGE}\n\
         CONFIG is a TOML file. Without it, slopfarm reads the first of\n{}\n\
         and else uses the builtin configuration, which follows. --check checks\n\
         CONFIG without reading or creating the files it names.\n\n{BUILTIN}",
        paths.join("\n"),
    )
}

fn fail(error: impl std::fmt::Display) -> ! {
    eprintln!("slopfarm: {error}");
    std::process::exit(1)
}

/// Logs to the systemd journal when the service runs under systemd, else to stdout.
fn init_logging(filter: &str) -> Result<(), BoxError> {
    let registry = tracing_subscriber::registry().with(tracing_subscriber::EnvFilter::try_new(filter)?);
    // systemd sets JOURNAL_STREAM when it connects stderr to the journal.
    if std::env::var_os("JOURNAL_STREAM").is_some()
        && let Ok(journald) = tracing_journald::layer()
    {
        registry
            .with(journald.with_syslog_identifier("slopfarm".into()))
            .try_init()?;
    } else {
        registry.with(tracing_subscriber::fmt::layer()).try_init()?;
    }
    Ok(())
}

async fn serve(config: Config, source: Source) -> Result<(), BoxError> {
    let store = Store::open(&config.database_path()).await?;
    let (journal, writer) = store.journal(config.retention())?;
    let writer = tokio::spawn(writer);
    let gateway = Gateway::new(&config, journal, store.clone()).await?;
    let state = Arc::new(State::new(&config, &source, store, &gateway));
    let app = dioxus::server::router(crate::ui::App)
        .layer(Extension(state))
        .merge(slopfarm_downstream::router(gateway));

    // Under `dx serve`, dx decides the address and proxies to it.
    let addr = if cli_config::is_cli_enabled() {
        cli_config::fullstack_address_or_localhost()
    } else {
        config.listen
    };
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|error| format!("cannot listen on {addr}: {error}"))?;
    tracing::info!(config = %source, database = %config.database_path().display(), "listening on http://{addr}");
    slopfarm_downstream::serve(listener, app, shutdown()).await?;

    // The server dropped the gateway, so the writer stores what is left and stops.
    writer.await?;
    tracing::info!("stopped");
    Ok(())
}

/// Resolves on SIGINT or SIGTERM.
async fn shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("signal handlers can be installed");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    tracing::info!("shutting down; waiting for open requests");
}

/// What the dashboard needs on the server.
pub struct State {
    store: Store,
    spending: Spending,
    limits: Limits,
    fetched: FetchedPrices,
    benchmarks: Option<Benchmarks>,
    routers: Vec<Recommender>,
    setup: Setup,
}

impl State {
    fn new(config: &Config, source: &Source, store: Store, gateway: &Gateway) -> Self {
        let routers = gateway.routers();
        let setup = Setup {
            source: source.to_string(),
            prices: config
                .price_list()
                .into_iter()
                .map(|listed| PriceRow {
                    pattern: listed.pattern,
                    input: listed.price.input,
                    output: listed.price.output,
                    cached_input: listed.price.cached_input,
                    published: listed.published,
                })
                .collect(),
            hide_secrets: config.hide_secrets,
            clients: config
                .clients
                .iter()
                .map(|(name, client)| ClientRow {
                    name: name.clone(),
                    key_file: config.key_file(name).display().to_string(),
                    models: client.models.clone(),
                    expires: client.expires.map(|date| date.to_string()),
                    internal: client.internal,
                })
                .collect(),
            providers: config
                .providers
                .iter()
                .map(|(name, p)| ProviderRow {
                    name: name.clone(),
                    base_url: p.base_url.clone(),
                    has_key: p.api_key_file.is_some(),
                    dialect: p.dialect().to_string(),
                    lacks: p.capabilities().lacks().map(|f| f.to_string()).collect(),
                    cost_multiplier: (p.cost_multiplier.estimated, p.cost_multiplier.reported),
                    plan: p.on_plan(),
                    routing_models: (p.routing_models.iter())
                        .filter(|m| routers.iter().any(|router| router.model() == **m))
                        .map(|m| m.name().into())
                        .collect(),
                })
                .collect(),
            aliases: config
                .aliases
                .iter()
                .map(|(alias, targets)| (alias.clone(), targets.list().to_vec()))
                .collect(),
            keep_days: config.database.keep_days,
            keep_days_body: config.retention().bodies.as_secs() / 86_400,
            body_limit_mb: config.retention().body_limit / 1_000_000,
        };
        Self {
            store,
            spending: gateway.spending(),
            limits: gateway.limits(),
            fetched: gateway.fetched_prices(),
            benchmarks: gateway.benchmarks(),
            routers,
            setup,
        }
    }

    pub async fn dashboard(&self) -> Result<Dashboard, DatabaseError> {
        let now = SystemTime::now();
        let day = now - Duration::from_secs(24 * 60 * 60);
        let ms = |d: Duration| d.as_millis() as u64;
        let totals = self.store.totals(day).await?;
        Ok(Dashboard {
            setup: self.setup.clone(),
            day: Totals {
                requests: totals.requests,
                errors: totals.errors,
                prompt_tokens: totals.prompt_tokens,
                completion_tokens: totals.completion_tokens,
                mean_ttft_ms: totals.mean_ttft.map(ms),
                mean_duration_ms: totals.mean_duration.map(ms),
                cost: totals.cost,
            },
            models: self.store.models(day).await?.into_iter().map(model_row).collect(),
            recent: self
                .store
                .recent(50)
                .await?
                .into_iter()
                .map(|(id, r)| RequestRow {
                    id,
                    age_secs: secs(r.at, now),
                    client: r.client.map(|c| c.to_string()),
                    endpoint: r.endpoint.into_owned(),
                    model: r.model,
                    provider: r.provider.to_string(),
                    upstream_model: r.upstream_model,
                    stream: r.stream,
                    status: r.status,
                    error: r.error,
                    prompt_tokens: r.prompt_tokens,
                    completion_tokens: r.completion_tokens,
                    ttft_ms: r.ttft.map(ms),
                    duration_ms: ms(r.duration),
                    attempts: r.attempts,
                    cost: r.cost,
                    throttled: r.throttled,
                })
                .collect(),
            budgets: self
                .spending
                .status()
                .await?
                .into_iter()
                .map(|b| BudgetRow {
                    pattern: b.pattern,
                    upstream: b.upstream,
                    windows: b.windows,
                    chars_per_second: b.chars_per_second,
                    exceeded: b.exceeded,
                    answering: b.answering,
                    waiting: b.waiting,
                })
                .collect(),
            limits: self
                .limits
                .status()
                .await
                .into_iter()
                .map(|p| {
                    let quota = p.quota.as_ref().map(|(_, quota)| quota);
                    LimitsRow {
                        age: p.quota.as_ref().map(|(at, _)| secs(*at, now)),
                        error: p.error,
                        windows: (quota.into_iter().flat_map(|q| &q.windows))
                            .map(|w| WindowRow {
                                name: w.name.clone(),
                                used: w.used,
                                detail: w.detail.clone(),
                                resets_in: w
                                    .resets_at
                                    .and_then(|at| at.duration_since(now).ok())
                                    .map(|d| d.as_secs()),
                                exhausted: w.exhausted,
                            })
                            .collect(),
                        models: (quota.into_iter().flat_map(|q| &q.models))
                            .map(|m| (m.model.clone(), m.usd, m.window.clone()))
                            .collect(),
                        provider: p.provider,
                    }
                })
                .collect(),
            fetched: (self.fetched.status().into_iter())
                .map(|p| FetchedRow {
                    age: p.prices.as_ref().map(|(at, _)| secs(*at, now)),
                    prices: (p.prices.iter().flat_map(|(_, prices)| prices.iter()))
                        .map(|(model, price)| (model.clone(), price.input, price.cached_input, price.output))
                        .collect(),
                    error: p.error,
                    provider: p.provider,
                })
                .collect(),
            cooling: self
                .limits
                .cooldowns()
                .into_iter()
                .map(|c| CoolingRow {
                    seconds: secs(now, c.until),
                    target: c.target,
                    failures: c.failures,
                    reason: c.reason,
                })
                .collect(),
            benchmarks: match &self.benchmarks {
                Some(benchmarks) => Some(benchmarks_view(benchmarks, now).await),
                None => None,
            },
            routing_models: {
                let mut views = Vec::new();
                for router in &self.routers {
                    views.push(self.recommended_view(router, now, day).await?);
                }
                views
            },
            hidden: self.store.hidden_secrets().await?,
            bodies: {
                let usage = self.store.body_usage().await?;
                BodiesView {
                    requests: usage.requests,
                    size: usage.size,
                    stored: usage.stored,
                    oldest_age_secs: usage.oldest.map(|at| secs(at, now)),
                }
            },
        })
    }

    /// The providers that a request went to, and its kept bodies.
    pub async fn request(&self, id: i64) -> Result<RequestDetail, DatabaseError> {
        let attempts = self.store.attempts(id).await?.into_iter();
        let bodies = self.store.bodies(id).await?.into_iter();
        Ok(RequestDetail {
            attempts: attempts
                .map(|a| AttemptRow {
                    provider: a.provider.to_string(),
                    model: a.model,
                    effort: a.effort,
                    status: a.status,
                    error: a.error,
                    duration_ms: a.duration.as_millis() as u64,
                    cost: a.cost,
                })
                .collect(),
            bodies: bodies
                .map(|(place, size)| BodyRow {
                    attempt: place.attempt,
                    exchange: place.exchange,
                    answer: place.answer,
                    size,
                })
                .collect(),
        })
    }

    /// A body as text; a JSON body pretty-printed.
    pub async fn body(&self, request: i64, attempt: u32, exchange: u32, answer: bool) -> Result<String, DatabaseError> {
        let place = Place {
            request,
            attempt,
            exchange,
            answer,
        };
        let body = self.store.body(place).await?;
        Ok(match serde_json::from_slice::<serde_json::Value>(&body) {
            Ok(json) => serde_json::to_string_pretty(&json).unwrap_or_default(),
            Err(_) => String::from_utf8_lossy(&body).into_owned(),
        })
    }

    /// A routing model for the dashboard: its usage and its candidates.
    async fn recommended_view(
        &self,
        recommender: &Recommender,
        now: SystemTime,
        day: SystemTime,
    ) -> Result<RecommendedView, DatabaseError> {
        let model = recommender.model();
        let status = recommender.status().await?;
        let usage = self.store.targets(model.name(), day).await?;
        Ok(RecommendedView {
            name: model.name().into(),
            floor: recommender.floor(),
            preference: recommender.preference(),
            age: status.built.map(|at| secs(at, now)),
            errors: status.errors,
            usage: usage.into_iter().map(model_row).collect(),
            tokens: status.tokens,
            candidates: (status.candidates.into_iter())
                .map(|c| CandidateRow {
                    target: c.candidate.target(),
                    effort: c.candidate.effort.map_or("default".into(), |effort| effort.to_string()),
                    benchmark: c.candidate.benchmark,
                    intelligence: c.candidate.intelligence,
                    tier: match c.candidate.tier {
                        Tier::Free => "free",
                        Tier::Plan => "plan",
                        Tier::Usage => "by use",
                    }
                    .into(),
                    rates: (c.candidate.rates).map(|r| (r.cached_input.unwrap_or(r.input), r.output)),
                    answer: c.candidate.answer,
                    expected: c.expected,
                    unusable: match c.usability {
                        Usability::Usable => None,
                        Usability::Unusable { until, reason } => Some((reason, until.map(|until| secs(now, until)))),
                    },
                    chance: c.chance,
                    conversations: c.conversations,
                })
                .collect(),
        })
    }
}

fn model_row(m: ModelTotals) -> ModelRow {
    ModelRow {
        model: m.model,
        requests: m.requests,
        errors: m.errors,
        prompt_tokens: m.prompt_tokens,
        cached_tokens: m.cached_tokens,
        cache_write_tokens: m.cache_write_tokens,
        completion_tokens: m.completion_tokens,
        median_ttft_ms: m.median_ttft.map(|d| d.as_millis() as u64),
        output_per_second: m.output_per_second,
        cost: m.cost,
        charged: m.charged,
    }
}

/// The whole seconds from one time to a later one; 0 if it is not later.
fn secs(from: SystemTime, to: SystemTime) -> u64 {
    to.duration_since(from).unwrap_or_default().as_secs()
}

/// The benchmarks for the dashboard: the 25 most intelligent models.
async fn benchmarks_view(benchmarks: &Benchmarks, now: SystemTime) -> BenchmarksView {
    let status = benchmarks.status().await;
    BenchmarksView {
        version: status.version,
        age: status.fetched.map(|at| secs(at, now)),
        error: status.error,
        total: status.models.len(),
        current: status.models.iter().filter(|b| b.current).count(),
        top: (status.models.into_iter().take(25))
            .map(|b| BenchmarkRow {
                unlisted: (!b.current).then(|| secs(b.listed, now)),
                name: b.name,
                creator: b.creator,
                intelligence: b.intelligence,
                cost_per_task: b.cost_per_task,
                time_per_task: b.time_per_task,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Providers card names only the routing models that exist, none without the
    /// benchmarks, and marks the providers on a plan.
    #[tokio::test]
    async fn providers_show_their_plans_and_the_routing_models_that_exist() {
        let dir = std::env::temp_dir().join(format!("slopfarm-server-test-{}", std::process::id()));
        let providers = "[providers.a]\nbase_url = \"http://a/v1\"\nplan_price = 55\n\
                         [providers.b]\nbase_url = \"http://b/v1\"\nrouting_models = []\n";
        let benchmarks = format!("[artificial_analysis]\napi_key_file = \"{}/aa.key\"\n", dir.display());
        let recommended = vec!["slopfarm/recommended-option".to_owned()];
        for (at, (benchmarks, expected)) in [("", vec![]), (benchmarks.as_str(), recommended)]
            .into_iter()
            .enumerate()
        {
            let config = Config::parse(&format!("{benchmarks}{providers}"), Source::Builtin).unwrap();
            let store = Store::open(&dir.join(format!("{at}.db"))).await.unwrap();
            let (journal, _) = store.journal(config.retention()).unwrap();
            let gateway = Gateway::new(&config, journal, store.clone()).await.unwrap();
            let state = State::new(&config, &Source::Builtin, store, &gateway);
            let shown: Vec<_> = (state.setup.providers.into_iter())
                .map(|p| (p.plan, p.routing_models))
                .collect();
            assert_eq!(shown, [(true, expected), (false, vec![])], "{benchmarks}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
