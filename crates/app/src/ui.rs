//! The dashboard. It only shows; the configuration file is the only way to change
//! anything.

use std::time::Duration;

use dioxus::prelude::*;

use crate::api::{self, ClientRow, Dashboard, ModelRow, ProviderRow, RequestRow, Setup, Totals};

const REFRESH: Duration = Duration::from_secs(3);

#[component]
pub fn App() -> Element {
    rsx! {
        document::Title { "slopfarm" }
        document::Meta { name: "viewport", content: "width=device-width, initial-scale=1" }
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
    } = dashboard;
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
            Connect { setup: setup.clone() }
            Tiles { day }
            div { class: "columns",
                Providers { setup: setup.clone() }
                Models { models }
            }
            if !setup.clients.is_empty() {
                Clients { clients: setup.clients.clone() }
            }
            Requests { recent }
        }
        footer {
            div { class: "wrap",
                "Configured by "
                code { "{setup.source}" }
                ". To change anything, edit the file and restart slopfarm. "
                match setup.keep_days {
                    Some(days) => rsx! { "Requests are kept for {days} days." },
                    None => rsx! { "Requests are kept forever." },
                }
            }
        }
    }
}

/// How to point a client at the gateway.
#[component]
fn Connect(setup: Setup) -> Element {
    // The API shares the dashboard's origin. The browser knows that origin even
    // behind proxies that rewrite the Host header, which the server guessed from.
    let origin = use_resource(|| async {
        document::eval("return window.location.origin")
            .join::<String>()
            .await
            .ok()
    });
    let base_url = match &*origin.read() {
        Some(Some(origin)) => format!("{origin}/v1"),
        _ => setup.base_url.clone(),
    };
    let model = setup
        .aliases
        .first()
        .map(|(alias, _)| alias.clone())
        .or_else(|| setup.providers.first().map(|p| format!("{}/<model>", p.name)))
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
                    " or by alias. "
                    if setup.clients.is_empty() {
                        "The API is open: no client keys are configured."
                    } else {
                        "Each request needs a client key."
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

#[component]
fn Providers(setup: Setup) -> Element {
    rsx! {
        section { class: "card",
            h2 { "Providers" }
            table {
                thead { tr { th { "Name" } th { "Base URL" } th { "Dialect" } th { "Lacks" } th { "Key" } } }
                tbody {
                    for ProviderRow { name, base_url, has_key, dialect, lacks } in setup.providers {
                        tr { key: "{name}",
                            td { code { "{name}" } }
                            td { class: "muted", "{base_url}" }
                            td { "{dialect}" }
                            td { class: "muted", title: lacks.join(", "),
                                if lacks.is_empty() { "nothing" } else { "{lacks.len()} features" }
                            }
                            td { if has_key { "file" } else { "none" } }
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
            div { class: "scroll",
                table {
                    thead { tr { th { "Name" } th { "Key file" } th { "Models" } th { "Expires" } } }
                    tbody {
                        for ClientRow { name, key_file, models, expires } in clients {
                            tr { key: "{name}",
                                td { code { "{name}" } }
                                td { class: "muted", code { "{key_file}" } }
                                td { {models.map_or("all".into(), |models| models.join(", "))} }
                                td { {expires.unwrap_or_else(|| "never".into())} }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn Models(models: Vec<ModelRow>) -> Element {
    rsx! {
        section { class: "card",
            h2 { "Models · 24 h" }
            if models.is_empty() {
                p { class: "muted", "No requests yet." }
            } else {
                table {
                    thead { tr { th { "Model" } th { class: "num", "Requests" } th { class: "num", "Tokens in / out" } } }
                    tbody {
                        for m in models {
                            tr { key: "{m.model}",
                                td { code { "{m.model}" } }
                                td { class: "num", "{count(m.requests)}" }
                                td { class: "num", "{count(m.prompt_tokens)} / {count(m.completion_tokens)}" }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn Requests(recent: Vec<RequestRow>) -> Element {
    rsx! {
        section { class: "card",
            h2 { "Recent requests" }
            if recent.is_empty() {
                p { class: "muted", "No requests yet. Point a client at the base URL above." }
            } else {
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
                            }
                        }
                        tbody {
                            for (i, r) in recent.into_iter().enumerate() {
                                Request { key: "{i}", r }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn Request(r: RequestRow) -> Element {
    let tokens = |n: Option<u64>| n.map_or("–".into(), count);
    let (class, label) = match r.status {
        200..=299 => ("ok", r.status.to_string()),
        499 => ("gone", "left".to_string()),
        status => ("bad", status.to_string()),
    };
    let routed = format!("{}/{}", r.provider, r.upstream_model);
    rsx! {
        tr {
            td { class: "muted", "{age(r.age_secs)}" }
            td { "{r.client.as_deref().unwrap_or(\"–\")}" }
            td {
                code { title: "{r.endpoint} → {routed}", "{r.model}" }
                if r.model != routed { span { class: "muted", " → {routed}" } }
                if r.stream { span { class: "chip", "stream" } }
                if r.attempts > 1 { span { class: "chip", title: "providers tried", "fallback ×{r.attempts}" } }
            }
            td { span { class: "status {class}", title: r.error.clone().unwrap_or_default(), "{label}" } }
            td { class: "num", "{tokens(r.prompt_tokens)} / {tokens(r.completion_tokens)}" }
            td { class: "num", {r.ttft_ms.map_or("–".into(), millis)} }
            td { class: "num", "{millis(r.duration_ms)}" }
        }
    }
}

fn count(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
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
