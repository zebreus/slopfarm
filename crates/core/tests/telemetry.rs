//! What the gateway reports to OpenTelemetry: metrics of each request and each attempt,
//! the tokens and costs of answers, and the budgets and the cooldowns when metrics are
//! collected; a trace of each request with an inference span of the GenAI conventions for
//! each attempt, which its log line carries. The Grafana dashboard queries the metrics by
//! their names in Prometheus. A binary of its own, since the instruments come from the
//! global providers.

mod common;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};
use opentelemetry::KeyValue;
use opentelemetry::logs::AnyValue;
use opentelemetry::trace::{SpanKind, Status};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::logs::{InMemoryLogExporter, SdkLoggerProvider};
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, SdkMeterProvider};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
use regex::Regex;
use serde_json::json;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use common::{Setup, completion, json, minimax, serve, temp_dir, text};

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
    let usage = json!({"prompt_tokens": 1_000_000, "completion_tokens": 500_000, "total_tokens": 1_500_000});
    let answer = move || {
        let usage = usage.clone();
        async move { completion("m", "hi", usage) }
    };
    let mock = serve(Router::new().route("/v1/chat/completions", post(answer))).await;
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
         [clients.agent]\nkey_file = \"$DIR/agent\"\nmodels = [\"smart\", \"plan/*\"]",
    );
    let setup = Setup::new((), temp_dir(), &config).await;
    let response = setup.chat(Some(&setup.key("agent")), "smart", false).await;
    let body = json(response).await;
    assert_eq!(body["choices"][0]["message"]["content"], "hi", "{body}");

    meters.force_flush().unwrap();
    let exported = exporter.get_finished_metrics().unwrap();
    let at =
        |provider: &str, rest: &str| format!("client=agent model=smart provider={provider} {rest}upstream_model=m");
    assert_eq!(
        points(&exported, "slopfarm.request.duration"),
        [(at("mock", "status=200 "), 1.0)]
    );
    let attempts = [(at("broken", "status=500 "), 1.0), (at("mock", "status=200 "), 1.0)];
    assert_eq!(points(&exported, "slopfarm.attempt.duration"), attempts);
    let tokens = [
        (at("mock", "type=completion "), 500_000.0),
        (at("mock", "type=prompt "), 1_000_000.0),
    ];
    assert_eq!(points(&exported, "slopfarm.tokens"), tokens);
    assert_eq!(points(&exported, "slopfarm.cost.usd"), [(at("mock", ""), 2.0)]);
    let budget = "budget=smart layer=downstream window=1h".to_owned();
    assert_eq!(points(&exported, "slopfarm.budget.spent.usd"), [(budget.clone(), 2.0)]);
    assert_eq!(points(&exported, "slopfarm.budget.limit.usd"), [(budget, 10.0)]);
    let cooling = points(&exported, "slopfarm.cooldown");
    assert!(
        matches!(&cooling[..], [(target, seconds)] if target == "target=broken/m" && *seconds > 0.0),
        "{cooling:?}"
    );

    // The request's span has what the consumer asked and what its budgets count; each
    // provider's span is an inference span of the GenAI conventions, with what it cost.
    let finished = spans.get_finished_spans().unwrap();
    let request = finished.iter().find(|span| span.span_kind == SpanKind::Server).unwrap();
    assert_eq!(request.name, "/chat/completions smart");
    let attributes = "charged=2 client=agent model=smart status=200 stream=false throttled=false";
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
    let chat = "gen_ai.operation.name=chat gen_ai.provider.name";
    let answered = "gen_ai.request.model=m gen_ai.response.id=up gen_ai.response.model=m \
                    gen_ai.usage.input_tokens=1000000 gen_ai.usage.output_tokens=500000";
    assert_eq!(
        attempts,
        [
            (format!("error.type=500 {chat}=broken gen_ai.request.model=m"), true),
            (format!("cost=2 {chat}=mock {answered}"), false),
        ]
    );
    let logs = logs.get_emitted_logs().unwrap();
    let line = (logs.iter())
        .find(|log| log.record.body() == Some(&AnyValue::from("/chat/completions 200")))
        .unwrap();
    let trace = line.record.trace_context().map(|context| context.trace_id);
    assert_eq!(trace, Some(request.span_context.trace_id()));

    // A stream for the time to its first token, the providers' limits, and a request on a
    // plan whose windows slopfarm sizes for the points it used: 6 of the week, where 1.2 USD
    // at its share of the plan, 0.45, expect 4.269 of the 12.65 USD that a week holds.
    text(setup.chat(Some(&setup.key("agent")), "smart", true).await).await;
    let finished = spans.get_finished_spans().unwrap();
    let streamed = (finished.iter().rev())
        .find(|span| span.span_kind == SpanKind::Client)
        .unwrap();
    let streamed = label(streamed.attributes.iter());
    assert!(streamed.contains("gen_ai.request.stream=true"), "{streamed}");
    assert!(streamed.contains("gen_ai.response.time_to_first_chunk="), "{streamed}");
    text(setup.chat(Some(&setup.key("agent")), "plan/MiniMax-M4", false).await).await;
    let counted = async {
        while setup.limits.status().await.iter().all(|p| p.points.is_empty()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), counted).await.unwrap();
    meters.force_flush().unwrap();
    let exported = exporter.get_finished_metrics().unwrap();
    let week = "model=MiniMax-M4 provider=plan window=week".to_owned();
    assert_eq!(points(&exported, "slopfarm.plan.points.seen"), [(week.clone(), 6.0)]);
    let expected = points(&exported, "slopfarm.plan.points.expected");
    assert!(
        matches!(&expected[..], [(at, points)] if *at == week && (points - 4.269).abs() < 0.001),
        "{expected:?}"
    );
    let mut names = HashSet::new();
    for metric in exported.last().unwrap().scope_metrics().flat_map(ScopeMetrics::metrics) {
        let unit = match metric.unit() {
            "s" => "_seconds",
            "1" => "_ratio",
            _ => "",
        };
        let name = format!("{}{unit}", metric.name().replace('.', "_"));
        let series: &[&str] = match metric.data() {
            AggregatedMetrics::F64(MetricData::Histogram(_)) => &["_bucket", "_count", "_sum"],
            AggregatedMetrics::F64(MetricData::Sum(_)) | AggregatedMetrics::U64(MetricData::Sum(_)) => &["_total"],
            _ => &[""],
        };
        names.extend(series.iter().map(|suffix| format!("{name}{suffix}")));
    }
    let dashboard = include_str!("../../../grafana/slopfarm.json");
    let queried: HashSet<_> = Regex::new("slopfarm_[a-z_]+")
        .unwrap()
        .find_iter(dashboard)
        .map(|m| m.as_str().to_owned())
        .collect();
    assert!(
        queried.is_subset(&names),
        "the dashboard queries {queried:?}, but slopfarm exports {names:?}"
    );
    assert!(!queried.is_empty());
}

/// Attributes as `key=value`, by key.
fn label<'a>(attributes: impl Iterator<Item = &'a KeyValue>) -> String {
    let mut pairs: Vec<_> = attributes.map(|kv| format!("{}={}", kv.key, kv.value)).collect();
    pairs.sort();
    pairs.join(" ")
}

/// The data points of a metric in the latest export, in order: their attributes, and
/// their value, or a histogram's count.
fn points(exported: &[ResourceMetrics], name: &str) -> Vec<(String, f64)> {
    let mut metrics = exported.last().unwrap().scope_metrics().flat_map(ScopeMetrics::metrics);
    let metric = metrics
        .find(|metric| metric.name() == name)
        .unwrap_or_else(|| panic!("no {name}"));
    let mut points: Vec<_> = match metric.data() {
        AggregatedMetrics::F64(MetricData::Histogram(h)) => h
            .data_points()
            .map(|p| (label(p.attributes()), p.count() as f64))
            .collect(),
        AggregatedMetrics::F64(MetricData::Sum(s)) => {
            s.data_points().map(|p| (label(p.attributes()), p.value())).collect()
        }
        AggregatedMetrics::U64(MetricData::Sum(s)) => s
            .data_points()
            .map(|p| (label(p.attributes()), p.value() as f64))
            .collect(),
        AggregatedMetrics::F64(MetricData::Gauge(g)) => {
            g.data_points().map(|p| (label(p.attributes()), p.value())).collect()
        }
        _ => panic!("{name} is of an unexpected kind"),
    };
    points.sort_by(|a, b| a.0.cmp(&b.0));
    points
}
