//! Logs to the systemd journal or stdout, and with an OTLP endpoint, metrics, logs and
//! traces to it too.

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;

use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{ExporterBuildError, LogExporter, MetricExporter, SpanExporter, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing::Subscriber;
use tracing_subscriber::filter::{EnvFilter, filter_fn};
use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;

/// What sends metrics, logs and traces over OTLP/HTTP.
pub struct Otlp {
    meters: SdkMeterProvider,
    logs: SdkLoggerProvider,
    traces: SdkTracerProvider,
}

impl Otlp {
    /// Sends to `<endpoint>/v1/metrics`, `<endpoint>/v1/logs` and `<endpoint>/v1/traces`.
    fn new(endpoint: &str) -> Result<Self, ExporterBuildError> {
        let url = |signal: &str| format!("{}/v1/{signal}", endpoint.trim_end_matches('/'));
        let resource = Resource::builder().with_service_name("slopfarm").build();
        let metrics = MetricExporter::builder()
            .with_http()
            .with_endpoint(url("metrics"))
            .build()?;
        let logs = LogExporter::builder().with_http().with_endpoint(url("logs")).build()?;
        let traces = SpanExporter::builder()
            .with_http()
            .with_endpoint(url("traces"))
            .build()?;
        Ok(Self {
            meters: SdkMeterProvider::builder()
                .with_resource(resource.clone())
                .with_periodic_exporter(metrics)
                .build(),
            logs: SdkLoggerProvider::builder()
                .with_resource(resource.clone())
                .with_batch_exporter(logs)
                .build(),
            traces: SdkTracerProvider::builder()
                .with_resource(resource)
                .with_batch_exporter(traces)
                .build(),
        })
    }

    /// Passes log events on as OTLP logs, but those of OpenTelemetry itself, which would
    /// report on their own export.
    fn layer<S: Subscriber + for<'a> LookupSpan<'a>>(&self) -> impl Layer<S> {
        OpenTelemetryTracingBridge::new(&self.logs)
            .with_filter(filter_fn(|event| !event.target().starts_with("opentelemetry")))
    }

    /// Sends the metrics, logs and traces that are left. A failure is logged where it
    /// happens.
    pub fn shutdown(&self) {
        let _ = self.meters.shutdown();
        let _ = self.traces.shutdown();
        let _ = self.logs.shutdown();
    }
}

/// Logs to the systemd journal when the service runs under systemd, else to stdout. With
/// an OTLP endpoint, sends the logs there too, and the metrics and traces of slopfarm.
pub fn init(filter: &str, otlp: Option<&str>) -> Result<Option<Otlp>, String> {
    let filter = EnvFilter::try_new(filter).map_err(|error| format!("invalid log filter {filter:?}: {error}"))?;
    let otlp = (otlp.map(Otlp::new).transpose()).map_err(|error| format!("cannot send OTLP: {error}"))?;
    let journal = to_journal(std::env::var_os("JOURNAL_STREAM"));
    let journald = journal.then(tracing_journald::layer).and_then(Result::ok);
    let stdout = journald.is_none().then(tracing_subscriber::fmt::layer);
    tracing_subscriber::registry()
        .with(filter)
        .with(journald.map(|journald| journald.with_syslog_identifier("slopfarm".into())))
        .with(stdout)
        .with(otlp.as_ref().map(Otlp::layer))
        .try_init()
        .map_err(|error| error.to_string())?;
    if let Some(otlp) = &otlp {
        opentelemetry::global::set_meter_provider(otlp.meters.clone());
        opentelemetry::global::set_tracer_provider(otlp.traces.clone());
    }
    Ok(otlp)
}

/// Whether stderr is the stream to the journal that `stream`, the value of
/// `JOURNAL_STREAM`, names: `<device>:<inode>`. A process that a service starts inherits
/// the variable, but maybe not the stream.
fn to_journal(stream: Option<OsString>) -> bool {
    let stderr = std::io::stderr().as_fd().try_clone_to_owned().map(std::fs::File::from);
    let Ok(stderr) = stderr.and_then(|stderr| stderr.metadata()) else {
        return false;
    };
    stream.is_some_and(|stream| stream == format!("{}:{}", stderr.dev(), stderr.ino()).as_str())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::body::Bytes;
    use axum::extract::Path;
    use axum::routing::post;
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry::trace::{Tracer, TracerProvider};
    use tracing_subscriber::layer::SubscriberExt;

    use super::{Otlp, to_journal};

    #[test]
    fn logs_go_to_the_journal_only_if_stderr_is_its_stream() {
        let stderr = std::fs::metadata("/proc/self/fd/2").unwrap();
        assert!(to_journal(Some(format!("{}:{}", stderr.dev(), stderr.ino()).into())));
        assert!(!to_journal(Some(
            format!("{}:{}", stderr.dev(), stderr.ino() + 1).into()
        )));
        assert!(!to_journal(None));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn metrics_logs_and_traces_go_below_the_endpoint_but_not_opentelemetrys_own_logs() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let receive = {
            let seen = seen.clone();
            move |Path(signal): Path<String>, body: Bytes| {
                seen.lock()
                    .unwrap()
                    .push((signal, String::from_utf8_lossy(&body).into_owned()));
                std::future::ready(())
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/otlp/", listener.local_addr().unwrap());
        let collector = Router::new().route("/otlp/v1/{signal}", post(receive));
        tokio::spawn(slopfarm_downstream::serve(listener, collector, std::future::pending()));

        let otlp = Otlp::new(&endpoint).unwrap();
        tracing::subscriber::with_default(tracing_subscriber::registry().with(otlp.layer()), || {
            tracing::info!(model = "m", "a request");
            tracing::warn!(target: "opentelemetry_sdk", "an export failed");
        });
        otlp.meters.meter("test").u64_counter("requests").build().add(1, &[]);
        drop(otlp.traces.tracer("test").start("a span"));
        tokio::task::spawn_blocking(move || otlp.shutdown()).await.unwrap();

        let seen = seen.lock().unwrap();
        let of = |signal: &str| {
            (seen.iter().filter(|(s, _)| s == signal).map(|(_, body)| body.as_str())).collect::<String>()
        };
        let (metrics, logs, traces) = (of("metrics"), of("logs"), of("traces"));
        assert!(metrics.contains("requests") && metrics.contains("slopfarm"), "{seen:?}");
        assert!(traces.contains("a span"), "{seen:?}");
        assert!(
            logs.contains("a request") && !logs.contains("an export failed"),
            "{seen:?}"
        );
    }
}
