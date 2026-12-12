//! What slopfarm measures for OpenTelemetry: each request, each of its attempts and each
//! web search for it with the instruments of the GenAI semantic conventions, and what each
//! attempt cost with the instrument of their proposal for costs, which
//! [`Trace`](crate::trace::Trace) records; and whenever metrics are collected, the
//! budgets, the providers' limits, the paces of plans, the points of plans' windows that
//! requests used and the cooldowns. The instruments come from the global meter provider,
//! which the application sets up; without one, they measure nothing.

use std::sync::Arc;
use std::time::SystemTime;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram};

use crate::budget::Budgets;
use crate::cooldown::Cooldowns;
use crate::quota::Quotas;

/// The upper bounds of the buckets of durations, in seconds, as the conventions have them.
const SECONDS: [f64; 12] = [0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0];

/// The buckets of model servers' times to the first token.
const FIRST_TOKEN: [f64; 13] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// The buckets of model servers' times per output token.
const PER_TOKEN: [f64; 10] = [0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0];

/// The buckets of costs, in USD, as the proposal has them.
const COST: [f64; 9] = [0.001, 0.004, 0.016, 0.064, 0.256, 1.024, 4.096, 16.384, 65.536];

/// The instruments that measure requests and attempts.
#[derive(Debug, Clone)]
pub(crate) struct Metrics {
    /// How long each attempt took, to its first chunk, and from chunk to chunk.
    pub(crate) inference: Histogram<f64>,
    pub(crate) first_chunk: Histogram<f64>,
    pub(crate) output_chunk: Histogram<f64>,
    /// The input, output, cache read and cache write tokens of answers.
    pub(crate) tokens: [Counter<u64>; 4],
    pub(crate) reasoning: Counter<u64>,
    /// The input and output tokens of each answer.
    pub(crate) operation_tokens: [Histogram<u64>; 2],
    pub(crate) cost: Histogram<f64>,
    /// How long each request took, to its first token, and per token after it.
    pub(crate) request: Histogram<f64>,
    pub(crate) first_token: Histogram<f64>,
    pub(crate) output_token: Histogram<f64>,
    /// How long each web search for a request took.
    pub(crate) tool: Histogram<f64>,
}

impl Metrics {
    /// The instruments, and those that read the budgets, the limits, the paces of plans, the
    /// points of plans' windows and the cooldowns.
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
                    for window in budget.windows {
                        let attributes = [
                            KeyValue::new("slopfarm.budget.name", budget.pattern.clone()),
                            KeyValue::new("slopfarm.budget.layer", budget.layer),
                            KeyValue::new("slopfarm.window", window.window),
                        ];
                        gauge.observe(if limit { window.limit } else { window.spent }, &attributes);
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
                                KeyValue::new("slopfarm.provider", provider.to_string()),
                                KeyValue::new("slopfarm.window", points.window),
                                KeyValue::new("gen_ai.request.model", points.model),
                            ];
                            counter.observe(if seen { points.seen } else { points.expected }, &attributes);
                        }
                    }
                })
                .build();
        }
        let limits = quotas.clone();
        (meter
            .f64_observable_gauge("slopfarm.provider.limit.used")
            .with_unit("1"))
        .with_description("How much of each usage limit that a provider reports is used, as last fetched.")
        .with_callback(move |gauge| {
            for (provider, windows) in limits.latest() {
                for window in windows {
                    let attributes = [
                        KeyValue::new("slopfarm.provider", provider.name.to_string()),
                        KeyValue::new("slopfarm.window", window.name),
                    ];
                    gauge.observe(window.used, &attributes);
                }
            }
        })
        .build();
        (meter.f64_observable_gauge("slopfarm.plan.pace").with_unit("1"))
            .with_description(
                "How fast a plan's windows are used for how fast they pass, as last fetched; routing counts the plan's prices times it, to a power that grows with each model's price.",
            )
            .with_callback(move |gauge| {
                for (provider, pace) in quotas.paces() {
                    gauge.observe(pace, &[KeyValue::new("slopfarm.provider", provider.to_string())]);
                }
            })
            .build();
        (meter.f64_observable_gauge("slopfarm.cooldown").with_unit("s"))
            .with_description("How long a target that failed still cools down.")
            .with_callback(move |gauge| {
                let now = SystemTime::now();
                for cooldown in cooldowns.current(now) {
                    let left = cooldown.until.duration_since(now).unwrap_or_default();
                    gauge.observe(left.as_secs_f64(), &[KeyValue::new("slopfarm.target", cooldown.target)]);
                }
            })
            .build();
        let seconds = |name: &'static str, description: &'static str, buckets: &[f64]| {
            (meter.f64_histogram(name).with_unit("s").with_description(description))
                .with_boundaries(buckets.to_vec())
                .build()
        };
        let usage = |name: &str, description: &'static str| {
            (meter.u64_counter(format!("gen_ai.client.inference.usage.{name}")))
                .with_unit("{token}")
                .with_description(description)
                .build()
        };
        // Powers of four, as the conventions have them.
        let tokens: Vec<f64> = (0..14).map(|n| 4f64.powi(n)).collect();
        let operation_tokens = |side: &str| {
            (meter.u64_histogram(format!("gen_ai.client.inference.operation.{side}_tokens")))
                .with_unit("{token}")
                .with_description(format!("The {side} tokens of each answer."))
                .with_boundaries(tokens.clone())
                .build()
        };
        Self {
            inference: seconds(
                "gen_ai.client.inference.duration",
                "How long each attempt with a provider took.",
                &SECONDS,
            ),
            first_chunk: seconds(
                "gen_ai.client.inference.time_to_first_chunk",
                "How long each stream from a provider took to its first chunk.",
                &SECONDS,
            ),
            output_chunk: seconds(
                "gen_ai.client.inference.time_per_output_chunk",
                "How long each chunk of a stream from a provider took after the one before.",
                &SECONDS,
            ),
            tokens: [
                usage("input_tokens", "The input tokens of answers."),
                usage("output_tokens", "The output tokens of answers."),
                usage(
                    "cache_read.input_tokens",
                    "The input tokens of answers read from the cache.",
                ),
                usage(
                    "cache_write.input_tokens",
                    "The input tokens of answers written to the cache.",
                ),
            ],
            reasoning: usage(
                "reasoning.output_tokens",
                "The output tokens of answers spent on reasoning.",
            ),
            operation_tokens: [operation_tokens("input"), operation_tokens("output")],
            cost: (meter.f64_histogram("gen_ai.client.operation.cost").with_unit("{cost}"))
                .with_description("What each attempt cost.")
                .with_boundaries(COST.to_vec())
                .build(),
            request: seconds(
                "gen_ai.server.request.duration",
                "How long each request took, to the end of its answer.",
                &SECONDS,
            ),
            first_token: seconds(
                "gen_ai.server.time_to_first_token",
                "How long each stream that was answered took to its first chunk.",
                &FIRST_TOKEN,
            ),
            output_token: seconds(
                "gen_ai.server.time_per_output_token",
                "How long each stream that was answered took per output token after the first.",
                &PER_TOKEN,
            ),
            tool: seconds(
                "gen_ai.execute_tool.duration",
                "How long each web search that slopfarm ran for a request took.",
                &SECONDS,
            ),
        }
    }
}
