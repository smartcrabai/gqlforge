use std::time::Duration;

use anyhow::anyhow;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::{KeyValue, global};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{
    LogExporter, MetricExporter, SpanExporter, WithExportConfig, WithTonicConfig,
};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tonic::metadata::MetadataMap;
use tracing::Subscriber;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::dynamic_filter_fn;
use tracing_subscriber::layer::SubscriberExt;

use super::metrics::init_metrics;
use crate::core::blueprint::telemetry::{OtlpExporter, Telemetry, TelemetryExporter};
use crate::core::runtime::TargetRuntime;
use crate::core::tracing::{
    default_tracing, default_tracing_gqlforge, get_log_level, gqlforge_filter_target,
};

/// Upper bound for flushing all pending telemetry on shutdown.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Providers which may still hold unexported telemetry.
pub struct TelemetryGuard {
    tracer: Option<SdkTracerProvider>,
    logger: Option<SdkLoggerProvider>,
    meter: SdkMeterProvider,
}

impl TelemetryGuard {
    /// Flushes traces, logs and metrics, waiting at most five seconds.
    pub async fn shutdown(self) {
        let Self { tracer, logger, meter } = self;
        // provider shutdown blocks the calling thread, while the OTLP
        // exporters need the async runtime to keep making progress
        let tasks = [
            tracer.map(|p| tokio::task::spawn_blocking(move || p.shutdown())),
            logger.map(|p| tokio::task::spawn_blocking(move || p.shutdown())),
            Some(tokio::task::spawn_blocking(move || meter.shutdown())),
        ];
        let flush = futures_util::future::join_all(tasks.into_iter().flatten());

        if tokio::time::timeout(SHUTDOWN_TIMEOUT, flush).await.is_err() {
            tracing::warn!("Timed out while flushing telemetry");
        }
    }
}

static RESOURCE: std::sync::LazyLock<Resource> = std::sync::LazyLock::new(|| {
    Resource::builder()
        .with_service_name("gqlforge")
        .with_attributes([KeyValue::new(
            opentelemetry_semantic_conventions::resource::SERVICE_VERSION,
            option_env!("APP_VERSION").unwrap_or(env!("CARGO_PKG_VERSION")),
        )])
        .build()
});

fn set_trace_provider(exporter: &TelemetryExporter) -> anyhow::Result<Option<SdkTracerProvider>> {
    let provider = match exporter {
        TelemetryExporter::Stdout(_config) => {
            let exporter = opentelemetry_stdout::SpanExporter::default();
            SdkTracerProvider::builder()
                .with_simple_exporter(exporter)
                .with_resource(RESOURCE.clone())
                .build()
        }
        TelemetryExporter::Otlp(config) => {
            let exporter = build_otlp_span_exporter(config)?;
            SdkTracerProvider::builder()
                .with_batch_exporter(exporter)
                .with_resource(RESOURCE.clone())
                .build()
        }
        // Prometheus works only with metrics
        TelemetryExporter::Prometheus(_) => return Ok(None),
    };

    // Set the global tracer provider for context propagation
    global::set_tracer_provider(provider.clone());

    Ok(Some(provider))
}

fn set_logger_provider(exporter: &TelemetryExporter) -> anyhow::Result<Option<SdkLoggerProvider>> {
    let provider = match exporter {
        TelemetryExporter::Stdout(_config) => {
            let exporter = opentelemetry_stdout::LogExporter::default();
            SdkLoggerProvider::builder()
                .with_simple_exporter(exporter)
                .with_resource(RESOURCE.clone())
                .build()
        }
        TelemetryExporter::Otlp(config) => {
            let exporter = build_otlp_log_exporter(config)?;
            SdkLoggerProvider::builder()
                .with_batch_exporter(exporter)
                .with_resource(RESOURCE.clone())
                .build()
        }
        // Prometheus works only with metrics
        TelemetryExporter::Prometheus(_) => return Ok(None),
    };

    Ok(Some(provider))
}

fn set_meter_provider(exporter: &TelemetryExporter) -> anyhow::Result<SdkMeterProvider> {
    let provider = match exporter {
        TelemetryExporter::Stdout(_config) => {
            let exporter = opentelemetry_stdout::MetricExporter::default();
            let reader = PeriodicReader::builder(exporter).build();
            SdkMeterProvider::builder()
                .with_reader(reader)
                .with_resource(RESOURCE.clone())
                .build()
        }
        TelemetryExporter::Otlp(config) => {
            let exporter = build_otlp_metric_exporter(config)?;
            SdkMeterProvider::builder()
                .with_periodic_exporter(exporter)
                .with_resource(RESOURCE.clone())
                .build()
        }
        TelemetryExporter::Prometheus(_) => {
            let exporter = opentelemetry_prometheus::exporter()
                .with_registry(prometheus::default_registry().clone())
                .build()?;

            SdkMeterProvider::builder()
                .with_resource(RESOURCE.clone())
                .with_reader(exporter)
                .build()
        }
    };

    global::set_meter_provider(provider.clone());

    Ok(provider)
}

fn build_otlp_span_exporter(
    config: &OtlpExporter,
) -> anyhow::Result<opentelemetry_otlp::SpanExporter> {
    SpanExporter::builder()
        .with_tonic()
        .with_endpoint(config.url.as_str())
        .with_metadata(MetadataMap::from_headers(config.headers.clone()))
        .build()
        .map_err(|e| anyhow!("Failed to create OTLP span exporter: {e}"))
}

fn build_otlp_log_exporter(
    config: &OtlpExporter,
) -> anyhow::Result<opentelemetry_otlp::LogExporter> {
    LogExporter::builder()
        .with_tonic()
        .with_endpoint(config.url.as_str())
        .with_metadata(MetadataMap::from_headers(config.headers.clone()))
        .build()
        .map_err(|e| anyhow!("Failed to create OTLP log exporter: {e}"))
}

fn build_otlp_metric_exporter(
    config: &OtlpExporter,
) -> anyhow::Result<opentelemetry_otlp::MetricExporter> {
    MetricExporter::builder()
        .with_tonic()
        .with_endpoint(config.url.as_str())
        .with_metadata(MetadataMap::from_headers(config.headers.clone()))
        .build()
        .map_err(|e| anyhow!("Failed to create OTLP metric exporter: {e}"))
}

fn set_tracing_subscriber(subscriber: impl Subscriber + Send + Sync) {
    // ignore errors since there is only one possible error when the global
    // subscriber is already set. The init is called multiple times in the same
    // process inside tests, so we want to ignore if it is already set
    let _ = tracing::subscriber::set_global_default(subscriber);
}

/// Installs the global subscriber and exporters.
///
/// Returns a guard which has to be shut down to flush pending telemetry, or
/// `None` if no exporter is configured.
///
/// # Errors
///
/// Returns an error if the operation fails.
pub async fn init_opentelemetry(
    config: Telemetry,
    runtime: &TargetRuntime,
) -> anyhow::Result<Option<TelemetryGuard>> {
    let Some(export) = &config.export else {
        set_tracing_subscriber(default_tracing_gqlforge());
        return Ok(None);
    };

    let tracer = set_trace_provider(export)?;
    let logger = set_logger_provider(export)?;
    let meter = set_meter_provider(export)?;

    global::set_text_map_propagator(TraceContextPropagator::new());

    let log_level = get_log_level().unwrap_or(LevelFilter::INFO);
    // spans are exported however quiet the logs are configured to be
    let trace_layer = tracer.as_ref().map(|provider| {
        tracing_opentelemetry::layer()
            .with_tracer(provider.tracer("gqlforge"))
            .with_filter(log_level.max(LevelFilter::INFO))
    });
    let log_layer = logger.as_ref().map(|provider| {
        OpenTelemetryTracingBridge::new(provider)
            // ignore logs that are generated inside tracing::Span since they
            // will be logged anyway with tracer_provider and log here only the
            // events without associated span
            .with_filter(dynamic_filter_fn(|_metadata, context| {
                context.lookup_current().is_none()
            }))
            .with_filter(log_level)
    });

    let subscriber = tracing_subscriber::registry()
        .with(trace_layer)
        .with(default_tracing())
        .with(log_layer)
        .with(gqlforge_filter_target());

    init_metrics(runtime).await?;

    set_tracing_subscriber(subscriber);

    Ok(Some(TelemetryGuard { tracer, logger, meter }))
}
