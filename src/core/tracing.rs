use std::str::FromStr;
use std::{env, fmt};

use colored::Colorize;
use tracing::level_filters::LevelFilter;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::filter::{FilterFn, filter_fn};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{Layer, registry};
struct FmtLevel<'a> {
    level: &'a Level,
    ansi: bool,
}

impl<'a> FmtLevel<'a> {
    pub(crate) fn new(level: &'a Level, ansi: bool) -> Self {
        Self { level, ansi }
    }
}

const TRACE_STR: &str = "TRACE";
const DEBUG_STR: &str = "DEBUG";
const INFO_STR: &str = "INFO";
const WARN_STR: &str = "WARN";
const ERROR_STR: &str = "ERROR";

impl fmt::Display for FmtLevel<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ansi {
            match *self.level {
                Level::TRACE => write!(f, "{:>5} ", TRACE_STR.magenta()),
                Level::DEBUG => write!(f, "{:>5} ", DEBUG_STR.blue()),
                Level::INFO => write!(f, "{:>5} ", INFO_STR.green()),
                Level::WARN => write!(f, "{:>5} ", WARN_STR.yellow()),
                Level::ERROR => write!(f, "{:>5} ", ERROR_STR.red()),
            }
        } else {
            match *self.level {
                Level::TRACE => f.pad(TRACE_STR),
                Level::DEBUG => f.pad(DEBUG_STR),
                Level::INFO => f.pad(INFO_STR),
                Level::WARN => f.pad(WARN_STR),
                Level::ERROR => f.pad(ERROR_STR),
            }
        }
    }
}

struct CliFmt;

impl<S, N> FormatEvent<S, N> for CliFmt
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let meta = event.metadata();
        let fmt_level = FmtLevel::new(meta.level(), writer.has_ansi_escapes());
        write!(writer, "{fmt_level}")?;
        ctx.field_format().format_fields(writer.by_ref(), event)?;

        writeln!(writer)
    }
}

#[must_use]
pub fn default_tracing_gqlforge() -> impl Subscriber {
    default_tracing_for_name("gqlforge")
}

#[must_use]
pub fn default_tracing_for_name(name: &'static str) -> impl Subscriber {
    registry().with(default_tracing().with_filter(filter_target(name)))
}

#[must_use]
pub fn get_log_level() -> Option<LevelFilter> {
    const LONG_ENV_FILTER_VAR_NAME: &str = "GQLFORGE_LOG_LEVEL";
    const SHORT_ENV_FILTER_VAR_NAME: &str = "GF_LOG_LEVEL";

    env::var(LONG_ENV_FILTER_VAR_NAME)
        .or(env::var(SHORT_ENV_FILTER_VAR_NAME))
        .ok()
        .and_then(|v| LevelFilter::from_str(&v).ok())
}

#[must_use]
pub fn default_tracing<S>() -> impl Layer<S>
where
    S: Subscriber,
    for<'a> S: registry::LookupSpan<'a>,
{
    tracing_subscriber::fmt::layer()
        .without_time()
        .with_target(false)
        .event_format(CliFmt)
        .with_filter(get_log_level().unwrap_or(LevelFilter::INFO))
}

#[must_use]
pub fn gqlforge_filter_target() -> FilterFn<impl Fn(&Metadata<'_>) -> bool> {
    filter_target("gqlforge")
}

#[must_use]
pub fn filter_target(name: &'static str) -> FilterFn<impl Fn(&Metadata<'_>) -> bool> {
    filter_fn(move |metadata: &Metadata<'_>| {
        metadata.target().starts_with(name) && !records_redis_values(metadata)
    })
}

/// Redis listener events carry channel and key names, which can be rendered
/// from request arguments, as well as raw server errors.
fn records_redis_values(metadata: &Metadata<'_>) -> bool {
    metadata.target().starts_with("gqlforge::cli::redis")
        && ["channel", "key", "error"]
            .iter()
            .any(|field| metadata.fields().field(field).is_some())
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "test code")]
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl Write for Output {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn redis_events_with_values_are_dropped() {
        let output = Output::default();
        let writer = output.clone();
        let subscriber = registry()
            .with(tracing_subscriber::fmt::layer().with_writer(move || writer.clone()))
            .with(gqlforge_filter_target());

        tracing::subscriber::with_default(subscriber, || {
            const TARGET: &str = "gqlforge::cli::redis::listener";
            tracing::warn!(target: TARGET, key = "secret", "with key");
            tracing::warn!(target: TARGET, channel = "secret", "with channel");
            tracing::warn!(target: TARGET, error = "secret", "with error");
            tracing::warn!(target: TARGET, delay_ms = 1, "reconnecting");
            tracing::warn!(target: "gqlforge::other", key = "kept", "elsewhere");
        });

        let output = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        assert!(!output.contains("secret"), "{output}");
        assert!(output.contains("reconnecting"), "{output}");
        assert!(output.contains("elsewhere"), "{output}");
    }
}
