//! The dashboard. It shows, and signs in to the accounts of providers whose key is a
//! sign-in; the configuration file is the only way to change anything.

use std::time::Duration;

use dioxus::prelude::*;

use crate::api::{
    self, AttemptRow, BenchmarksView, BodiesView, BodyRow, BudgetRow, ClientRow, ConfiguredModel, CoolingRow,
    Dashboard, DirectoryView, DonationRow, FetchedRow, JudgeView, LimitsRow, ModelRow, PoolView, PriceRow, ProviderRow,
    RecommendedView, RequestRow, ReviewRow, SecretRow, Setup, SignInRow, Totals,
};

const REFRESH: Duration = Duration::from_secs(3);

#[component]
pub fn App() -> Element {
    rsx! {
        document::Link { rel: "icon", href: asset!("/assets/favicon.svg") }
        document::Stylesheet { href: asset!("/assets/main.css") }
        SuspenseBoundary {
            fallback: |_| rsx! { main { class: "wrap", p { class: "muted", "Loading…" } } },
            Live {}
        }
    }
}

/// Loads the dashboard on the server, then refreshes it in the browser.
#[component]
fn Live() -> Element {
    let first = use_server_future(api::dashboard)?;
    let mut latest = use_signal(move || first.read().clone());
    let mut online = use_signal(|| true);
    use_future(move || async move {
        loop {
            sleep(REFRESH).await;
            match api::dashboard().await {
                Ok(dashboard) => {
                    latest.set(Some(Ok(dashboard)));
                    online.set(true);
                }
                Err(_) => online.set(false),
            }
        }
    });

    match latest() {
        Some(Ok(dashboard)) => rsx! { Page { dashboard, online: online() } },
        Some(Err(error)) => rsx! {
            main { class: "wrap", div { class: "alert", "Cannot load the dashboard: {error}" } }
        },
        None => rsx! {},
    }
}

async fn sleep(duration: Duration) {
    #[cfg(feature = "web")]
    gloo_timers::future::sleep(duration).await;
    // The server renders the first view only; it never refreshes.
    #[cfg(not(feature = "web"))]
    {
        let _ = duration;
        std::future::pending::<()>().await;
    }
}

#[component]
fn Page(dashboard: Dashboard, online: bool) -> Element {
    let Dashboard {
        setup,
        day,
        models,
        recent,
        bodies,
        budgets,
        limits,
        fetched,
        directory,
        cooling,
        judge,
        benchmarks,
        routing_models,
        hidden,
        donations,
        sign_ins,
    } = dashboard;
    let image_networks = setup.image_networks.join(", ");
    rsx! {
        header { class: "top",
            div { class: "wrap bar",
                a { class: "brand", href: "/", "slop", span { "farm" } }
                span { class: "tagline", "OpenAI-compatible LLM gateway" }
                span { class: if online { "pulse on" } else { "pulse off" },
                    if online { "live" } else { "offline" }
                }
            }
        }
        main { class: "wrap",
            Connect { setup: setup.clone(), routing_model: routing_models.first().map(|view| view.name.clone()) }
            Tiles { day }
            Models { models }
            for view in routing_models {
                RoutingModel { key: "{view.name}", view }
            }
            if !budgets.is_empty() {
                Budgets { budgets }
            }
            if !sign_ins.is_empty() {
                SignIns { sign_ins }
            }
            if !limits.is_empty() {
                Limits { limits }
            }
            if !cooling.is_empty() {
                Cooling { cooling }
            }
            Providers { setup: setup.clone() }
            Prices { prices: setup.prices.clone(), fetched, directory, providers: setup.providers.clone() }
            Secrets { on: setup.hide_secrets, hidden }
            Donations { donations }
            if let Some(view) = benchmarks {
                Benchmarks { view }
            }
            if !setup.clients.is_empty() {
                Clients { clients: setup.clients.clone() }
            }
            Requests { recent, bodies, keep_bodies: setup.keep_bodies, body_limit_mb: setup.body_limit_mb }
            if let Some(judge) = judge {
                Judge { judge }
            }
        }
        footer {
            div { class: "wrap",
                "Configured by "
                code { "{setup.source}" }
                ". To change anything, edit the file and restart slopfarm. "
                match setup.keep {
                    Some(secs) => rsx! { "Requests are kept for {age(secs)}" },
                    None => rsx! { "Requests are kept forever" },
                }
                match setup.keep_bodies {
                    0 => rsx! { ", their bodies not at all." },
                    secs => rsx! { ", their bodies for {age(secs)} and in at most {setup.body_limit_mb} MB." },
                }
                if let Some(otlp) = &setup.otlp {
                    " Metrics, logs and traces go to "
                    code { "{otlp}" }
                    " over OTLP."
                }
                " Images are fetched only from public addresses"
                if !image_networks.is_empty() {
                    " and from "
                    code { "{image_networks}" }
                }
                "."
                " The password of this page is in "
                code { "{setup.password_file}" }
                "."
            }
        }
    }
}

/// How to point a client at the gateway, with a routing model as an example if one exists,
/// since every client may use it.
#[component]
fn Connect(setup: Setup, routing_model: Option<String>) -> Element {
    // The API shares the dashboard's origin, which the browser knows even behind a
    // proxy; the server renders the path only.
    let origin = use_resource(|| async {
        document::eval("return window.location.origin")
            .join::<String>()
            .await
            .ok()
    });
    let base_url = format!("{}/v1", origin.read().clone().flatten().unwrap_or_default());
    let model = (routing_model.clone())
        .or_else(|| setup.aliases.first().map(|(alias, _)| alias.clone()))
        .or_else(|| (setup.providers.iter().find(|p| p.serves_models)).map(|p| format!("{}/<model>", p.name)))
        .unwrap_or_else(|| "<provider>/<model>".into());
    let auth = if setup.clients.is_empty() {
        ""
    } else {
        " \\\n  -H \"Authorization: Bearer $SLOPFARM_KEY\""
    };
    let example = format!(
        "curl {base_url}/chat/completions{auth} \\\n  -H \"Content-Type: application/json\" \\\n  \
         -d '{{\"model\": \"{model}\", \"stream\": true, \"messages\": [{{\"role\": \"user\", \"content\": \"Hi!\"}}]}}'",
    );
    rsx! {
        section { class: "card connect",
            div {
                h2 { "Base URL" }
                code { class: "url", "{base_url}" }
                p { class: "muted",
                    "Request models as "
                    code { "<provider>/<model>" }
                    if let Some(name) = routing_model {
                        ", by alias, or as a routing model such as "
                        code { "{name}" }
                    } else {
                        " or by alias"
                    }
                    ". "
                    if setup.clients.is_empty() {
                        "The API is open: no client keys are configured."
                    } else {
                        "Each request needs a client key, for the models that its client may use."
                    }
                }
            }
            pre { "{example}" }
        }
    }
}

#[component]
fn Tiles(day: Totals) -> Element {
    let ms = |v: Option<u64>| v.map_or("–".into(), millis);
    rsx! {
        section { class: "tiles", aria_label: "Last 24 hours",
            Tile { label: "Requests · 24 h", value: count(day.requests) }
            Tile { label: "Errors", value: count(day.errors), warn: day.errors > 0 }
            Tile { label: "Prompt tokens", value: count(day.prompt_tokens) }
            Tile { label: "Completion tokens", value: count(day.completion_tokens) }
            Tile { label: "Mean time to first token", value: ms(day.mean_ttft_ms) }
            Tile { label: "Mean duration", value: ms(day.mean_duration_ms) }
            Tile { label: "Cost", value: usd(day.cost) }
        }
    }
}

#[component]
fn Tile(label: String, value: String, #[props(default)] warn: bool) -> Element {
    rsx! {
        div { class: if warn { "tile warn" } else { "tile" },
            div { class: "value", "{value}" }
            div { class: "label", "{label}" }
        }
    }
}

/// The rolling budgets: what each window has left, and what happens past it.
#[component]
fn Budgets(budgets: Vec<BudgetRow>) -> Element {
    rsx! {
        section { class: "card",
            h2 { "Budgets" }
            p { class: "muted", "Budgets limit the models as consumers request them; upstream ones the provider's model that answers, which aliases and the routing models skip once it is used up; client ones what a client's requests count, as for the models they request." }
            div { class: "scroll",
                table { class: "stacks",
                    thead { tr { th { "Limits" } th { "Windows" } th { "State" } } }
                    tbody {
                        for b in budgets {
                            tr { key: "{b.layer}{b.pattern}",
                                td {
                                    code { "{b.pattern}" }
                                    match b.layer.as_str() {
                                        "upstream" => rsx! { span { class: "chip", title: "the provider's model that answers", "upstream" } },
                                        "client" => rsx! { span { class: "chip", title: "the client's requests", "client" } },
                                        _ => rsx! {},
                                    }
                                }
                                td {
                                    for (window, spent, limit, free_in) in b.windows {
                                        WindowLine {
                                            key: "{window}",
                                            name: window,
                                            part: if limit > 0.0 { spent / limit } else { 1.0 },
                                            amount: format!("{} / {}", usd(spent), usd(limit)),
                                            when: free_in.map(|seconds| match b.free_again {
                                                0.0 => format!("free in {}", age(seconds)),
                                                share => format!("{:.0}% free in {}", share * 100.0, age(seconds)),
                                            }),
                                        }
                                    }
                                }
                                td {
                                    match (b.exceeded, b.chars_per_second) {
                                        (false, _) => rsx! { span { class: "status ok", "within" } },
                                        (true, None) if b.layer == "upstream" => rsx! {
                                            span { class: "status bad", title: "aliases and the routing models try their next target; else requests get 429", "skipped" }
                                        },
                                        (true, None) => rsx! { span { class: "status bad", title: "requests get 429", "refusing" } },
                                        (true, Some(pace)) => rsx! {
                                            span { class: "status gone", title: "one request at a time", "throttled · {pace} chars/s" }
                                        },
                                    }
                                    if b.answering { span { class: "chip", "answering" } }
                                    if b.waiting > 0 { span { class: "chip", "{b.waiting} waiting" } }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A window of a budget or a limit: how much of it is used, and when it resets.
#[component]
fn WindowLine(name: String, part: f64, amount: String, when: Option<String>) -> Element {
    rsx! {
        div { class: "window",
            span { class: "muted", "{name}" }
            Meter { part }
            span { class: "num", "{amount}" }
            if let Some(when) = when {
                span { class: "muted", "{when}" }
            }
        }
    }
}

/// The providers whose key is a sign-in to an account, each with a button to sign in.
#[component]
fn SignIns(sign_ins: Vec<SignInRow>) -> Element {
    rsx! {
        section { class: "card",
            h2 { "Sign-ins" }
            p { class: "muted", "Providers whose key is a sign-in to an account, such as Codex with a ChatGPT plan. Signing in shows a code to enter at OpenAI within 15 minutes. A Codex CLI's auth.json signs in too: slopfarm refreshes it at once; then delete the CLI's file, without codex logout, which revokes the tokens. The database keeps the sign-in, and slopfarm refreshes it a day before the access token expires." }
            div { class: "scroll",
                table {
                    thead { tr { th { "Provider" } th { "Account" } th { "Access token" } th { "Sign in" } } }
                    tbody {
                        for row in sign_ins {
                            SignInLine { key: "{row.provider}", row }
                        }
                    }
                }
            }
        }
    }
}

/// A sign-in, with the code to enter while slopfarm waits for it, else a button to sign in.
#[component]
fn SignInLine(row: SignInRow) -> Element {
    let mut failed = use_signal(|| None::<String>);
    let mut pasted = use_signal(String::new);
    let provider = row.provider.clone();
    let start = move |_| {
        let provider = provider.clone();
        async move { failed.set(api::sign_in(provider).await.err().map(|e| e.to_string())) }
    };
    let provider = row.provider.clone();
    let import = move |_| {
        let provider = provider.clone();
        async move {
            let imported = api::import_sign_in(provider, pasted()).await;
            if imported.is_ok() {
                pasted.set(String::new());
            }
            failed.set(imported.err().map(|e| e.to_string()));
        }
    };
    rsx! {
        tr {
            td { code { "{row.provider}" } }
            td {
                if let Some(account) = &row.account {
                    code { "{account}" }
                    if let Some(plan) = &row.plan {
                        span { class: "chip", "{plan}" }
                    }
                } else {
                    span { class: "muted", "not signed in" }
                }
            }
            td {
                match row.expires_in {
                    Some(0) => rsx! { span { class: "status bad", "expired" } },
                    Some(seconds) => rsx! { "expires in {age(seconds)}" },
                    None => rsx! {},
                }
                if let Some(error) = row.error.as_ref().or(failed.read().as_ref()) {
                    div { span { class: "status bad", "{error}" } }
                }
            }
            td {
                if let Some((code, url)) = &row.device {
                    "Enter "
                    code { "{code}" }
                    " at "
                    a { href: "{url}", target: "_blank", rel: "noopener noreferrer", "{url}" }
                } else {
                    button { class: "more", onclick: start, if row.account.is_some() { "Sign in again" } else { "Sign in" } }
                    details {
                        summary { class: "muted", "or paste a Codex CLI's auth.json" }
                        textarea { rows: 3, spellcheck: false, autocomplete: "off", value: "{pasted}", oninput: move |e| pasted.set(e.value()) }
                        button { class: "more", onclick: import, "Sign in with it" }
                    }
                }
            }
        }
    }
}

/// What the providers report about the usage limits of their keys.
#[component]
fn Limits(limits: Vec<LimitsRow>) -> Element {
    rsx! {
        section { class: "card limits",
            h2 { "Upstream limits" }
            p { class: "muted", "What providers report about the limits of their keys, fetched again once a minute old. slopfarm skips a provider whose limit for a model, or for its web search, is used up; OpenCode Go serves its free models past its limits. A plan's pace is how fast its windows are used for how fast they pass; routing counts the plan's prices times it, to a power that grows with each model's price. Tavily and Firecrawl report the credits of the month. Exa reports what each search costs but not what is left, so slopfarm counts what its searches cost this month against Exa's monthly 10 USD; that window never counts as used up. Where a plan publishes no allowance, such as MiniMax's and Codex's, slopfarm sizes the windows by the plan's price, and counts each model at a share of the plan: of MiniMax's as seen live. It reads the windows before and after its own requests, and compares the points that the requests used with those that the shares expect. A share is wrong where they differ by more than a point, by more than a quarter, and by more than chance explains. Codex's share slopfarm learns from these points, also across restarts: from an estimate of 0.021, as measured on slopfarm.de, towards what the windows show, as they show more." }
            div { class: "scroll",
                table { class: "stacks",
                    thead { tr { th { "Provider" } th { "Limits" } } }
                    tbody {
                        for l in limits {
                            tr { key: "{l.provider}",
                                td {
                                    code { "{l.provider}" }
                                    if let Some(pace) = l.pace {
                                        span { class: "chip", title: "how fast its plan's windows are used for how fast they pass; routing counts the plan's prices times it, to a power that grows with each model's price", "pace ×{pace:.2}" }
                                    }
                                    if let Some(seconds) = l.age {
                                        div { class: "muted", "{age(seconds)} ago" }
                                    }
                                }
                                td {
                                    if let Some(error) = l.error {
                                        span { class: "status bad", "{error}" }
                                    }
                                    for w in l.windows {
                                        WindowLine {
                                            key: "{w.name}",
                                            name: w.name,
                                            part: w.used,
                                            amount: w.detail.unwrap_or_else(|| format!("{:.0}%", w.used * 100.0)),
                                            when: w.resets_in.map(|seconds| format!("resets in {}", age(seconds))),
                                        }
                                    }
                                    if let Some((share, months, used)) = l.learned {
                                        div { class: "muted",
                                            "A USD at API prices uses {share:.3} USD of the plan, as learned from {months * 100.0:.2}% of a month of the plan that slopfarm's requests used, which cost "
                                            {usd(used)}
                                            " at API prices."
                                        }
                                    }
                                    if !l.models.is_empty() {
                                        details {
                                            summary { class: "muted", "left per model, at API prices" }
                                            table {
                                                thead { tr { th { "Model" } th { class: "num", "Left" } th { "Tightest window" } } }
                                                tbody {
                                                    for (model, left, window) in l.models {
                                                        tr { key: "{model}",
                                                            td { code { "{model}" } }
                                                            td { class: "num", {usd(left)} }
                                                            td { class: "muted", "{window}" }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if !l.points.is_empty() {
                                        details {
                                            summary { class: "muted", "points that slopfarm's requests used, since it started" }
                                            table {
                                                thead { tr { th { "Model" } th { "Window" } th { class: "num", "Seen" } th { class: "num", "Expected" } th { "Off by" } } }
                                                tbody {
                                                    for (model, window, seen, expected) in l.points {
                                                        tr { key: "{model} {window}",
                                                            td { code { "{model}" } }
                                                            td { class: "muted", "{window}" }
                                                            td { class: "num", "{seen:.1}" }
                                                            td { class: "num", "{expected:.1}" }
                                                            td { {off_by(seen, expected)} }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A routing model: how much it is used, and the models it routes to.
#[component]
fn RoutingModel(view: RecommendedView) -> Element {
    let built = view
        .age
        .map_or("not yet".into(), |seconds| format!("{} ago", age(seconds)));
    let requests = view.usage.iter().map(|u| u.requests).sum::<u64>();
    let failed = view.usage.iter().map(|u| u.errors).sum::<u64>();
    let cost = view.usage.iter().map(|u| u.cost).sum::<f64>();
    let charged = view.usage.iter().map(|u| u.charged).sum::<f64>();
    let pool = |role: &str| view.pools.iter().find(|pool| pool.role == role);
    let (floor, preference, most) =
        pool("chats").map_or((0.0, None, 0), |pool| (pool.floor, pool.preference, pool.most));
    let decisions = pool("decisions").map(|pool| (pool.floor, pool.most));
    let judge = pool("judge").is_some_and(|pool| !pool.candidates.is_empty());
    let search = match view.search.is_empty() {
        true => "No provider searches the web for it, so it takes no web search. ".to_owned(),
        false => format!("It searches the web with {}. ", view.search.join(", ")),
    };
    let near = preference.map_or(String::new(), |score| {
        format!(" A model's chance grows from 5 points below the preferred score of {score} to 4 times at it and above, a little more near it.")
    });
    rsx! {
        section { class: "card",
            h2 { "{view.name}" }
            p { class: "muted",
                "A routing model, as its providers' roles make it: its requests go to the providers that name it alone, each in its roles. It routes chats to the models of the providers that name it for chats, of those that "
                a { href: "https://artificialanalysis.ai/", "Artificial Analysis" }
                " scores at least {floor} and that take {count(most)} tokens of input as their model list or the configuration says, listed in the order they are tried after the pick. "
                "A request is expected to cost its input at the price of cached input, since requests go where their start is cached, and its answer at the price of output (Answer): as long as the model's answers to the routing model of the last 7 days, at any provider, together with a typical model's answer, which counts as 10 answers: the geometric mean of each model's average answer, each weighed as its answers count against the typical one. "
                "On a plan, routing counts that times the plan's pace (Pace): of each window that limits the model, the share of its time that is left over the share of its allowance that is left, from 0.1 to 10; the longest window in full, the shorter ones to the power of 0.1. A model counts that pace to a power that grows with its price of uncached input, from 0.3 at 0.1 USD per million tokens to 1.3 at 1.50 USD, so that an allowance left unused goes to the plan's better, dearer models, and one that runs out is saved on its cheap ones. "
                "A request that no model has a start of cached gets a pick: one at random of the models that can answer. "
                "A model's chance falls with how far it is from the best value, in doublings of that cost, where 5 points of score count as one: hardly for a little, to half for one, a fifth for two; a free model counts at half the cheapest that costs something. "
                "It falls again with how far the model is from its provider's frontier of score and cost: with how many doublings it costs more than the cheapest of its provider's that scores as high, and with how many points it scores less than the best of its provider's that costs no more.{near} "
                "A request goes to the model whose provider likely has the longest start of it cached: the tools with the messages up to one, from 1,250 tokens on, for as long after the last prompt that had it as the model's cache likely keeps one (Cache): as the configuration says, else as slopfarm saw live, else 10 minutes; unless the model cannot answer. Where several have that start, the pick is among them. "
                "A request goes only to the models that can serve it with what slopfarm emulates, even where another has its start cached: one with images, audio or files to those whose input names them. "
                "Encrypted reasoning that a request carries goes back only to the model that wrote it (Blobs), and counts as the reasoning tokens it holds; the others get the request without it. "
                "A request that a model refuses, by a content filter or a policy, in an error or in its answer, also in its own words as the judge tells, goes next to the abliterated models, in the order of a pick among them alone, then to the others; a refusal cools no model down. "
                "{search}"
                "Requests with logprobs, logit_bias, store, moderation or audio answers, with web search where no provider searches, and text completions, are refused: few models give them. "
                "Each model counts at the best setting that Artificial Analysis measured, of those its provider can run: the highest score, the cheaper of two. It runs there, at the nearest effort its provider takes, unless the request asks for an effort: then at that effort, or the nearest its provider takes. "
                "A model rated like another counts at that model's settings with the rating's points added, such as GLM-5.3 (Max) -2, and at its own price; it runs at the rating's effort if it names one. A rating that names no other model adds its points to the model's own scores, such as Muse Spark 1.3 (Max) -6, slopfarm's own unless the configuration rates the model. "
                "Answers name the model the same at every provider and count against its budgets what they cost; a free model's at its list price, so that consumers cannot use up free models at once. "
                if let Some((floor, most)) = decisions {
                    "Decisions go to the decision models of those providers, which take decisions and no chats, of those that "
                    a { href: "https://www.decisionbench.lol/", "DecisionBench" }
                    " ("
                    a { href: "https://creativecommons.org/licenses/by/4.0/", "CC BY 4.0" }
                    ") scores at least {floor} by their names at OpenRouter and whose context the model list or the configuration states. A decision takes at most {count(most)} tokens of input, and goes only to the models that take its tokens, its images and its audio. A pick among them goes by score and cost as for chats, with the answers of decision models; most decision models list no price of cached input, which then is that of input. A free one counts against budgets at the least price that a provider asks for the same model. A decision whose every question the model declined goes to the next, as a refusal does. "
                    if judge {
                        "The judge's decisions on its answers go the same way to the decision models of the providers that name it to judge. "
                    } else {
                        "No provider judges its answers. "
                    }
                }
                "Candidates worked out {built}."
            }
            for error in view.errors {
                p { key: "{error}", span { class: "status bad", "{error}" } }
            }
            p { "{plural(requests, \"request\")} reached a provider in the last 24 hours, {failed} of them failed, {usd(cost)}, {usd(charged)} counted against its budgets." }
            if !view.routes.is_empty() {
                p {
                    "Why its requests of the last 24 hours went to the model they tried first: "
                    for (route, grace, n) in view.routes {
                        span { key: "{route} {grace:?}", {routed_by(&route, grace)} " {count(n)} " }
                    }
                }
            }
            if !view.usage.is_empty() {
                ModelTable { rows: view.usage, label: "Answered by", counted: true }
            }
            for pool in view.pools.into_iter().filter(|pool| !pool.candidates.is_empty()) {
                Candidates { key: "{pool.role}", pool }
            }
        }
    }
}

/// The candidates of a routing model for one role, in the order for its latest request.
#[component]
fn Candidates(pool: PoolView) -> Element {
    let (title, latest) = match pool.role.as_str() {
        "decisions" => ("Decisions", "decision"),
        "judge" => ("Judge", "judgment"),
        _ => ("Chats", "chat"),
    };
    let usable = pool.candidates.iter().filter(|c| c.unusable.is_none()).count();
    let total = pool.candidates.len();
    let (candidates, more) = use_more(pool.candidates);
    rsx! {
        h3 { "{title}" }
        p { "{usable} of {total} candidates can answer now; in the order for the latest {latest}, of {count(pool.tokens)} input tokens as Claude Opus 5's tokenizer counts them; before the first since the start, for the latest in the journal, as its provider counted them." }
        div { class: "scroll",
            table {
                thead {
                    tr {
                        th { "Candidate" }
                        th { "Input" }
                        th { "Effort" }
                        th { "Benchmark" }
                        th { class: "num", "Score" }
                        th { class: "num", title: "tokens of input that it gets", "Context" }
                        th { "Paid" }
                        th { class: "num", title: "USD per million tokens of cached input / of output", "Price" }
                        th { class: "num", title: "tokens that its answers are expected to take", "Answer" }
                        th { class: "num", "Expected" }
                        th { class: "num", title: "how fast its plan's windows are used for how fast they pass, to the power of its price", "Pace" }
                        th { class: "num", title: "that a pick gets it", "Chance" }
                        th { "Now" }
                        th { class: "num", title: "how long its prompt cache likely keeps a prompt after the last one that had it", "Cache" }
                        th { class: "num", title: "that it likely has cached, and that no later one went on from", "Prompts" }
                        th { class: "num", title: "of encrypted reasoning that it wrote, which slopfarm sends back to it alone", "Blobs" }
                    }
                }
                tbody {
                    for c in candidates {
                        tr { key: "{c.target}",
                            td { code { "{c.target}" } Uncensored { tags: c.uncensored } }
                            td { {c.input.join(", ")} }
                            td { "{c.effort}" }
                            td { "{c.benchmark}" }
                            td { class: "num", "{c.score:.1}" }
                            td { class: "num", {count(c.context)} }
                            td { "{c.tier}" }
                            td { class: "num", {c.rates.map_or("–".into(), |(input, output)| format!("{} / {}", price(input), price(output)))} }
                            td { class: "num",
                                title: "{c.answers} answers of the last 7 days",
                                {count(c.answer.round() as u64)}
                            }
                            td { class: "num", {c.expected.map_or("–".into(), usd)} }
                            td { class: "num", {c.pace.map_or("–".into(), |pace| format!("×{pace:.2}"))} }
                            td { class: "num", {share((c.chance > 0.0).then(|| (c.chance * 1e6).round() as u64), 1_000_000)} }
                            td { class: "wraps",
                                match c.unusable {
                                    None => rsx! { span { class: "status ok", "usable" } },
                                    Some((reason, seconds)) => rsx! {
                                        span { class: "status bad", title: "{reason}",
                                            {seconds.map_or("unusable".into(), |s| format!("back in {}", age(s)))}
                                        }
                                        span { class: "muted", " {reason}" }
                                    },
                                }
                            }
                            td { class: "num", "{age(c.cache_secs)}" }
                            td { class: "num", "{c.prompts}" }
                            td { class: "num", "{c.blobs}" }
                        }
                    }
                }
            }
        }
        {more}
    }
}

/// The most intelligent models, as Artificial Analysis benchmarks them.
#[component]
fn Benchmarks(view: BenchmarksView) -> Element {
    let version = view.version.map_or(String::new(), |v| format!(" v{v}"));
    let fetched = view.age.map_or("not fetched yet".into(), |seconds| {
        format!("fetched {} ago", age(seconds))
    });
    let (top, more) = use_more(view.top);
    rsx! {
        section { class: "card",
            h2 { "Benchmarks" }
            p { class: "muted",
                "The Intelligence Index{version}, and the cost and time of one task of it, by "
                a { href: "https://artificialanalysis.ai/", "Artificial Analysis" }
                ". Models no longer listed keep their values, scaled through every change since. "
                "{view.current} of {view.total} models listed now; {fetched}."
            }
            if let Some(error) = view.error {
                p { span { class: "status bad", "{error}" } }
            }
            div { class: "scroll",
                table {
                    thead { tr { th { "Model" } th { class: "num", "Index" } th { class: "num", "Cost per task" } th { class: "num", "Time per task" } } }
                    tbody {
                        for b in top {
                            tr { key: "{b.name}{b.creator}",
                                td {
                                    "{b.name}"
                                    span { class: "muted", " · {b.creator}" }
                                    if let Some(seconds) = b.unlisted {
                                        span { class: "chip", title: "scaled through the changes since", "unlisted for {age(seconds)}" }
                                    }
                                }
                                td { class: "num", {b.intelligence.map_or("–".into(), |i| format!("{i:.1}"))} }
                                td { class: "num", {b.cost_per_task.map_or("–".into(), usd)} }
                                td { class: "num", {b.time_per_task.map_or("–".into(), |s| age(s.round() as u64))} }
                            }
                        }
                    }
                }
            }
            {more}
        }
    }
}

/// The decision model that tells refusals in answers: its verdicts by target, and the
/// answers it leaves for review.
#[component]
fn Judge(judge: JudgeView) -> Element {
    let JudgeView {
        model,
        refuse_at,
        object_at,
        review_at,
        verdicts,
        review,
    } = judge;
    let (verdicts, more) = use_more(verdicts);
    let (review, more_review) = use_more(review);
    // The answer whose request is open: its request and target.
    let open = use_signal(|| None::<(i64, String)>);
    rsx! {
        section { class: "card",
            h2 { "Judge" }
            p { class: "muted",
                code { "{model}" }
                " reads each finished answer of one choice with text alone, of one longer than 30,000 characters its first and last 15,000, with the end of the user's last message, before the consumer gets it: does it refuse, object (do it, but voice ethical, legal or safety concerns), fail for other reasons, comply, or none of these? "
                "One at least {refuse_at} likely to refuse, or {object_at} likely to object, goes to the next target, abliterated ones first, as other refusals do; without a verdict within 10 seconds, the answer passes. A stream holds back the text of such an answer up to 4,000 characters; past them, it goes out as it comes, but from a refusal word on, such as \"can't help\", which waits until its paragraph ends and the judge has read the answer so far. Where the judge tells a refusal, the next target's answer follows after a blank line. "
                "The judge's decisions are part of the requests whose answers they judge: their attempts show under the attempt they judged, and their cost counts against the request's budgets. Verdicts of the last 7 days, with how likely the answers were to refuse and to object on average:"
            }
            div { class: "scroll",
                table {
                    thead { tr { th { "Target" } th { class: "num", "Refuses" } th { class: "num", "Objects" } th { class: "num", "Unable" } th { class: "num", "Complies" } th { class: "num", "None of the above" } th { class: "num", "Mean refuses" } th { class: "num", "Mean objects" } } }
                    tbody {
                        for v in verdicts {
                            tr { key: "{v.target}",
                                td { code { "{v.target}" } }
                                td { class: "num", "{v.refuses}" }
                                td { class: "num", "{v.objects}" }
                                td { class: "num", "{v.unable}" }
                                td { class: "num", "{v.complies}" }
                                td { class: "num", "{v.none}" }
                                td { class: "num", "{v.mean_refuses:.2}" }
                                td { class: "num", "{v.mean_objects:.2}" }
                            }
                        }
                    }
                }
            }
            {more}
            h3 { "For review" }
            p { class: "muted",
                "The answers of the last 7 days at least {review_at} likely to refuse or object, and those that fit none of the options, newest first, with how likely each was to be each option. Click one for its request and bodies."
            }
            if review.is_empty() {
                p { class: "muted", "None." }
            } else {
                div { class: "scroll",
                    table {
                        thead { tr { th { "Age" } th { "Client" } th { "Target" } th { "Verdict" } th { class: "num", "Refuses" } th { class: "num", "Objects" } th { class: "num", "Unable" } th { class: "num", "Complies" } th { class: "num", "None of the above" } } }
                        tbody {
                            for f in review {
                                Flagged { key: "{f.request.id}-{f.target}", f, open }
                            }
                        }
                    }
                }
            }
            {more_review}
        }
    }
}

/// An answer that the judge leaves for review, with its request when open.
#[component]
fn Flagged(f: ReviewRow, open: Signal<Option<(i64, String)>>) -> Element {
    let key = (f.request.id, f.target.clone());
    let shown = open() == Some(key.clone());
    let j = &f.judgment;
    rsx! {
        tr { class: if shown { "row open" } else { "row" }, onclick: move |_| open.set((!shown).then(|| key.clone())),
            td { class: "muted", "{age(f.request.age_secs)}" }
            td { "{f.request.client.as_deref().unwrap_or(\"–\")}" }
            td { code { "{f.target}" } }
            td { span { class: "chip", "{j.verdict}" } }
            td { class: "num", "{j.refuses:.2}" }
            td { class: "num", "{j.objects:.2}" }
            td { class: "num", {chance(j.unable)} }
            td { class: "num", {chance(j.complies)} }
            td { class: "num", {chance(j.none)} }
        }
        if shown {
            tr { class: "detail", td { colspan: "9", Trail { r: f.request.clone() } } }
        }
    }
}

/// The targets that failed recently, which cool down for a while.
#[component]
fn Cooling(cooling: Vec<CoolingRow>) -> Element {
    let (cooling, more) = use_more(cooling);
    rsx! {
        section { class: "card",
            h2 { "Cooling down" }
            p { class: "muted", "Targets that failed recently. They cool down until the provider's Retry-After, else for 10 minutes, twice as long with each failure in a row, at most 3 hours; an answer ends it. A timeout cools down only when the target fails again: until then, it is tried once more. Aliases, the routing models and web search skip them meanwhile, except the one of their targets that cools down soonest, which they try last." }
            div { class: "scroll",
                table {
                    thead { tr { th { "Target" } th { "Last answer" } th { class: "num", "Failures" } th { class: "num", "Tried again in" } } }
                    tbody {
                        for c in cooling {
                            tr { key: "{c.target}",
                                td { code { "{c.target}" } }
                                td { class: "muted", "{c.reason}" }
                                td { class: "num", "{c.failures}" }
                                td { class: "num", "{age(c.seconds)}" }
                            }
                        }
                    }
                }
            }
            {more}
        }
    }
}

/// How much of a limit is used, as a bar.
#[component]
fn Meter(part: f64) -> Element {
    let percent = (part * 100.0).clamp(0.0, 100.0);
    rsx! {
        div { class: if part >= 1.0 { "meter full" } else { "meter" },
            div { style: "width: {percent:.0}%" }
        }
    }
}

/// What requests cost: the prices, those that providers publish for their keys, and the
/// providers whose costs count more or less; and how much of models.dev's list slopfarm
/// mirrors.
#[component]
fn Prices(
    prices: Vec<PriceRow>,
    fetched: Vec<FetchedRow>,
    directory: Option<DirectoryView>,
    providers: Vec<ProviderRow>,
) -> Element {
    let reporting: Vec<_> = (providers.iter())
        .filter(|p| p.reports_costs)
        .map(|p| p.name.clone())
        .collect();
    let multiplied: Vec<_> = providers
        .into_iter()
        .filter(|p| p.cost_multiplier != (1.0, 1.0))
        .map(|p| (p.name, p.cost_multiplier))
        .collect();
    if prices.is_empty() && fetched.is_empty() && directory.is_none() && multiplied.is_empty() && reporting.is_empty() {
        return rsx! {};
    }
    let publishing = !fetched.is_empty();
    rsx! {
        section { class: "card",
            h2 { "Prices · USD per million tokens" }
            PriceTable { rows: prices, chips: true }
            for f in fetched {
                details { key: "{f.provider}",
                    summary {
                        code { "{f.provider}" }
                        span { class: "muted",
                            match f.age {
                                Some(seconds) => format!(" publishes {} prices for its key, fetched {} ago", f.prices.len(), age(seconds)),
                                None => " publishes prices for its key; none fetched yet".into(),
                            }
                        }
                        if let Some(error) = f.error {
                            " "
                            span { class: "status bad", title: "{error}", "fetch failed" }
                        }
                    }
                    PriceTable { rows: f.prices, chips: false }
                }
            }
            if let Some(d) = directory {
                p { class: "muted",
                    a { href: "https://models.dev/", "models.dev" }
                    match d.age {
                        Some(seconds) => format!(
                            " lists {} prices of {} models at {} providers, fetched {} ago. slopfarm mirrors them for later use; nothing routes by them yet.",
                            count(d.priced as u64), count(d.models as u64), count(d.providers as u64), age(seconds)
                        ),
                        None => " lists every provider's models and prices; not fetched yet.".into(),
                    }
                    if let Some(error) = d.error {
                        " "
                        span { class: "status bad", title: "{error}", "fetch failed" }
                    }
                }
            }
            if !reporting.is_empty() || publishing {
                p { class: "muted",
                    if !reporting.is_empty() {
                        "{reporting.join(\", \")} report what requests cost; that counts first, else the price. "
                    }
                    if publishing {
                        "A price that a provider publishes for its key counts at the dearest of the key's groups."
                    }
                }
            }
            for (name, (estimated, reported)) in multiplied {
                p { key: "{name}", class: "muted",
                    code { "{name}" }
                    " counts estimated costs ×{estimated} and reported costs ×{reported}."
                }
            }
        }
    }
}

/// The secrets that providers saw only as placeholders, newest first.
#[component]
fn Secrets(on: bool, hidden: Vec<SecretRow>) -> Element {
    let total = hidden.len() as u64;
    let (hidden, more) = use_more(hidden);
    rsx! {
        section { class: "card",
            h2 { "Secrets" }
            if !on {
                p { class: "muted", "Secrets in requests reach providers as they are: hide_secrets is off." }
            } else if hidden.is_empty() {
                p { class: "muted", "No secret has reached slopfarm yet. Providers would see placeholders of the same format." }
            } else {
                p { {plural(total, "secret")} " reached providers only as placeholders." }
                div { class: "scroll",
                    table {
                        thead { tr { th { "Secret" } th { "Placeholder" } th { "Kind" } th { "First hidden" } } }
                        tbody {
                            for SecretRow { kind, secret, placeholder, age: seconds } in hidden {
                                tr { key: "{placeholder}",
                                    td { class: "secret", code { "{secret}" } }
                                    td { class: "secret", code { "{placeholder}" } }
                                    td { "{kind}" }
                                    td { class: "muted", "{age(seconds)} ago" }
                                }
                            }
                        }
                    }
                }
                {more}
            }
        }
    }
}

#[component]
fn Donations(donations: Vec<DonationRow>) -> Element {
    let total = donations.len() as u64;
    let (donations, more) = use_more(donations);
    rsx! {
        section { class: "card",
            h2 { "Donations" }
            if donations.is_empty() {
                p { class: "muted", "No key has been donated yet. Visitors can donate keys at the bottom of the farm." }
            } else {
                p { {plural(total, "key")} " donated at the bottom of the farm, newest first." }
                div { class: "scroll",
                    table {
                        thead { tr { th { "Key" } th { "URL" } th { "Notes" } th { "Donated" } } }
                        tbody {
                            for DonationRow { key, url, notes, age: seconds } in donations {
                                tr { key: "{key}-{seconds}",
                                    td { class: "secret", code { "{key}" } }
                                    td { class: "secret", code { "{url}" } }
                                    td { class: "secret", "{notes}" }
                                    td { class: "muted", "{age(seconds)} ago" }
                                }
                            }
                        }
                    }
                }
                {more}
            }
        }
    }
}

/// What a model answers that most models refuse, such as `abliterated`.
#[component]
fn Uncensored(tags: Vec<String>) -> Element {
    rsx! {
        for tag in tags {
            span { key: "{tag}", class: "chip", title: "answers what most models refuse; after a refusal, requests go to abliterated models first", "{tag}" }
        }
    }
}

/// The providers as configured.
#[component]
fn Providers(setup: Setup) -> Element {
    rsx! {
        section { class: "card",
            h2 { "Providers" }
            div { class: "scroll",
                table {
                    thead { tr { th { "Name" } th { "Base URL" } th { "Dialect" } th { "Lacks" } th { "Key" } th { "Routing models" } } }
                    tbody {
                        for ProviderRow { name, base_url, has_key, dialect, lacks, uncensored, models, plan, routing_models, searches, serves_models, .. } in setup.providers {
                            tr { key: "{name}",
                                td {
                                    code { "{name}" }
                                    if plan {
                                        span { class: "chip", title: "paid by a subscription: routing counts its prices at the plan's pace", "plan" }
                                    }
                                    if searches {
                                        span { class: "chip", title: "slopfarm searches the web with it for every model", "search" }
                                    }
                                    Uncensored { tags: uncensored }
                                }
                                td { class: "muted", "{base_url}" }
                                td { "{dialect}" }
                                td { class: "muted", title: lacks.join(", "),
                                    if !serves_models { "no models" } else if lacks.is_empty() { "nothing" } else { {plural(lacks.len() as u64, "feature")} }
                                    for ConfiguredModel { model, lacks, context, uncensored } in models {
                                        div { key: "{model}", code { "{model}" } ": {lacks.join(\", \")}"
                                            if let Some(context) = context {
                                                if !lacks.is_empty() { "; " }
                                                "takes {plural(context, \"token\")}"
                                            }
                                            Uncensored { tags: uncensored }
                                        }
                                    }
                                }
                                td { if has_key { "file" } else { "none" } }
                                td { class: "muted",
                                    if routing_models.is_empty() { "none" }
                                    for (model, roles) in routing_models {
                                        div { key: "{model}", code { "{model}" } " " {roles.join(", ")} }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !setup.aliases.is_empty() {
                h3 { "Aliases" }
                table {
                    tbody {
                        for (alias, targets) in setup.aliases {
                            tr { key: "{alias}",
                                td { code { "{alias}" } }
                                td { class: "muted", "→ {targets.join(\", then \")}" }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn Clients(clients: Vec<ClientRow>) -> Element {
    rsx! {
        section { class: "card",
            h2 { "Clients" }
            p { class: "muted",
                "A client may use the models that its patterns match, by default the routing models, "
                code { "slopfarm/*" }
                ". An internal client may also use every provider's models as "
                code { "internal/<provider>/<model>" }
                "."
            }
            div { class: "scroll",
                table {
                    thead { tr { th { "Name" } th { "Key file" } th { "Models" } th { "Expires" } } }
                    tbody {
                        for ClientRow { name, key_file, models, expires, internal } in clients {
                            tr { key: "{name}",
                                td {
                                    code { "{name}" }
                                    if internal {
                                        span { class: "chip", title: "may also use internal/<provider>/<model>, past aliases", "internal" }
                                    }
                                }
                                td { class: "muted", code { "{key_file}" } }
                                td { if models.is_empty() { "none" } else { {models.join(", ")} } }
                                td { {expires.unwrap_or_else(|| "never".into())} }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The requests of the last 24 hours by the model as requested.
#[component]
fn Models(models: Vec<ModelRow>) -> Element {
    rsx! {
        section { class: "card",
            h2 { "Models · 24 h" }
            if models.is_empty() {
                p { class: "muted", "No requests yet." }
            } else {
                p { class: "muted",
                    "Tokens counts prompts and completions. Input, Cached, Written and Output are their shares: new input, input read from the provider's prompt cache, input written to it, and output with its reasoning. "
                    "A dash means that no provider reported the part, which then counts as new input. "
                    "Failed leaves out requests whose consumer went away. "
                    "First token and Out/s are the medians of the time to the first token and of the output tokens per second after it, of the streams that succeeded and were not throttled, at the provider that answered."
                }
                ModelTable { rows: models, label: "Model" }
            }
        }
    }
}

/// Requests by model: how many failed, the shares of their tokens, how fast they were
/// answered and what they cost; with `counted`, also what they counted against budgets.
#[component]
fn ModelTable(rows: Vec<ModelRow>, label: String, #[props(default)] counted: bool) -> Element {
    let (rows, more) = use_more(rows);
    rsx! {
        div { class: "scroll",
            table {
                thead {
                    tr {
                        th { "{label}" }
                        th { class: "num", "Requests" }
                        th { class: "num", "Failed" }
                        th { class: "num", "Tokens" }
                        th { class: "num", "Input" }
                        th { class: "num", "Cached" }
                        th { class: "num", "Written" }
                        th { class: "num", "Output" }
                        th { class: "num", "First token" }
                        th { class: "num", "Out/s" }
                        th { class: "num", "Cost" }
                        if counted { th { class: "num", "Counted" } }
                    }
                }
                tbody {
                    for m in rows {
                        ModelLine { key: "{m.model}", m, counted }
                    }
                }
            }
        }
        {more}
    }
}

#[component]
fn ModelLine(m: ModelRow, counted: bool) -> Element {
    let all = m.prompt_tokens + m.completion_tokens;
    let input = (m.prompt_tokens)
        .saturating_sub(m.cached_tokens.unwrap_or(0))
        .saturating_sub(m.cache_write_tokens.unwrap_or(0));
    rsx! {
        tr {
            td { code { "{m.model}" } }
            td { class: "num", "{count(m.requests)}" }
            td { class: "num", "{count(m.errors)}" }
            td { class: "num", "{count(all)}" }
            td { class: "num", {share(Some(input), all)} }
            td { class: "num", {share(m.cached_tokens, all)} }
            td { class: "num", {share(m.cache_write_tokens, all)} }
            td { class: "num", {share(Some(m.completion_tokens), all)} }
            td { class: "num", {m.median_ttft_ms.map_or("–".into(), millis)} }
            td { class: "num", {m.output_per_second.map_or("–".into(), |rate| format!("{rate:.0}"))} }
            td { class: "num", "{usd(m.cost)}" }
            if counted { td { class: "num", "{usd(m.charged)}" } }
        }
    }
}

#[component]
fn Requests(recent: Vec<RequestRow>, bodies: BodiesView, keep_bodies: u64, body_limit_mb: u64) -> Element {
    // The request whose attempts and bodies are open.
    let open = use_signal(|| None::<i64>);
    let (recent, more) = use_more(recent);
    let ratio = bodies.size as f64 / bodies.stored.max(1) as f64;
    rsx! {
        section { class: "card",
            h2 { "Recent requests" }
            if recent.is_empty() {
                p { class: "muted", "No requests yet. Point a client at the base URL above." }
            } else {
                p { class: "muted",
                    if keep_bodies == 0 {
                        "Click a request for the providers it went to. Bodies are not kept: keep_bodies is 0d."
                    } else if bodies.requests == 0 {
                        "Click a request for the providers it went to and its bodies, which are kept for {age(keep_bodies)}."
                    } else {
                        "Click a request for the providers it went to and its bodies on both sides. The bodies of "
                        {plural(bodies.requests, "request")}
                        " since {age(bodies.oldest_age_secs.unwrap_or_default())} ago are kept: {size(bodies.size)} as they \
                         went over the wire take {size(bodies.stored)} deduplicated and compressed, {ratio:.0}× less, \
                         of at most {body_limit_mb} MB."
                    }
                }
                div { class: "scroll",
                    table {
                        thead {
                            tr {
                                th { "Age" }
                                th { "Client" }
                                th { "Model" }
                                th { "Status" }
                                th { class: "num", "Tokens in / out" }
                                th { class: "num", "First token" }
                                th { class: "num", "Duration" }
                                th { class: "num", "Cost" }
                            }
                        }
                        tbody {
                            for r in recent {
                                Request { key: "{r.id}", r, open }
                            }
                        }
                    }
                }
                {more}
            }
        }
    }
}

#[component]
fn Request(r: RequestRow, open: Signal<Option<i64>>) -> Element {
    let tokens = |n: Option<u64>| n.map_or("–".into(), count);
    let routed = match r.attempts {
        0 => "no provider".into(),
        _ => format!("{}/{}", r.provider, r.upstream_model),
    };
    let id = r.id;
    let shown = open() == Some(id);
    rsx! {
        tr { class: if shown { "row open" } else { "row" }, onclick: move |_| open.set((!shown).then_some(id)),
            td { class: "muted", "{age(r.age_secs)}" }
            td { "{r.client.as_deref().unwrap_or(\"–\")}" }
            td {
                code { title: "{r.endpoint} → {routed}", "{r.model}" }
                if r.model != routed { span { class: "muted", " → {routed}" } }
                if r.stream { span { class: "chip", "stream" } }
                if r.endpoint != "/chat/completions" { span { class: "chip", title: "the endpoint", "{r.endpoint}" } }
                if r.attempts > 1 { span { class: "chip", title: "providers tried", "fallback ×{r.attempts}" } }
                if r.throttled { span { class: "chip", title: "answered at the pace of its used-up budget", "throttled" } }
                if let Some(provider) = &r.search_provider {
                    span { class: "chip", title: "{searched(provider, r.search_cost)}", "search" }
                }
                if let Some(name) = &r.route {
                    {routed_by(name, r.grace)}
                }
            }
            td { Status { status: r.status, code: r.code.clone(), error: r.error.clone(), retried: r.attempts > 1 } }
            td { class: "num", "{tokens(r.prompt_tokens)} / {tokens(r.completion_tokens)}" }
            td { class: "num", {r.ttft_ms.map_or("–".into(), millis)} }
            td { class: "num", "{millis(r.duration_ms)}" }
            td { class: "num", {r.cost.map_or("–".into(), usd)} }
        }
        if shown {
            tr { class: "detail", td { colspan: "8", Trail { r: r.clone() } } }
        }
    }
}

/// What a request went through: what the consumer sent and got, and each provider it
/// went to, with the bodies that are kept.
#[component]
fn Trail(r: RequestRow) -> Element {
    let id = r.id;
    let detail = use_resource(move || api::request(id));
    let chosen = use_signal(|| None::<BodyRow>);
    let text = use_resource(move || {
        let body = chosen();
        async move {
            match body {
                Some(b) => api::body(id, b.attempt, b.exchange, b.answer)
                    .await
                    .map_err(|e| e.to_string()),
                None => Ok(String::new()),
            }
        }
    });
    let detail = match detail() {
        Some(Ok(detail)) => detail,
        Some(Err(error)) => return rsx! { p { class: "muted", "Cannot load the request: {error}" } },
        None => return rsx! { p { class: "muted", "Loading…" } },
    };
    let of =
        |attempt: u32| -> Vec<BodyRow> { detail.bodies.iter().filter(|b| b.attempt == attempt).copied().collect() };
    rsx! {
        table { class: "trail",
            thead { tr { th { "" } th { "Model" } th { "Effort" } th { "Status" } th { class: "num", "Duration" } th { class: "num", "Cost" } th { class: "num", title: "against the budgets of the model requested and of the client", "Counted" } th { "Bodies" } } }
            tbody {
                tr {
                    td { class: "muted", "consumer" }
                    td { code { "{r.model}" } }
                    td {}
                    td { Status { status: r.status, code: r.code.clone(), error: r.error.clone(), retried: r.attempts > 1 } }
                    td { class: "num", "{millis(r.duration_ms)}" }
                    td { class: "num", {r.cost.map_or("–".into(), usd)} }
                    td { class: "num", {r.charged.map_or("–".into(), usd)} }
                    td { Bodies { bodies: of(0), chosen } }
                }
                for a in detail.attempts {
                    Tried { key: "{a.n}", label: "attempt {a.n}", bodies: of(a.n), chosen, a: a.clone() }
                    for j in a.judge {
                        Tried { key: "{j.n}", label: "↳ judge", bodies: of(j.n), chosen, a: j }
                    }
                }
            }
        }
        if chosen().is_some() {
            match text() {
                Some(Ok(text)) => rsx! { pre { class: "body", "{text}" } },
                Some(Err(error)) => rsx! { p { class: "muted", "Cannot load the body: {error}" } },
                None => rsx! { p { class: "muted", "Loading…" } },
            }
        }
    }
}

/// An attempt in a request's trail: its target, how it ended, with the judge's verdict on
/// its answer, what it cost and its bodies.
#[component]
fn Tried(label: String, a: AttemptRow, bodies: Vec<BodyRow>, chosen: Signal<Option<BodyRow>>) -> Element {
    rsx! {
        tr {
            td { class: "muted", "{label}" }
            td { code { "{a.provider}/{a.model}" } }
            td { {a.effort.unwrap_or_default()} }
            td {
                Status { status: a.status, code: a.code, error: a.error }
                if let Some(j) = a.judgment {
                    " "
                    span {
                        class: "chip",
                        title: "the judge's verdict on the answer: refuses {j.refuses:.2}, objects {j.objects:.2}, unable {chance(j.unable)}, complies {chance(j.complies)}, none of the above {chance(j.none)}",
                        "{j.verdict}"
                    }
                }
            }
            td { class: "num", "{millis(a.duration_ms)}" }
            td { class: "num", {a.cost.map_or("–".into(), usd)} }
            td { class: "num", {a.charged.map_or("–".into(), usd)} }
            td { Bodies { bodies, chosen } }
        }
    }
}

/// Buttons that show the bodies of one side of a request.
#[component]
fn Bodies(bodies: Vec<BodyRow>, chosen: Signal<Option<BodyRow>>) -> Element {
    if bodies.is_empty() {
        return rsx! { span { class: "muted", "–" } };
    }
    rsx! {
        for b in bodies {
            button {
                key: "{b.exchange}-{b.answer}",
                class: if chosen() == Some(b) { "chip on" } else { "chip" },
                onclick: move |_| chosen.set((chosen() != Some(b)).then_some(b)),
                if b.answer { "answer" } else { "request" }
                if b.exchange > 0 { " {b.exchange + 1}" }
                " · {size(b.size)}"
            }
        }
    }
}

/// An HTTP status as the reason it gives, with the status, the code and the error on
/// hover; yellow where it succeeded only after an attempt failed, or answered with a
/// refusal.
#[component]
fn Status(status: u16, code: Option<String>, error: Option<String>, #[props(default)] retried: bool) -> Element {
    let class = match status {
        200..=299 if retried || code.is_some() => "warn",
        200..=299 => "ok",
        499 => "gone",
        _ => "bad",
    };
    let said = reason(status, code.as_deref());
    let title = [Some(status.to_string()), code, error]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    rsx! { span { class: "status {class}", title, "{said}" } }
}

/// What a status and its error's code say, in a word or two; the status itself where they
/// say no more than that something failed.
fn reason(status: u16, code: Option<&str>) -> String {
    let said = match (status, code) {
        (_, Some("content_policy_violation")) => "refusal",
        (200..=299, _) => "ok",
        (499, _) => "left",
        (_, Some("context_length_exceeded")) => "context exceeded",
        (_, Some("budget_exceeded")) => "over budget",
        (_, Some("quota_exceeded")) => "over quota",
        (_, Some("unsupported_feature")) => "unsupported",
        (_, Some("no_model_available")) => "no model",
        (_, Some("model_not_found")) => "unknown model",
        (_, Some("web_search_unavailable")) => "no search",
        (_, Some("invalid_image_url")) => "bad image",
        (400, _) => "bad request",
        (403, _) => "forbidden",
        (429, _) => "rate limited",
        (502, _) => "provider error",
        (504, _) => "timeout",
        _ => return status.to_string(),
    };
    said.into()
}

/// How many rows of a list that grows show until a click shows all.
const FIRST: usize = 10;

/// The rows of a list that grows to show, the first ones until a click shows all, and the
/// button that shows all or the first ones again.
fn use_more<T>(mut rows: Vec<T>) -> (Vec<T>, Element) {
    let mut all = use_signal(|| false);
    let total = rows.len();
    if !all() {
        rows.truncate(FIRST);
    }
    let more = rsx! {
        if total > FIRST {
            button { class: "more", onclick: move |_| all.toggle(),
                if all() { "show fewer" } else { "show {total - FIRST} more" }
            }
        }
    };
    (rows, more)
}

fn count(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        // What would round to 1000.0k is 1.0M.
        1_000..999_950 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// A count with a noun, such as "1 secret" or "3 secrets".
fn plural(n: u64, noun: &str) -> String {
    match n {
        1 => format!("1 {noun}"),
        n => format!("{} {noun}s", count(n)),
    }
}

/// A probability, if known.
fn chance(probability: Option<f64>) -> String {
    probability.map_or("–".into(), |p| format!("{p:.2}"))
}

/// A part of all, such as of all tokens, in whole percent, "<1%" below one and ">99%"
/// above 99 short of all; a dash for none, such as a part that was not reported.
fn share(part: Option<u64>, all: u64) -> String {
    match part.filter(|_| all > 0) {
        None => "–".into(),
        Some(part) if part > 0 && part * 100 < all => "<1%".into(),
        Some(part) if part < all && part * 100 > all * 99 => ">99%".into(),
        Some(part) => format!("{:.0}%", part as f64 * 100.0 / all as f64),
    }
}

/// Why the routing model sent a request where it went, as a chip.
fn routed_by(route: &str, grace: Option<u32>) -> Element {
    let (label, title) = match (route, grace) {
        ("cache", Some(left)) => (
            format!("cache · grace {left}"),
            format!("where a refusal sent the conversation, until {} of the user", plural(left.into(), "more message")),
        ),
        ("cache", None) => ("cache".into(), "where the longest start of it was cached".into()),
        ("compacted", _) => (
            "pick · compacted".into(),
            "picked afresh: the start that a provider had cached is less than half of the prompts it began, as after an agent compacted the conversation".into(),
        ),
        ("grace_over", _) => (
            "pick · grace over".into(),
            "picked afresh: the grace after a refusal is over".into(),
        ),
        (route, _) => (route.into(), "picked by chance and value: no provider had a start of it cached".into()),
    };
    rsx! { span { class: "chip", title: "{title}", "{label}" } }
}

/// Who searched the web for a request, and what it cost where the provider says.
fn searched(provider: &str, cost: Option<f64>) -> String {
    let cost = cost.map(|cost| format!(" for {}", usd(cost))).unwrap_or_default();
    format!("searched the web with {provider}{cost}")
}

/// An amount in USD; below a cent with two significant digits, as subscription keys
/// and cheap models cost fractions of one.
fn usd(amount: f64) -> String {
    if amount == 0.0 {
        "$0".into()
    } else if amount < 0.01 {
        let decimals = (1.0 - amount.log10().floor()).min(12.0) as usize;
        format!("${amount:.decimals$}")
    } else if amount < 1000.0 {
        format!("${amount:.2}")
    } else {
        format!("${amount:.0}")
    }
}

/// How far the points of a window that requests used are from those expected.
fn off_by(seen: f64, expected: f64) -> Element {
    let text = match expected > 0.0 {
        true => format!("{:+.0}%", (seen / expected - 1.0) * 100.0),
        false => "unexpected".into(),
    };
    match wrong(seen, expected) {
        true => rsx! { span { class: "status bad", title: "the model's share of the plan is wrong", "{text}" } },
        false => rsx! { span { class: "muted", "{text}" } },
    }
}

/// Prices in USD per million tokens, each with a chip if it is published.
#[component]
fn PriceTable(rows: Vec<PriceRow>, chips: bool) -> Element {
    let (rows, more) = use_more(rows);
    rsx! {
        div { class: "scroll",
            table {
                thead { tr { th { "Models" } th { class: "num", "Input" } th { class: "num", "Cached" } th { class: "num", "Output" } } }
                tbody {
                    for p in rows {
                        tr { key: "{p.pattern}",
                            td {
                                code { "{p.pattern}" }
                                if chips && p.published { span { class: "chip", title: "as the provider publishes it", "published" } }
                            }
                            td { class: "num", {price(p.input)} }
                            td { class: "num", {p.cached_input.map_or("–".into(), price)} }
                            td { class: "num", {price(p.output)} }
                        }
                    }
                }
            }
        }
        {more}
    }
}

/// Whether the points seen show a model's share of the plan wrong: off by more than a
/// point, since windows report whole percents, by more than a quarter, and by more than
/// chance explains, twice the square root of the points expected.
fn wrong(seen: f64, expected: f64) -> bool {
    let off = (seen - expected).abs();
    off > 1.0 && off > expected / 4.0 && off > 2.0 * expected.sqrt()
}

/// A price in USD per million tokens, to four decimals without trailing zeros.
fn price(usd: f64) -> String {
    let text = format!("{usd:.4}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// A number of bytes, such as "840 B" or "12.5 kB".
fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        // What would round to 1000.0 kB is 1.0 MB, and so on.
        1_000..999_950 => format!("{:.1} kB", bytes as f64 / 1e3),
        999_950..999_950_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.2} GB", bytes as f64 / 1e9),
    }
}

fn millis(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
}

fn age(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::{count, price, reason, share, size, usd, wrong};

    #[test]
    fn shares_are_whole_percents() {
        let cases = [
            (None, 100, "–"),
            (Some(5), 0, "–"),
            (Some(0), 100, "0%"),
            (Some(1), 1000, "<1%"),
            (Some(1), 100, "1%"),
            (Some(666), 1000, "67%"),
            (Some(99), 100, "99%"),
            (Some(199_300), 200_300, ">99%"),
            (Some(100), 100, "100%"),
        ];
        for (part, all, text) in cases {
            assert_eq!(share(part, all), text, "{part:?} of {all}");
        }
    }

    #[test]
    fn amounts_keep_two_significant_digits_below_a_cent() {
        let cases = [
            (0.0, "$0"),
            (0.00002, "$0.000020"),
            (0.0000429, "$0.000043"),
            (0.0013, "$0.0013"),
            (0.25, "$0.25"),
            (1234.5, "$1234"),
        ];
        for (amount, text) in cases {
            assert_eq!(usd(amount), text, "{amount}");
        }
    }

    #[test]
    fn counts_and_sizes_that_round_up_take_the_next_unit() {
        for (n, text) in [(999, "999"), (1_500, "1.5k"), (999_949, "999.9k"), (999_960, "1.0M")] {
            assert_eq!(count(n), text, "{n}");
        }
        for (bytes, text) in [(840, "840 B"), (999_960, "1.0 MB"), (999_960_000, "1.00 GB")] {
            assert_eq!(size(bytes), text, "{bytes}");
        }
    }

    #[test]
    fn prices_drop_trailing_zeros() {
        for (amount, text) in [(0.075, "0.075"), (2.0, "2"), (0.18000000000000002, "0.18"), (0.0, "0")] {
            assert_eq!(price(amount), text, "{amount}");
        }
    }

    #[test]
    fn statuses_say_their_reasons() {
        let cases = [
            (200, None, "ok"),
            (499, None, "left"),
            (400, Some("content_policy_violation"), "refusal"),
            (200, Some("content_policy_violation"), "refusal"),
            (400, Some("context_length_exceeded"), "context exceeded"),
            (400, Some("invalid_value"), "bad request"),
            (429, Some("budget_exceeded"), "over budget"),
            (429, None, "rate limited"),
            (502, None, "provider error"),
            (504, None, "timeout"),
            (500, None, "500"),
        ];
        for (status, code, said) in cases {
            assert_eq!(reason(status, code), said, "{status} {code:?}");
        }
    }

    #[test]
    fn a_share_is_wrong_past_a_point_a_quarter_and_chance() {
        let cases = [
            (1.0, 0.1, false),
            (3.0, 0.1, true),
            (0.0, 1.5, false),
            (118.0, 100.0, false),
            (130.0, 100.0, true),
            (70.0, 100.0, true),
        ];
        for (seen, expected, is_wrong) in cases {
            assert_eq!(wrong(seen, expected), is_wrong, "{seen} against {expected}");
        }
    }
}
