//! What the gateway measures for OpenTelemetry: each request and each attempt, the
//! tokens and costs of answers, and the budgets and the cooldowns when metrics are
//! collected. A binary of its own, since the instruments come from the global meter
//! provider.

mod common;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::post;
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, SdkMeterProvider};
use serde_json::json;

use common::{Setup, completion, json, serve, temp_dir};

#[tokio::test]
async fn requests_attempts_tokens_costs_budgets_and_cooldowns_are_measured() {
    let exporter = InMemoryMetricExporter::default();
    let meters = SdkMeterProvider::builder()
        .with_periodic_exporter(exporter.clone())
        .build();
    opentelemetry::global::set_meter_provider(meters.clone());
    let usage = json!({"prompt_tokens": 1_000_000, "completion_tokens": 500_000, "total_tokens": 1_500_000});
    let answer = move || {
        let usage = usage.clone();
        async move { completion("m", "hi", usage) }
    };
    let mock = serve(Router::new().route("/v1/chat/completions", post(answer))).await;
    let failing = || async { StatusCode::INTERNAL_SERVER_ERROR };
    let broken = serve(Router::new().route("/v1/chat/completions", post(failing))).await;
    let config = format!(
        "[providers.broken]\nbase_url = \"{broken}\"\n[providers.mock]\nbase_url = \"{mock}\"\n\
         [prices]\n\"*\" = {{ input = 1, output = 2 }}\n\
         [aliases]\nsmart = [\"broken/m\", \"mock/m\"]\n\
         [budgets.downstream]\nsmart = {{ \"1h\" = 10 }}\n\
         [clients.agent]\nkey_file = \"$DIR/agent\"\nmodels = [\"smart\"]",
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
}

/// The data points of a metric in the latest export, in order: their attributes as
/// `key=value` by key, and their value, or a histogram's count.
fn points(exported: &[ResourceMetrics], name: &str) -> Vec<(String, f64)> {
    let mut metrics = exported.last().unwrap().scope_metrics().flat_map(ScopeMetrics::metrics);
    let metric = metrics
        .find(|metric| metric.name() == name)
        .unwrap_or_else(|| panic!("no {name}"));
    fn label<'a>(attributes: impl Iterator<Item = &'a KeyValue>) -> String {
        let mut pairs: Vec<_> = attributes.map(|kv| format!("{}={}", kv.key, kv.value)).collect();
        pairs.sort();
        pairs.join(" ")
    }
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
