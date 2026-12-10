use tracing_subscriber::{EnvFilter, Layer, Registry, layer::SubscriberExt};

/// Runs a synchronous scope with a thread-local test observation layer.
///
/// The previous dispatcher is restored when the scope returns. Keep async waits
/// outside this scope so unrelated tasks cannot enter the observation layer.
pub fn with_tracing_layer<L, F, T>(layer: L, scope: F) -> T
where
    L: Layer<Registry> + Send + Sync + 'static,
    F: FnOnce() -> T,
{
    tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), scope)
}

#[cfg(not(rtsan))]
mod consts {
    /// Verbosity order, so a merge can take the wider of two levels.
    pub(super) const LEVELS: [&str; 6] = ["off", "error", "warn", "info", "debug", "trace"];
}

pub fn setup_tracing() {
    setup_tracing_with_filter("warn");
}

/// Under the sanitizer the filter is never built: constructing an `EnvFilter`
/// parses the directives and allocates in the test body's checked region. Only
/// the probe recorder is installed; formatted and flight logging stay disabled.
#[cfg(rtsan)]
pub fn setup_tracing_with_filter(_directives: &str) {
    init_rtsan_tracing();
}

#[cfg(not(rtsan))]
pub fn setup_tracing_with_filter(directives: &str) {
    platform::install_panic_dump();
    let env = std::env::var(EnvFilter::DEFAULT_ENV).ok();
    init_tracing(EnvFilter::new(merged_directives(
        env.as_deref(),
        directives,
    )));
}

/// A run-wide `RUST_LOG` and a test's own `tracing(...)` directives are
/// both wanted: a lane widens the evidence for every test, and a test keeps the
/// targets the lane never names. Choosing one source over the other dropped the
/// other entirely, so a lane that set `RUST_LOG` to widen the evidence silenced
/// the annotated tests it was widened for.
///
/// A target named by both keeps the more verbose of the two levels, and appears
/// once: neither source can silence the other, and the result never depends on
/// how `EnvFilter` resolves a target repeated in one string.
///
/// Only `level` and `target=level` are merged. Span and field syntax
/// (`target[span{field}]=level`) is passed through untouched — this reads
/// directives, it does not reimplement them.
#[cfg(not(rtsan))]
fn merged_directives(env: Option<&str>, directives: &str) -> String {
    let Some(env) = env.map(str::trim).filter(|env| !env.is_empty()) else {
        return directives.to_owned();
    };
    let mut levels: Vec<(Option<&str>, usize)> = Vec::new();
    let mut passed_through: Vec<&str> = Vec::new();
    for part in directives
        .split(',')
        .chain(env.split(','))
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        match read_directive(part) {
            Some((target, level)) => match levels.iter_mut().find(|(seen, _)| *seen == target) {
                Some(entry) => entry.1 = entry.1.max(level),
                None => levels.push((target, level)),
            },
            None => passed_through.push(part),
        }
    }
    let merged = levels
        .into_iter()
        .map(|(target, level)| {
            let level = consts::LEVELS[level];
            target.map_or_else(|| level.to_owned(), |target| format!("{target}={level}"))
        })
        .chain(passed_through.into_iter().map(str::to_owned));
    merged.collect::<Vec<_>>().join(",")
}

/// `(target, verbosity)` of a plain directive, or `None` for anything carrying
/// span or field syntax. A bare target means every level, as in `RUST_LOG`.
#[cfg(not(rtsan))]
fn read_directive(part: &str) -> Option<(Option<&str>, usize)> {
    if part.contains('[') || part.contains(']') || part.contains('{') {
        return None;
    }
    let level_of = |name: &str| {
        consts::LEVELS
            .iter()
            .position(|level| name.eq_ignore_ascii_case(level))
    };
    match part.split_once('=') {
        Some((target, level)) if !target.is_empty() => Some((Some(target), level_of(level)?)),
        Some(_) => None,
        None => Some(
            level_of(part).map_or((Some(part), consts::LEVELS.len() - 1), |level| {
                (None, level)
            }),
        ),
    }
}

#[cfg(rtsan)]
fn init_rtsan_tracing() {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

        let _ = tracing_subscriber::registry()
            .with(crate::test::usdt::layer())
            .try_init();
    }
}

pub fn init_tracing(filter: EnvFilter) {
    // The sanitizer lane installs only the filtered probe recorder. Its layer
    // disables non-probe callsites, and probe emission already carries the RTSan
    // permit around recorder entry. Formatting and flight layers stay absent.
    #[cfg(rtsan)]
    {
        let _ = filter;
        init_rtsan_tracing();
    }

    #[cfg(not(rtsan))]
    platform::install_subscriber(filter);
}

#[cfg(all(not(target_arch = "wasm32"), not(rtsan)))]
mod platform {
    use tracing_subscriber::{
        EnvFilter, Layer as _, layer::SubscriberExt, util::SubscriberInitExt,
    };

    pub(super) fn install_panic_dump() {
        crate::hang::install_panic_dump();
    }

    pub(super) fn install_subscriber(filter: EnvFilter) {
        let fmt_layer = tracing_subscriber::fmt::layer()
            .with_test_writer()
            .with_filter(filter);
        let _ = tracing_subscriber::registry()
            .with(fmt_layer)
            .with(crate::flight::layer())
            .with(crate::test::usdt::layer())
            .try_init();
    }
}

#[cfg(all(target_arch = "wasm32", not(rtsan)))]
mod platform {
    use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};
    use tracing_wasm::{WASMLayer, WASMLayerConfigBuilder};

    pub(super) fn install_panic_dump() {}

    pub(super) fn install_subscriber(filter: EnvFilter) {
        let mut config = WASMLayerConfigBuilder::new();
        config.set_report_logs_in_timings(false);
        let subscriber = tracing_subscriber::registry().with(filter);
        let subscriber = subscriber.with(WASMLayer::new(config.build()));
        let _ = subscriber.try_init();
    }
}

#[cfg(all(test, not(rtsan)))]
mod tests {
    use super::merged_directives;

    #[cfg(not(target_arch = "wasm32"))]
    mod native {
        use std::{
            io::{Read as _, Seek as _},
            sync::Arc,
        };

        use tracing_subscriber::{Layer as _, layer::SubscriberExt};

        #[test]
        fn recorder_filters_do_not_silence_formatted_events() {
            let file = Arc::new(tempfile::tempfile().expect("trace output"));
            let fmt = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .without_time()
                .with_writer(Arc::clone(&file))
                .with_filter(tracing_subscriber::EnvFilter::new("trace"));
            let subscriber = tracing_subscriber::registry()
                .with(fmt)
                .with(crate::flight::layer())
                .with(crate::test::usdt::layer());

            tracing::subscriber::with_default(subscriber, || {
                tracing::debug!(target: "kithara_abr", "abr diagnostic");
                tracing::trace!(target: "transport", "transport diagnostic");
            });

            let mut reader = file.try_clone().expect("trace reader");
            reader.rewind().expect("rewind trace");
            let mut output = String::new();
            reader.read_to_string(&mut output).expect("read trace");
            assert!(output.contains("abr diagnostic"), "{output}");
            assert!(output.contains("transport diagnostic"), "{output}");
        }
    }

    #[test]
    fn a_target_the_environment_never_names_survives() {
        let merged = merged_directives(Some("warn,kithara_hls=debug"), "kithara_abr=debug");

        assert!(merged.contains("kithara_abr=debug"), "merged: {merged}");
    }

    #[test]
    fn a_target_the_test_never_names_arrives() {
        let merged = merged_directives(Some("warn,kithara_hls=debug"), "kithara_abr=debug");

        assert!(merged.contains("kithara_hls=debug"), "merged: {merged}");
    }

    #[test]
    fn a_widened_environment_level_wins_the_shared_target() {
        let merged = merged_directives(Some("kithara_hls=trace"), "kithara_hls=info");

        assert_eq!(merged, "kithara_hls=trace");
    }

    #[test]
    fn a_narrowed_environment_level_does_not_silence_the_test() {
        let merged = merged_directives(Some("kithara_hls=info"), "kithara_hls=trace");

        assert_eq!(merged, "kithara_hls=trace");
    }

    #[test]
    fn a_shared_target_is_never_repeated() {
        let merged = merged_directives(Some("kithara_hls=trace"), "kithara_hls=info");

        assert_eq!(merged.matches("kithara_hls").count(), 1, "merged: {merged}");
    }

    #[test]
    fn the_global_level_merges_like_any_other() {
        let merged = merged_directives(Some("debug"), "warn");

        assert_eq!(merged, "debug");
    }

    #[test]
    fn a_bare_target_means_every_level() {
        let merged = merged_directives(Some("kithara_hls"), "kithara_hls=info");

        assert_eq!(merged, "kithara_hls=trace");
    }

    #[test]
    fn span_syntax_is_passed_through_untouched() {
        let merged = merged_directives(Some("[fetch{url}]=debug"), "warn");

        assert!(merged.contains("[fetch{url}]=debug"), "merged: {merged}");
    }

    #[test]
    fn an_unknown_level_is_passed_through_untouched() {
        let merged = merged_directives(Some("kithara_hls=verbose"), "warn");

        assert!(merged.contains("kithara_hls=verbose"), "merged: {merged}");
    }

    #[test]
    fn without_an_environment_the_test_directives_stand_alone() {
        let merged = merged_directives(None, "warn,kithara_hls=debug");

        assert_eq!(merged, "warn,kithara_hls=debug");
    }

    #[test]
    fn an_empty_environment_is_not_a_directive() {
        let merged = merged_directives(Some("   "), "warn,kithara_hls=debug");

        assert_eq!(merged, "warn,kithara_hls=debug");
    }
}
