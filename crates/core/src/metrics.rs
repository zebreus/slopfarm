//! What slopfarm measures for OpenTelemetry: each request and each attempt when it ends,
//! and the budgets, the providers' limits, the points of plans' windows that requests used
//! and the cooldowns whenever metrics are collected. The instruments come from the global
//! meter provider, which the application sets up; without one, they measure nothing.

use std::sync::Arc;
use std::time::SystemTime;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram};

use crate::budget::Budgets;
use crate::cooldown::Cooldowns;
use crate::journal::{Attempt, Record};
use crate::quota::Quotas;

/// The upper bounds of the buckets of durations, in seconds.
const SECONDS: [f64; 12] = [0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0, 500.0];

/// The instruments that measure requests and attempts.
#[derive(Debug, Clone)]
pub(crate) struct Metrics {
    requests: Histogram<f64>,
    attempts: Histogram<f64>,
    first_token: Histogram<f64>,
    tokens: Counter<u64>,
    cost: Counter<f64>,
}

impl Metrics {
    /// The instruments, and those that read the budgets, the limits, the points of plans'
    /// windows and the cooldowns.
    pub(crate) fn new(budgets: Arc<Budgets>, quotas: Arc<Quotas>, cooldowns: Arc<Cooldowns>) -> Self {
        let meter = opentelemetry::global::meter("slopfarm");
        for (name, description, limit) in [
            (
                "slopfarm.budget.spent.usd",
                "What a budget counts in each of its windows.",
                false,
            ),
            (
                "slopfarm.budget.limit.usd",
                "The limit of each window of a budget.",
                true,
            ),
        ] {
            let budgets = budgets.clone();
            (meter
                .f64_observable_gauge(name)
                .with_unit("{USD}")
                .with_description(description))
            .with_callback(move |gauge| {
                for budget in budgets.status(SystemTime::now()) {
                    let layer = if budget.upstream { "upstream" } else { "downstream" };
                    for (window, spent, cap) in budget.windows {
                        let attributes = [
                            KeyValue::new("budget", budget.pattern.clone()),
                            KeyValue::new("layer", layer),
                            KeyValue::new("window", window),
                        ];
                        gauge.observe(if limit { cap } else { spent }, &attributes);
                    }
                }
            })
            .build();
        }
        for (name, description, seen) in [
            (
                "slopfarm.plan.points.seen",
                "The points of a plan's windows that slopfarm's requests used, where slopfarm sizes the windows.",
                true,
            ),
            (
                "slopfarm.plan.points.expected",
                "The points of a plan's windows that slopfarm's requests should use by their models' shares of the plan.",
                false,
            ),
        ] {
            let quotas = quotas.clone();
            (meter.f64_observable_counter(name).with_unit("{point}"))
                .with_description(description)
                .with_callback(move |counter| {
                    for (provider, points) in quotas.points() {
                        for points in points {
                            let attributes = [
                                KeyValue::new("provider", provider.to_string()),
                                KeyValue::new("window", points.window),
                                KeyValue::new("model", points.model),
                            ];
                            counter.observe(if seen { points.seen } else { points.expected }, &attributes);
                        }
                    }
                })
                .build();
        }
        (meter
            .f64_observable_gauge("slopfarm.provider.limit.used")
            .with_unit("1"))
        .with_description("How much of each usage limit that a provider reports is used, as last fetched.")
        .with_callback(move |gauge| {
            for (provider, windows) in quotas.latest() {
                for window in windows {
                    let attributes = [
                        KeyValue::new("provider", provider.to_string()),
                        KeyValue::new("window", window.name),
                    ];
                    gauge.observe(window.used, &attributes);
                }
            }
        })
        .build();
        (meter.f64_observable_gauge("slopfarm.cooldown").with_unit("s"))
            .with_description("How long a target that failed is still skipped.")
            .with_callback(move |gauge| {
                let now = SystemTime::now();
                for cooldown in cooldowns.current(now) {
                    let left = cooldown.until.duration_since(now).unwrap_or_default();
                    gauge.observe(left.as_secs_f64(), &[KeyValue::new("target", cooldown.target)]);
                }
            })
            .build();
        let seconds = |name: &'static str, description: &'static str| {
            (meter.f64_histogram(name).with_unit("s").with_description(description))
                .with_boundaries(SECONDS.to_vec())
                .build()
        };
        Self {
            requests: seconds(
                "slopfarm.request.duration",
                "How long requests took, to the end of the answer.",
            ),
            attempts: seconds(
                "slopfarm.attempt.duration",
                "How long each provider that a request went to took.",
            ),
            first_token: seconds(
                "slopfarm.time_to_first_token",
                "How long streams took to their first chunk.",
            ),
            tokens: (meter.u64_counter("slopfarm.tokens").with_unit("{token}"))
                .with_description(
                    "The tokens of answers; cached and cache_write count in prompt, reasoning in completion.",
                )
                .build(),
            cost: (meter.f64_counter("slopfarm.cost.usd").with_unit("{USD}"))
                .with_description("What requests cost, by the provider that each attempt went to.")
                .build(),
        }
    }

    /// Measures a request that ended, and each provider it went to.
    pub(crate) fn record(&self, record: &Record, attempts: &[Attempt]) {
        let at = |provider: &str, model: &str| {
            let mut attributes = vec![
                KeyValue::new("model", record.model.clone()),
                KeyValue::new("provider", provider.to_owned()),
                KeyValue::new("upstream_model", model.to_owned()),
            ];
            attributes.extend((record.client.as_ref()).map(|client| KeyValue::new("client", client.to_string())));
            attributes
        };
        let mut answered = at(&record.provider, &record.upstream_model);
        if let Some(ttft) = record.ttft {
            self.first_token.record(ttft.as_secs_f64(), &answered);
        }
        let tokens = [
            ("prompt", record.prompt_tokens),
            ("completion", record.completion_tokens),
            ("cached", record.cached_tokens),
            ("cache_write", record.cache_write_tokens),
            ("reasoning", record.reasoning_tokens),
        ];
        for (kind, count) in tokens.into_iter().filter_map(|(kind, count)| Some((kind, count?))) {
            self.tokens
                .add(count, &[&answered[..], &[KeyValue::new("type", kind)]].concat());
        }
        answered.push(KeyValue::new("status", i64::from(record.status)));
        self.requests.record(record.duration.as_secs_f64(), &answered);
        for attempt in attempts {
            let mut attributes = at(&attempt.provider, &attempt.model);
            if let Some(usd) = attempt.cost {
                self.cost.add(usd, &attributes);
            }
            attributes.push(KeyValue::new("status", i64::from(attempt.status)));
            self.attempts.record(attempt.duration.as_secs_f64(), &attributes);
        }
    }
}
