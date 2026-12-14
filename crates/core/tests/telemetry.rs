//! What the gateway reports to OpenTelemetry in the terms of the GenAI conventions and of
//! their proposals for costs and gateways: each request as a gateway and model server and
//! each attempt as an inference client, in spans and metrics that share their attributes;
//! the costs of attempts, and the budgets, the paces of plans and the cooldowns when metrics
//! are collected. The request's log line carries its trace, and a web search for the model
//! is a tool's span in it, as the judge's decision on an answer is an inference span. The Grafana dashboard queries the metrics and their attributes
//! by their names in Prometheus. A binary of its own, since the instruments come from the
//! global providers.

mod common;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};
use opentelemetry::KeyValue;
use opentelemetry::logs::AnyValue;
use opentelemetry::trace::{SpanKind, Status};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::logs::{InMemoryLogExporter, SdkLoggerProvider};
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, Metric, MetricData, ResourceMetrics, ScopeMetrics};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, SdkMeterProvider};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
use regex::Regex;
use serde_json::{Value, json};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use common::{Setup, artificial_analysis, benchmark, eventually, json, minimax, serve, temp_dir, text};

#[tokio::test]
async fn each_request_leaves_metrics_and_a_trace_that_its_log_line_carries() {
    let exporter = InMemoryMetricExporter::default();
    let meters = SdkMeterProvider::builder()
        .with_periodic_exporter(exporter.clone())
        .build();
    opentelemetry::global::set_meter_provider(meters.clone());
    let spans = InMemorySpanExporter::default();
    let tracers = SdkTracerProvider::builder().with_simple_exporter(spans.clone()).build();
    opentelemetry::global::set_tracer_provider(tracers);
    let logs = InMemoryLogExporter::default();
    let loggers = SdkLoggerProvider::builder().with_simple_exporter(logs.clone()).build();
    let _logging = (tracing_subscriber::registry())
        .with(OpenTelemetryTracingBridge::new(&loggers))
        .set_default();
    let answer = json!({"id": "up", "object": "chat.completion", "created": 1, "model": "m", "service_tier": "default",
        "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "hi"}}],
        "usage": {"prompt_tokens": 1_000_000, "completion_tokens": 500_000, "total_tokens": 1_500_000,
            "prompt_tokens_details": {"cached_tokens": 200_000, "cache_write_tokens": 100_000},
            "completion_tokens_details": {"reasoning_tokens": 300_000}}});
    let answer = move || async move { axum::Json(answer) };
    let decision = json!({"id": "dec", "model": "judge", "usage": {"input_tokens": 50, "output_tokens": 1},
        "answers": {"verdict": {"type": "choice", "choice": "complies"}}});
    let decide = move || async move { axum::Json(decision) };
    let mock = (Router::new().route("/v1/chat/completions", post(answer))).route("/v1/systemone", post(decide));
    let mock = serve(mock).await;
    let failing = || async { StatusCode::INTERNAL_SERVER_ERROR };
    let broken = serve(Router::new().route("/v1/chat/completions", post(failing))).await;
    let free = json!({"data": {"free_model_daily_requests": {"used": 5, "limit": 50, "remaining": 45}}});
    let limited = serve(Router::new().route("/v1/key", get(move || async move { axum::Json(free) }))).await;
    let plan = serve(minimax(Arc::new(Mutex::new((0, 0))))).await;
    let config = format!(
        "[providers.broken]\nbase_url = \"{broken}\"\n[providers.mock]\nbase_url = \"{mock}\"\n\
         [providers.limited]\nbase_url = \"{limited}\"\ndialect = \"openrouter\"\n\
         [providers.plan]\nbase_url = \"{plan}\"\ndialect = \"minimax\"\nplan_price = 55\n\
         [prices]\n\"*\" = {{ input = 1, output = 2 }}\n\
         [aliases]\nsmart = [\"broken/m\", \"mock/m\"]\n\
         [budgets.downstream]\nsmart = {{ \"1h\" = 10 }}\n\
         [clients.agent]\nkey_file = \"$DIR/agent\"\nmodels = [\"smart\"]\ninternal = true",
    );
    let setup = Setup::new((), temp_dir(), &config).await;
    let response = setup.chat(Some(&setup.key("agent")), "smart", false).await;
    let body = json(response).await;
    assert_eq!(body["choices"][0]["message"]["content"], "hi", "{body}");

    // The request is measured as a model server's; each attempt as an inference client's,
    // with the attributes of its span. Only the provider that answered has tokens and costs.
    meters.force_flush().unwrap();
    let exported = exporter.get_finished_metrics().unwrap();
    let served = "gen_ai.gateway.app.id=agent gen_ai.gateway.request.model=smart gen_ai.operation.name=chat \
                  gen_ai.provider.name=slopfarm gen_ai.request.model=smart";
    assert_eq!(
        points(&exported, "gen_ai.server.request.duration"),
        [(served.into(), 1.0)]
    );
    let inference = |provider: &str, url: &str, rest: &str| {
        let port = url::Url::parse(url).unwrap().port().unwrap();
        sorted(&format!(
            "gen_ai.gateway.app.id=agent gen_ai.gateway.request.model=smart gen_ai.operation.name=chat \
             gen_ai.provider.name=openai gen_ai.request.model=m server.address=127.0.0.1 server.port={port} \
             slopfarm.provider={provider} {rest}"
        ))
    };
    let failed = inference("broken", &broken, "error.type=500");
    let answered = inference(
        "mock",
        &mock,
        "gen_ai.response.model=m gen_ai.response.service_tier=default",
    );
    let attempts = [(failed.clone(), 1.0), (answered.clone(), 1.0)];
    assert_eq!(points(&exported, "gen_ai.client.inference.duration"), attempts);
    let unknown = sorted(&format!("{answered} gen_ai.token.modality=unknown"));
    for (tokens, count) in [
        ("input_tokens", 1_000_000.0),
        ("output_tokens", 500_000.0),
        ("cache_read.input_tokens", 200_000.0),
        ("cache_write.input_tokens", 100_000.0),
    ] {
        let name = format!("gen_ai.client.inference.usage.{tokens}");
        assert_eq!(points(&exported, &name), [(unknown.clone(), count)], "{name}");
    }
    let reasoning = points(&exported, "gen_ai.client.inference.usage.reasoning.output_tokens");
    assert_eq!(reasoning, [(answered.clone(), 300_000.0)]);
    let operations = points(&exported, "gen_ai.client.inference.operation.output_tokens");
    assert_eq!(operations, [(answered.clone(), 1.0)]);
    let priced = sorted(&format!(
        "{answered} gen_ai.usage.cost.currency=USD gen_ai.usage.cost.source=local"
    ));
    assert_eq!(points(&exported, "gen_ai.client.operation.cost"), [(priced, 1.0)]);
    let budget = "slopfarm.budget.layer=downstream slopfarm.budget.name=smart slopfarm.window=1h".to_owned();
    assert_eq!(points(&exported, "slopfarm.budget.spent.usd"), [(budget.clone(), 2.0)]);
    assert_eq!(points(&exported, "slopfarm.budget.limit.usd"), [(budget, 10.0)]);
    let cooling = points(&exported, "slopfarm.cooldown");
    assert!(
        matches!(&cooling[..], [(target, seconds)] if target == "slopfarm.target=broken/m" && *seconds > 0.0),
        "{cooling:?}"
    );

    // The request's span is the gateway's, with what the consumer asked and what its budgets
    // count; each provider's span is an inference span, with what it cost. The choice of
    // the attempt that failed ended in an error.
    let finished = spans.get_finished_spans().unwrap();
    let request = finished.iter().find(|span| span.span_kind == SpanKind::Server).unwrap();
    assert_eq!(request.name, "chat smart");
    let attributes = "gen_ai.gateway.app.id=agent gen_ai.gateway.name=slopfarm gen_ai.gateway.request.model=smart \
                      gen_ai.gateway.streamed=false http.response.status_code=200 slopfarm.charged=2 \
                      slopfarm.throttled=false";
    assert_eq!(label(request.attributes.iter()), attributes);
    let attempts: Vec<_> = (finished.iter())
        .filter(|span| span.parent_span_id == request.span_context.span_id())
        .inspect(|span| assert!(request.start_time <= span.start_time && span.end_time <= request.end_time))
        .inspect(|span| assert_eq!((span.name.as_ref(), &span.span_kind), ("chat m", &SpanKind::Client)))
        .map(|span| {
            (
                label(span.attributes.iter()),
                matches!(span.status, Status::Error { .. }),
            )
        })
        .collect();
    let answer = "gen_ai.response.id=up gen_ai.response.finish_reasons=[\"stop\"] gen_ai.usage.input_tokens=1000000 \
                  gen_ai.usage.output_tokens=500000 gen_ai.usage.cache_read.input_tokens=200000 \
                  gen_ai.usage.cache_write.input_tokens=100000 gen_ai.usage.reasoning.output_tokens=300000 \
                  gen_ai.usage.cost.amount=2 gen_ai.usage.cost.currency=USD gen_ai.usage.cost.source=local";
    let unanswered = sorted(&format!("{failed} gen_ai.response.finish_reasons=[\"error\"]"));
    assert_eq!(
        attempts,
        [(unanswered, true), (sorted(&format!("{answered} {answer}")), false)]
    );
    let logs = logs.get_emitted_logs().unwrap();
    let line = (logs.iter())
        .find(|log| log.record.body() == Some(&AnyValue::from("/chat/completions 200")))
        .unwrap();
    let trace = line.record.trace_context().map(|context| context.trace_id);
    assert_eq!(trace, Some(request.span_context.trace_id()));

    // A stream with settings for the time to its first token, the providers' limits, and a
    // request on a plan whose windows slopfarm sizes for the points it used: 6 of the week,
    // where 1.2 USD at its share of the plan, 0.45, expect 4.269 of the 12.65 USD that a week
    // holds.
    let settings = json!({"model": "smart", "stream": true, "messages": [{"role": "user", "content": "Say hi"}],
        "max_completion_tokens": 100, "temperature": 0.5, "top_p": 0.9, "frequency_penalty": 0.1,
        "presence_penalty": 0.2, "stop": ["x"], "seed": 7, "n": 2, "reasoning_effort": "low",
        "service_tier": "flex", "response_format": {"type": "json_object"}});
    text(setup.post(Some(&setup.key("agent")), &settings).await).await;
    let last = |kind: SpanKind| {
        let finished = spans.get_finished_spans().unwrap();
        let span = finished.into_iter().rev().find(|span| span.span_kind == kind).unwrap();
        label(span.attributes.iter())
    };
    let streamed = last(SpanKind::Client);
    let asked: Vec<_> = (streamed.split(' '))
        .filter(|pair| pair.starts_with("gen_ai.request.") || pair.starts_with("gen_ai.output."))
        .collect();
    let asked_for = "gen_ai.output.type=json gen_ai.request.choice.count=2 gen_ai.request.frequency_penalty=0.1 \
                     gen_ai.request.max_tokens=100 gen_ai.request.model=m gen_ai.request.presence_penalty=0.2 \
                     gen_ai.request.reasoning.level=low gen_ai.request.seed=7 gen_ai.request.service_tier=flex \
                     gen_ai.request.stop_sequences=[\"x\"] gen_ai.request.stream=true gen_ai.request.temperature=0.5 \
                     gen_ai.request.top_p=0.9";
    assert_eq!(asked.join(" "), asked_for);
    assert!(streamed.contains("gen_ai.response.time_to_first_chunk="), "{streamed}");
    assert!(streamed.contains("gen_ai.response.service_tier=default"), "{streamed}");
    assert!(last(SpanKind::Server).contains("gen_ai.gateway.streamed=true"));
    text(
        setup
            .chat(Some(&setup.key("agent")), "internal/plan/MiniMax-M4", false)
            .await,
    )
    .await;
    assert!(last(SpanKind::Client).contains("gen_ai.provider.name=minimax"));
    let counted = async || setup.limits.status().await;
    let limits = eventually(counted, |limits| limits.iter().any(|p| !p.points.is_empty())).await;
    meters.force_flush().unwrap();
    let exported = exporter.get_finished_metrics().unwrap();
    // The plan's pace, as the dashboard shows it; the other providers are on no plan.
    let shown = (limits.iter().find(|p| p.provider == "plan"))
        .and_then(|p| p.pace)
        .unwrap();
    let paces = points(&exported, "slopfarm.plan.pace");
    assert!(
        matches!(&paces[..], [(at, pace)] if at == "slopfarm.provider=plan" && (pace - shown).abs() < 1e-3),
        "{paces:?}"
    );
    // OpenRouter's limit of free requests, 5 of 50 used.
    let used = points(&exported, "slopfarm.provider.limit.used");
    let free = "slopfarm.provider=limited slopfarm.window=free models per day".to_owned();
    assert!(used.contains(&(free, 0.1)), "{used:?}");
    let week = "gen_ai.request.model=MiniMax-M4 slopfarm.provider=plan slopfarm.window=week".to_owned();
    assert_eq!(points(&exported, "slopfarm.plan.points.seen"), [(week.clone(), 6.0)]);
    let expected = points(&exported, "slopfarm.plan.points.expected");
    assert!(
        matches!(&expected[..], [(at, points)] if *at == week && (points - 4.269).abs() < 0.001),
        "{expected:?}"
    );
    let first_token = points(&exported, "gen_ai.server.time_to_first_token");
    assert_eq!(first_token, [(served.into(), 1.0)]);

    // A web search that slopfarm runs for the model is a tool's span in the request's trace.
    let searching = json!({"model": "internal/plan/MiniMax-M4", "web_search_options": {},
        "messages": [{"role": "user", "content": "News?"}]});
    text(setup.post(Some(&setup.key("agent")), &searching).await).await;
    let finished = spans.get_finished_spans().unwrap();
    let request = finished
        .iter()
        .rev()
        .find(|span| span.span_kind == SpanKind::Server)
        .unwrap();
    let search = finished
        .iter()
        .find(|span| span.name == "execute_tool web_search")
        .unwrap();
    assert_eq!(search.parent_span_id, request.span_context.span_id());
    assert!(request.start_time <= search.start_time && search.end_time <= request.end_time);
    let tool = "gen_ai.gateway.app.id=agent gen_ai.gateway.request.model=internal/plan/MiniMax-M4 gen_ai.tool.name=web_search \
                gen_ai.tool.type=extension slopfarm.provider=plan";
    let traced = sorted(&format!("gen_ai.operation.name=execute_tool {tool}"));
    assert_eq!(label(search.attributes.iter()), traced);
    meters.force_flush().unwrap();
    let exported = exporter.get_finished_metrics().unwrap();
    assert_eq!(points(&exported, "gen_ai.execute_tool.duration"), [(tool.into(), 1.0)]);

    // The judge's decision on an answer is part of its attempt: no request of its own, but
    // an inference span under the request's, with the consumer's attributes.
    let config = format!("[providers.mock]\nbase_url = \"{mock}\"\n[judge]\nmodel = \"internal/mock/judge\"");
    let judged = Setup::new((), temp_dir(), &config).await;
    text(judged.chat(None, "internal/mock/m", false).await).await;
    let finished = spans.get_finished_spans().unwrap();
    let request = (finished.iter().rev())
        .find(|span| span.span_kind == SpanKind::Server)
        .unwrap();
    assert_eq!(request.name, "chat internal/mock/m");
    let attempts: Vec<_> = (finished.iter())
        .filter(|span| span.parent_span_id == request.span_context.span_id())
        .map(|span| (span.name.as_ref(), label(span.attributes.iter())))
        .collect();
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    let (name, decided) = &attempts[0];
    assert_eq!((*name, attempts[1].0), ("decision judge", "chat m"));
    let consumer = "gen_ai.gateway.request.model=internal/mock/m gen_ai.operation.name=decision";
    assert!(decided.contains(consumer), "{decided}");
    assert!(!finished.iter().any(|span| span.name.starts_with("decision internal")));

    // A routing model's request tells why it went where it went, in its span and its
    // measurements.
    let kimi = benchmark("Kimi K3.1 Pro", "kimi-k3-1-pro", 47.0, 3.68, (2.0, 10.0));
    let (dir, aa) = artificial_analysis(json!([kimi])).await;
    let listed = json!({"object": "list", "data": [{"id": "kimi-k3.1-pro"}]});
    let lists = Router::new().route("/v1/models", get(move || async move { axum::Json(listed) }));
    let chat = |axum::Json(body): axum::Json<Value>| async move { common::answer(&body, "hi", json!({})) };
    let lists = serve(lists.route("/v1/chat/completions", post(chat))).await;
    let config = format!(
        "{aa}\n[providers.lists]\nbase_url = \"{lists}\"\n[providers.lists.models.\"kimi-k3.1-pro\"]\ncontext = 1_000_000"
    );
    let routed = Setup::new((), dir, &config).await;
    let response = routed.chat(None, "slopfarm/recommended-option", false).await;
    assert_eq!(response.status(), StatusCode::OK, "{}", text(response).await);
    let request = last(SpanKind::Server);
    assert!(request.contains("slopfarm.route=pick"), "{request}");
    meters.force_flush().unwrap();
    let exported = exporter.get_finished_metrics().unwrap();
    let served = points(&exported, "gen_ai.server.request.duration");
    let routing = "gen_ai.gateway.request.model=slopfarm/recommended-option gen_ai.operation.name=chat \
                   gen_ai.provider.name=slopfarm gen_ai.request.model=slopfarm/recommended-option slopfarm.route=pick";
    assert!(served.contains(&(routing.into(), 1.0)), "{served:?}");

    // The dashboard queries only metrics and attributes that slopfarm exports.
    let mut names = HashSet::new();
    for metric in exported.last().unwrap().scope_metrics().flat_map(ScopeMetrics::metrics) {
        let unit = match metric.unit() {
            "s" => "_seconds",
            "1" => "_ratio",
            _ => "",
        };
        let name = format!("{}{unit}", metric.name().replace('.', "_"));
        let series: &[&str] = match metric.data() {
            AggregatedMetrics::F64(MetricData::Histogram(_)) | AggregatedMetrics::U64(MetricData::Histogram(_)) => {
                &["_bucket", "_count", "_sum"]
            }
            AggregatedMetrics::F64(MetricData::Sum(_)) | AggregatedMetrics::U64(MetricData::Sum(_)) => &["_total"],
            _ => &[""],
        };
        names.extend(series.iter().map(|suffix| format!("{name}{suffix}")));
        let attributes = data(metric).into_iter().flat_map(|(attributes, _)| attributes);
        names.extend(attributes.map(|kv| kv.key.as_str().replace('.', "_")));
    }
    let dashboard = include_str!("../../../grafana/slopfarm.json");
    let queried: HashSet<_> = Regex::new("(?:gen_ai|slopfarm)_[a-z_]+")
        .unwrap()
        .find_iter(dashboard)
        .map(|m| m.as_str().to_owned())
        .collect();
    let missing: Vec<_> = queried.difference(&names).collect();
    assert!(
        missing.is_empty(),
        "the dashboard queries {missing:?}, which slopfarm does not export"
    );
    assert!(!queried.is_empty());
}

/// Attributes as `key=value`, by key.
fn label<'a>(attributes: impl Iterator<Item = &'a KeyValue>) -> String {
    let mut pairs: Vec<_> = attributes.map(|kv| format!("{}={}", kv.key, kv.value)).collect();
    pairs.sort();
    pairs.join(" ")
}

/// Attributes as [`label`] gives them, from `key=value` pairs in any order.
fn sorted(pairs: &str) -> String {
    let mut pairs: Vec<_> = pairs.split_whitespace().collect();
    pairs.sort_unstable();
    pairs.join(" ")
}

/// The data points of a metric in the latest export, in order: their attributes, and
/// their value, or a histogram's count.
fn points(exported: &[ResourceMetrics], name: &str) -> Vec<(String, f64)> {
    let mut metrics = exported.last().unwrap().scope_metrics().flat_map(ScopeMetrics::metrics);
    let metric = metrics
        .find(|metric| metric.name() == name)
        .unwrap_or_else(|| panic!("no {name}"));
    let mut points: Vec<_> = (data(metric).into_iter())
        .map(|(attributes, value)| (label(attributes.iter()), value))
        .collect();
    points.sort_by(|a, b| a.0.cmp(&b.0));
    points
}

/// The data points of a metric: their attributes, and their value, or a histogram's count.
fn data(metric: &Metric) -> Vec<(Vec<KeyValue>, f64)> {
    match metric.data() {
        AggregatedMetrics::F64(MetricData::Histogram(h)) => (h.data_points())
            .map(|p| (p.attributes().cloned().collect(), p.count() as f64))
            .collect(),
        AggregatedMetrics::U64(MetricData::Histogram(h)) => (h.data_points())
            .map(|p| (p.attributes().cloned().collect(), p.count() as f64))
            .collect(),
        AggregatedMetrics::F64(MetricData::Sum(s)) => (s.data_points())
            .map(|p| (p.attributes().cloned().collect(), p.value()))
            .collect(),
        AggregatedMetrics::U64(MetricData::Sum(s)) => (s.data_points())
            .map(|p| (p.attributes().cloned().collect(), p.value() as f64))
            .collect(),
        AggregatedMetrics::F64(MetricData::Gauge(g)) => (g.data_points())
            .map(|p| (p.attributes().cloned().collect(), p.value()))
            .collect(),
        _ => panic!("{} is of an unexpected kind", metric.name()),
    }
}
