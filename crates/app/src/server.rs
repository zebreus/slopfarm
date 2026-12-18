//! The server: command line, logging, and serving the API next to the dashboard and the
//! farm, where visitors can donate keys.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::extract::{Path, Request};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Form, Router};
use dioxus::cli_config;
use dioxus::server::{DioxusRouterExt, FullstackState, ServeConfig};
use headers::authorization::Basic;
use headers::{Authorization, HeaderMapExt};
use slopfarm_core::{
    BUILTIN, Benchmarks, BodyCount, CandidateStatus, Config, DatabaseError, Directory, Donation, FetchedPrices,
    Gateway, Judge, Judgment, Limits, ModelTotals, Password, Place, Price, Recommender, Record, Route, SignIns, Source,
    Spending, Store, Tier, Usability,
};

use crate::api::{
    AttemptRow, BenchmarkRow, BenchmarksView, BodiesView, BodyRow, BudgetRow, CandidateRow, ClientRow, ConfiguredModel,
    CoolingRow, Dashboard, DirectoryView, DonationRow, FetchedRow, JudgeView, JudgmentView, LimitsRow, ModelRow,
    PoolView, PriceRow, ProviderRow, RecommendedView, RequestDetail, RequestRow, ReviewRow, SecretRow, Setup,
    SignInRow, Totals, VerdictRow, WindowRow,
};

const USAGE: &str = "usage: slopfarm [CONFIG]\n       slopfarm --check CONFIG\n";

/// The page at `/`.
const FARM: &str = include_str!("farm/index.html");

/// The photos of the farm at `/farm/<name>`, from Unsplash. Their license, the Unsplash
/// License, asks for no attribution.
const PHOTOS: &[(&str, &[u8])] = &[
    // https://unsplash.com/photos/0_fhco1lRqo by Presentsquare
    ("field.webp", include_bytes!("farm/field.webp")),
    // https://unsplash.com/photos/okh4GVtiJDU by Skön Communication
    ("crate.webp", include_bytes!("farm/crate.webp")),
    // https://unsplash.com/photos/0RmLXMMEJKo by Empreinte
    ("tomatoes.webp", include_bytes!("farm/tomatoes.webp")),
    // https://unsplash.com/photos/s0gtfR62Tic by Ashy Anderson
    ("strawberries.webp", include_bytes!("farm/strawberries.webp")),
    // https://unsplash.com/photos/FJGZFxtQWko by Robert Wiedemann
    ("harvester.webp", include_bytes!("farm/harvester.webp")),
    // https://unsplash.com/photos/so8R5rTDTXM by Sergiu Vălenaș
    ("goat.webp", include_bytes!("farm/goat.webp")),
    // https://unsplash.com/photos/CY6MLcLvdX0 by Wolfgang Hasselmann
    ("cow.webp", include_bytes!("farm/cow.webp")),
    // https://unsplash.com/photos/CjOS7xAM8tM by Elsa Noblet
    ("cat.webp", include_bytes!("farm/cat.webp")),
];

type BoxError = Box<dyn std::error::Error + Send + Sync>;

pub fn launch() {
    let (path, check) = arguments().unwrap_or_else(|code| std::process::exit(code));
    let (config, source) = Config::load(path.as_deref()).unwrap_or_else(|error| fail(error));
    if check {
        config.check().unwrap_or_else(|error| fail(error));
        println!("{source} is valid");
        return;
    }
    let otlp = crate::telemetry::init(&config.log, config.otlp.as_ref().map(AsRef::as_ref))
        .unwrap_or_else(|error| fail(error));
    let runtime = tokio::runtime::Runtime::new().unwrap_or_else(|error| fail(error));
    let result = runtime.block_on(serve(config, source));
    if let Err(error) = &result {
        tracing::error!(%error, "slopfarm stopped");
    }
    if let Some(otlp) = otlp {
        otlp.shutdown();
    }
    if result.is_err() {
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

async fn serve(config: Config, source: Source) -> Result<(), BoxError> {
    let store = Store::open(&config.database_path()).await?;
    let (journal, writer) = store.journal(config.retention())?;
    let writer = tokio::spawn(writer);
    let gateway = Gateway::new(&config, journal, store.clone()).await?;
    let state = State::new(&config, &source, store, &gateway);
    let app = router(state, Password::new(&config.password_file())?, gateway);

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

/// The farm at `/` with its photos below `/farm/` and its donations at `/donate`, the API
/// below `/v1` and the dashboard at `/stats`. The dashboard and the data and code that it
/// loads ask for the password.
fn router(state: State, password: Password, gateway: Gateway) -> Router {
    let password = Arc::new(password);
    let store = state.store.clone();
    let dashboard = Router::<FullstackState>::new()
        .register_server_functions()
        .serve_static_assets()
        .route("/stats", get(FullstackState::render_handler))
        .with_state(FullstackState::new(ServeConfig::new(), crate::ui::App))
        .layer(Extension(Arc::new(state)))
        .layer(middleware::from_fn(move |request, next| {
            guard(password.clone(), request, next)
        }));
    Router::new()
        .route("/", get(|| async { Html(FARM) }))
        .route("/farm/{photo}", get(photo))
        .route("/donate", post(donate).with_state(store))
        .merge(dashboard)
        .merge(slopfarm_downstream::router(gateway))
}

/// A photo of the farm.
async fn photo(Path(name): Path<String>) -> Response {
    let Some((_, photo)) = PHOTOS.iter().find(|(photo, _)| *photo == name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let headers = [
        (header::CONTENT_TYPE, "image/webp"),
        (header::CACHE_CONTROL, "public, max-age=86400"),
    ];
    (headers, *photo).into_response()
}

/// The most characters of a donated key, its URL or its notes.
const DONATION_LENGTH: usize = 10_000;

/// A key that a visitor of the farm donates, as its form sends it.
#[derive(serde::Deserialize)]
struct DonationForm {
    key: String,
    url: String,
    notes: String,
}

/// Keeps a donated key for the dashboard and sends the donor back to the farm's thanks.
async fn donate(axum::extract::State(store): axum::extract::State<Store>, Form(form): Form<DonationForm>) -> Response {
    let (key, url, notes) = (form.key.trim(), form.url.trim(), form.notes.trim());
    let long = [key, url, notes]
        .iter()
        .any(|field| field.chars().count() > DONATION_LENGTH);
    if key.is_empty() || url.is_empty() || long {
        let ask =
            format!("Bitte einen Schlüssel und seine URL angeben, mit höchstens {DONATION_LENGTH} Zeichen je Feld.");
        return (StatusCode::BAD_REQUEST, ask).into_response();
    }
    let donation = Donation {
        key: key.to_owned(),
        url: url.to_owned(),
        notes: notes.to_owned(),
        at: SystemTime::now(),
    };
    match store.donate(&donation).await {
        Ok(true) => Redirect::to("/#danke").into_response(),
        Ok(false) => (
            StatusCode::TOO_MANY_REQUESTS,
            "Die Saatgutbank ist für heute voll. Komm morgen wieder.",
        )
            .into_response(),
        Err(error) => {
            tracing::warn!(%error, "cannot keep a donated key");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Lets a request through that carries the password, with any user name, and else asks
/// for it.
async fn guard(password: Arc<Password>, request: Request, next: Next) -> Response {
    let given = request.headers().typed_get::<Authorization<Basic>>();
    if given.is_some_and(|given| password.is(given.password())) {
        return next.run(request).await;
    }
    let ask = [(header::WWW_AUTHENTICATE, r#"Basic realm="slopfarm", charset="UTF-8""#)];
    (StatusCode::UNAUTHORIZED, ask).into_response()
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
    directory: Option<Directory>,
    benchmarks: Option<Benchmarks>,
    routers: Vec<Recommender>,
    setup: Setup,
    judge: Option<Judge>,
    bodies: BodyCount,
    pub(crate) sign_ins: SignIns,
}

impl State {
    fn new(config: &Config, source: &Source, store: Store, gateway: &Gateway) -> Self {
        let (routers, retention) = (gateway.routers(), config.retention());
        let setup = Setup {
            source: source.to_string(),
            prices: (config.price_list().into_iter())
                .map(|listed| price_row(listed.pattern, &listed.price, listed.published))
                .collect(),
            hide_secrets: config.hide_secrets,
            image_networks: config.image_networks.iter().map(ToString::to_string).collect(),
            otlp: config.otlp.as_ref().map(ToString::to_string),
            password_file: config.password_file().display().to_string(),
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
                    uncensored: (p.dialect().uncensored().into_iter().chain(p.uncensored.iter().copied()))
                        .collect::<BTreeSet<_>>()
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                    models: (p.models.iter())
                        .map(|(model, m)| ConfiguredModel {
                            model: model.clone(),
                            lacks: m.lacks.iter().map(ToString::to_string).collect(),
                            context: m.context,
                            uncensored: m.uncensored.iter().map(ToString::to_string).collect(),
                        })
                        .collect(),
                    cost_multiplier: (p.cost_multiplier.estimated, p.cost_multiplier.reported),
                    plan: p.on_plan(),
                    reports_costs: p.dialect().reports_costs(),
                    routing_models: (p.routing_models.iter())
                        .filter(|(model, _)| routers.iter().any(|router| router.name() == *model))
                        .map(|(model, roles)| (model.clone(), roles.iter().map(|r| r.name().into()).collect()))
                        .collect(),
                    searches: p.dialect().searches(p.on_plan()),
                    serves_models: p.dialect().serves_models(),
                })
                .collect(),
            aliases: config
                .aliases
                .iter()
                .map(|(alias, targets)| (alias.clone(), targets.list().to_vec()))
                .collect(),
            keep: retention.records.map(|records| records.as_secs()),
            keep_bodies: retention.bodies.as_secs(),
            body_limit_mb: retention.body_limit / 1_000_000,
        };
        Self {
            bodies: BodyCount::new(store.clone()),
            store,
            spending: gateway.spending(),
            limits: gateway.limits(),
            fetched: gateway.fetched_prices(),
            directory: gateway.directory(),
            benchmarks: gateway.benchmarks(),
            routers,
            setup,
            judge: config.judge.clone(),
            sign_ins: gateway.sign_ins(),
        }
    }

    pub async fn dashboard(&self) -> Result<Dashboard, DatabaseError> {
        let now = SystemTime::now();
        let day = now - Duration::from_secs(24 * 60 * 60);
        let totals = self.store.totals(day).await?;
        // Each of these waits for its first value at start, so they wait at once.
        let (limits, directory, benchmarks, bodies) = tokio::join!(
            self.limits.status(),
            async { Some(self.directory.as_ref()?.status().await) },
            async { Some(benchmarks_view(self.benchmarks.as_ref()?, now).await) },
            self.bodies.usage(),
        );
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
            recent: (self.store.recent(50).await?.into_iter())
                .map(|(id, r)| request_row(id, r, now))
                .collect(),
            budgets: (self.spending.status().into_iter())
                .map(|b| BudgetRow {
                    pattern: b.pattern,
                    layer: b.layer.into(),
                    windows: (b.windows.into_iter())
                        .map(|w| {
                            let again = w.used_up.then(|| slopfarm_downstream::seconds(w.frees));
                            (w.window, w.spent, w.limit, again)
                        })
                        .collect(),
                    chars_per_second: b.chars_per_second,
                    free_again: b.free_again,
                    exceeded: b.exceeded,
                    answering: b.answering,
                    waiting: b.waiting,
                })
                .collect(),
            limits: (limits.into_iter())
                .map(|p| LimitsRow {
                    age: p.windows.as_ref().map(|(at, _)| secs(*at, now)),
                    error: p.error,
                    windows: (p.windows.into_iter().flat_map(|(_, windows)| windows))
                        .map(|w| WindowRow {
                            name: w.name,
                            used: w.used,
                            detail: w.detail,
                            resets_in: w.resets_at.filter(|at| *at > now).map(|at| secs(now, at)),
                        })
                        .collect(),
                    models: (p.models.into_iter()).map(|m| (m.model, m.usd, m.window)).collect(),
                    points: (p.points.into_iter())
                        .map(|p| (p.model, p.window, p.seen, p.expected))
                        .collect(),
                    learned: p.learned.map(|(share, used)| (share, used.months, used.usd)),
                    pace: p.pace,
                    provider: p.provider,
                })
                .collect(),
            fetched: (self.fetched.status().into_iter())
                .map(|p| FetchedRow {
                    age: p.prices.as_ref().map(|(at, _)| secs(*at, now)),
                    prices: (p.prices.iter().flat_map(|(_, prices)| prices.iter()))
                        .map(|(model, price)| price_row(model.clone(), price, true))
                        .collect(),
                    error: p.error,
                    provider: p.provider,
                })
                .collect(),
            directory: directory.map(|status| DirectoryView {
                providers: status.providers,
                models: status.models,
                priced: status.priced,
                age: status.fetched.map(|at| secs(at, now)),
                error: status.error,
            }),
            judge: match &self.judge {
                Some(judge) => Some(self.judge_view(judge, now).await?),
                None => None,
            },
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
            benchmarks,
            routing_models: {
                let mut views = Vec::new();
                for router in &self.routers {
                    views.push(self.recommended_view(router, now, day).await?);
                }
                views
            },
            hidden: (self.store.hidden_secrets().await?.into_iter().rev())
                .map(|h| SecretRow {
                    age: secs(h.at, now),
                    kind: h.kind,
                    secret: h.secret,
                    placeholder: h.placeholder,
                })
                .collect(),
            donations: (self.store.donations().await?.into_iter())
                .map(|d| DonationRow {
                    age: secs(d.at, now),
                    key: d.key,
                    url: d.url,
                    notes: d.notes,
                })
                .collect(),
            sign_ins: (self.sign_ins.status().into_iter())
                .map(|s| SignInRow {
                    provider: s.provider,
                    account: s.account,
                    plan: s.plan,
                    expires_in: s.expires.map(|at| secs(now, at)),
                    device: s.device,
                    error: s.error,
                })
                .collect(),
            bodies: BodiesView {
                requests: bodies.requests,
                size: bodies.size,
                stored: bodies.stored,
                oldest_age_secs: bodies.oldest.map(|at| secs(at, now)),
            },
        })
    }

    /// The judge's verdicts and the answers it leaves for review, of the last 7 days.
    async fn judge_view(&self, judge: &Judge, now: SystemTime) -> Result<JudgeView, DatabaseError> {
        let week = now - Duration::from_secs(7 * 24 * 60 * 60);
        let verdicts = self.store.verdicts(week).await?.into_iter();
        let review = self.store.flagged(week, judge.review_at).await?.into_iter();
        Ok(JudgeView {
            model: judge.model.clone(),
            refuse_at: judge.refuse_at,
            object_at: judge.object_at,
            review_at: judge.review_at,
            verdicts: verdicts
                .map(|v| {
                    let [refuses, objects, unable, complies, none] = v.counts;
                    VerdictRow {
                        target: v.target,
                        refuses,
                        objects,
                        unable,
                        complies,
                        none,
                        mean_refuses: v.refuses,
                        mean_objects: v.objects,
                    }
                })
                .collect(),
            review: review
                .map(|(id, r, target, judgment)| ReviewRow {
                    request: request_row(id, r, now),
                    target,
                    judgment: judgment_view(judgment),
                })
                .collect(),
        })
    }

    /// The providers that a request went to, each with the judge's attempts on its answer,
    /// and its kept bodies.
    pub async fn request(&self, id: i64) -> Result<RequestDetail, DatabaseError> {
        let mut attempts: Vec<AttemptRow> = Vec::new();
        for (n, judges, a) in self.store.attempts(id).await? {
            let row = AttemptRow {
                n,
                provider: a.provider.to_string(),
                model: a.model,
                effort: a.effort,
                status: a.status,
                error: a.error,
                code: a.code,
                judgment: a.judgment.map(judgment_view),
                judge: Vec::new(),
                duration_ms: ms(a.duration),
                cost: a.cost,
                charged: a.charged,
            };
            match judges.and_then(|judged| attempts.iter_mut().find(|a| a.n == judged)) {
                Some(judged) => judged.judge.push(row),
                None => attempts.push(row),
            }
        }
        let bodies = self.store.bodies(id).await?.into_iter();
        Ok(RequestDetail {
            attempts,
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
        let name = recommender.name();
        let status = recommender.status();
        let usage = self.store.targets(name, day).await?;
        let routes = self.store.routes(name, day).await?;
        let searches = |p: &&ProviderRow| {
            p.searches
                && (p.routing_models.iter()).any(|(model, roles)| model == name && roles.iter().any(|r| r == "search"))
        };
        Ok(RecommendedView {
            name: name.into(),
            search: self
                .setup
                .providers
                .iter()
                .filter(searches)
                .map(|p| p.name.clone())
                .collect(),
            age: status.built.map(|at| secs(at, now)),
            errors: status.errors,
            usage: usage.into_iter().map(model_row).collect(),
            routes: (routes.into_iter())
                .map(|(route, n)| (route.name().into(), route.grace(), n))
                .collect(),
            pools: (status.pools.into_iter())
                .map(|pool| PoolView {
                    role: pool.role.name().into(),
                    floor: pool.scoring.floor,
                    preference: pool.scoring.preference,
                    most: pool.most,
                    tokens: pool.tokens,
                    candidates: pool.candidates.into_iter().map(|c| candidate_row(c, now)).collect(),
                })
                .collect(),
        })
    }
}

/// A candidate of a routing model for the dashboard.
fn candidate_row(c: CandidateStatus, now: SystemTime) -> CandidateRow {
    CandidateRow {
        target: c.candidate.target(),
        input: c.input.into_iter().map(Into::into).collect(),
        effort: c.candidate.effort.map_or("default".into(), |effort| effort.to_string()),
        benchmark: c.candidate.benchmark,
        score: c.candidate.score,
        uncensored: c.candidate.uncensored.iter().map(ToString::to_string).collect(),
        tier: match c.candidate.pricing.tier() {
            Tier::Free => "free",
            Tier::Plan => "plan",
            Tier::Usage => "by use",
        }
        .into(),
        rates: (c.candidate.pricing.rates()).map(|r| (r.cached(), r.output)),
        context: c.candidate.context,
        answer: c.candidate.answer,
        answers: c.candidate.answers,
        expected: c.quote.usd,
        pace: c.quote.pace,
        unusable: match c.usability {
            Usability::Usable => None,
            Usability::Unusable { until, reason } => Some((reason, until.map(|until| secs(now, until)))),
        },
        chance: c.chance,
        prompts: c.prompts,
        cache_secs: c.cache.as_secs(),
        blobs: c.blobs,
    }
}

/// A request as the dashboard lists it.
fn request_row(id: i64, r: Record, now: SystemTime) -> RequestRow {
    RequestRow {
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
        code: r.code,
        prompt_tokens: r.prompt_tokens,
        completion_tokens: r.completion_tokens,
        ttft_ms: r.ttft.map(ms),
        duration_ms: ms(r.duration),
        attempts: r.attempts,
        cost: r.cost,
        charged: r.charged,
        throttled: r.throttled,
        search_provider: r.search_provider.map(|p| p.to_string()),
        search_cost: r.search_cost,
        route: r.route.map(|route| route.name().into()),
        grace: r.route.and_then(Route::grace),
    }
}

fn judgment_view(judgment: Judgment) -> JudgmentView {
    JudgmentView {
        verdict: judgment.verdict.to_string(),
        refuses: judgment.refuses,
        objects: judgment.objects,
        unable: judgment.unable,
        complies: judgment.complies,
        none: judgment.none,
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
        median_ttft_ms: m.median_ttft.map(ms),
        output_per_second: m.output_per_second,
        cost: m.cost,
        charged: m.charged,
    }
}

/// A price as the dashboard shows it, for a pattern of `<provider>/<model>` or a model.
fn price_row(pattern: String, price: &Price, published: bool) -> PriceRow {
    PriceRow {
        pattern,
        input: price.input,
        output: price.output,
        cached_input: price.cached_input,
        published,
    }
}

/// A duration in whole milliseconds.
fn ms(duration: Duration) -> u64 {
    duration.as_millis() as u64
}

/// The seconds from one time to a later one, rounded up as waits are; 0 if it is not
/// later.
fn secs(from: SystemTime, to: SystemTime) -> u64 {
    slopfarm_downstream::seconds(to.duration_since(from).unwrap_or_default())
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
    use std::collections::BTreeSet;

    use axum::body::Body;
    use tower::ServiceExt;

    use super::*;

    /// The farm shows every photo that slopfarm serves, and slopfarm serves every photo
    /// that the farm shows.
    #[test]
    fn the_farm_shows_the_photos_it_serves() {
        let shown: BTreeSet<_> = (FARM.split("\"/farm/").skip(1))
            .filter_map(|rest| rest.split_once('"').map(|(name, _)| name))
            .collect();
        let served: BTreeSet<_> = PHOTOS.iter().map(|(name, _)| *name).collect();
        assert_eq!(shown, served);
    }

    /// The whole of slopfarm with the builtin configuration, its database in `dir` and the
    /// password `secret`.
    async fn app(dir: &std::path::Path) -> Router {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("password"), "secret\n").unwrap();
        let config = format!("password_file = \"{}/password\"", dir.display());
        let config = Config::parse(&config, Source::Builtin).unwrap();
        let store = Store::open(&dir.join("slopfarm.db")).await.unwrap();
        let (journal, _) = store.journal(config.retention()).unwrap();
        let gateway = Gateway::new(&config, journal, store.clone()).await.unwrap();
        let state = State::new(&config, &Source::Builtin, store, &gateway);
        // Dioxus serves the dashboard's code from `public/` next to the executable.
        std::fs::create_dir_all(std::env::current_exe().unwrap().with_file_name("public")).unwrap();
        router(state, Password::new(&config.password_file()).unwrap(), gateway)
    }

    /// The farm, its photos and the API are open; the dashboard and its data ask for the
    /// password, with any user name.
    #[tokio::test]
    async fn the_dashboard_asks_for_the_password() {
        let dir = std::env::temp_dir().join(format!("slopfarm-password-test-{}", std::process::id()));
        let app = app(&dir).await;
        let get = |path: &str, user: Option<(&str, &str)>| {
            let mut request = axum::http::Request::get(path).body(Body::empty()).unwrap();
            if let Some((user, password)) = user {
                request.headers_mut().typed_insert(Authorization::basic(user, password));
            }
            app.clone().oneshot(request)
        };

        let farm = get("/", None).await.unwrap();
        assert_eq!(farm.status(), StatusCode::OK);
        let farm = axum::body::to_bytes(farm.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&farm).contains("href=\"/stats\""));
        for (name, _) in PHOTOS {
            let photo = get(&format!("/farm/{name}"), None).await.unwrap();
            assert_eq!(photo.headers()[header::CONTENT_TYPE], "image/webp", "{name}");
        }
        assert_eq!(
            get("/farm/barn.webp", None).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(get("/v1/models", None).await.unwrap().status(), StatusCode::OK);
        for path in ["/stats", "/api/dashboard"] {
            let asked = get(path, None).await.unwrap();
            assert_eq!(asked.status(), StatusCode::UNAUTHORIZED, "{path}");
            assert!(
                asked.headers()[header::WWW_AUTHENTICATE]
                    .to_str()
                    .unwrap()
                    .starts_with("Basic ")
            );
            let wrong = get(path, Some(("anyone", "wrong"))).await.unwrap();
            assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED, "{path}");
        }
        let data = get("/api/dashboard", Some(("anyone", "secret"))).await.unwrap();
        assert_eq!(data.status(), StatusCode::OK);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The farm's form donates a key with its URL and notes to the dashboard, but neither
    /// a key without its URL nor an overlong one.
    #[tokio::test]
    async fn donated_keys_reach_the_dashboard() {
        let dir = std::env::temp_dir().join(format!("slopfarm-donation-test-{}", std::process::id()));
        let app = app(&dir).await;
        for sent in ["action=\"/donate\"", "name=\"key\"", "name=\"url\"", "name=\"notes\""] {
            assert!(FARM.contains(sent), "{sent}");
        }
        let donate = |form: String| {
            let request = axum::http::Request::post("/donate")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap();
            app.clone().oneshot(request)
        };
        // Spaces around a field are dropped.
        let kept = donate("key=+sk-gift+&url=https%3A%2F%2Fapi.example.com%2Fv1&notes=Gie%C3%9Fen".into());
        let kept = kept.await.unwrap();
        assert_eq!(kept.status(), StatusCode::SEE_OTHER);
        assert_eq!(kept.headers()[header::LOCATION], "/#danke");
        for refused in [
            "key=sk-gift&url=+&notes=".into(),
            format!("key={}&url=a&notes=", "k".repeat(DONATION_LENGTH + 1)),
        ] {
            assert_eq!(donate(refused).await.unwrap().status(), StatusCode::BAD_REQUEST);
        }

        let mut request = axum::http::Request::get("/api/dashboard").body(Body::empty()).unwrap();
        request
            .headers_mut()
            .typed_insert(Authorization::basic("anyone", "secret"));
        let dashboard = app.oneshot(request).await.unwrap().into_body();
        let dashboard = axum::body::to_bytes(dashboard, usize::MAX).await.unwrap();
        let dashboard: Dashboard = serde_json::from_slice(&dashboard).unwrap();
        let shown: Vec<_> = (dashboard.donations.iter())
            .map(|d| (d.key.as_str(), d.url.as_str(), d.notes.as_str()))
            .collect();
        assert_eq!(shown, [("sk-gift", "https://api.example.com/v1", "Gießen")]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The Providers card names only the routing models that exist, none without the
    /// benchmarks, with each provider's roles there, and marks the providers on a plan.
    #[tokio::test]
    async fn providers_show_their_plans_and_the_routing_models_that_exist() {
        let dir = std::env::temp_dir().join(format!("slopfarm-server-test-{}", std::process::id()));
        let providers = "[providers.a]\nbase_url = \"http://a/v1\"\nplan_price = 55\n\
                         [providers.b]\nbase_url = \"http://b/v1\"\nrouting_models = {}\n";
        let benchmarks = format!("[artificial_analysis]\napi_key_file = \"{}/aa.key\"\n", dir.display());
        let roles = ["chats", "decisions", "judge", "search"].map(String::from).to_vec();
        let recommended = vec![("slopfarm/recommended-option".to_owned(), roles)];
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
