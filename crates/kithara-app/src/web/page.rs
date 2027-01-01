use arc_swap::ArcSwap;
use kithara::{
    host::{
        DEFAULT_MAX_SAMPLE_RATE, HostConfig, HostSettings, production_fx_rack,
        production_master_fx, wasm,
    },
    platform::{
        CancelToken,
        sync::Arc,
        time::{Duration, sleep},
        tokio::{runtime::Handle, sync::mpsc, task},
    },
    play::wasm as play_wasm,
};
use kithara_app_library::{Environment, Secrets};
use tracing::Level;
use tracing_log::LogTracer;
use tracing_wasm::WASMLayerConfigBuilder;

use super::worker;
use crate::{
    config::AppConfig,
    document::Config,
    engine::{EngineError, EngineSnapshot},
    gui::{Boot, FrontendError, Settings, Writer, immediate},
    plugins,
    pools::{self, AppHost, AppHostOwner, AppPools},
    theme::Palette,
};

/// Starts the audio host and the engine Worker, then the studio on the page
/// once the Worker reports the engine built. Returns once the engine stopped,
/// with `shutdown` cancelled.
///
/// # Errors
/// Returns an error when the document, the pools, the audio host, the studio
/// or the engine cannot be built, or when the event loop fails.
pub async fn run(shutdown: CancelToken) -> Result<(), FrontendError> {
    let _ = LogTracer::init();
    tracing_wasm::set_as_global_default_with_config(
        WASMLayerConfigBuilder::new()
            .set_report_logs_in_timings(false)
            .set_max_level(Level::INFO)
            .build(),
    );

    let document = Config::load(None, None)?;
    let runtime = Handle::try_current()?;
    let app = document.app();
    let mut palette = Palette::default();
    palette.apply(app.palette);
    let pools = pools::build(&document.pools())?;
    let rate = app
        .sample_rate
        .unwrap_or_else(|| HostSettings::default().sample_rate());
    let host = pools::host(
        HostConfig::builder(pools.clone())
            .fx_rack(production_fx_rack(rate, DEFAULT_MAX_SAMPLE_RATE))
            .master_fx(production_master_fx())
            .limiter(document.limiter())
            .settings(
                HostSettings::builder()
                    .maybe_sample_rate(app.sample_rate)
                    .build(),
            )
            .maybe_output_block_frames(app.output_block_frames)
            .build(),
    )?;
    let (sender, receiver) = wasm::worker_host_channel(&host)?;
    play_wasm::spawn_webcodecs_probe(pools.clone());
    let snapshots = Arc::new(ArcSwap::from_pointee(EngineSnapshot::unpublished()));
    let (commands, received) = mpsc::unbounded_channel();
    let ui_package = app.ui_package.clone();
    let settings = document.ui()?;
    let net = AppConfig::client(&document, &pools, &shutdown, false);
    let environment = Environment::new(
        runtime.clone(),
        net.clone(),
        Secrets::native(document.overlay()),
    );
    let registered = plugins::mount(&document, &environment, &shutdown)?;
    let grants = plugins::grants(&registered);
    let builder = Boot::builder()
        .maybe_package(ui_package.as_deref())
        .ui_config(&settings)
        .tracks(document.tracks().to_vec())
        .palette(palette)
        .snapshots(Arc::clone(&snapshots))
        .commands(commands)
        .runtime(runtime.clone())
        .plugins(registered)
        .chrome_hidden(true)
        .settings(Settings::new(
            document.settings_source(),
            Writer::detached(),
        ));

    task::spawn(pump(host, receiver, shutdown.child()));
    let (built, stopped) = worker::spawn(
        document,
        pools,
        net,
        grants,
        sender,
        snapshots,
        received,
        shutdown.clone(),
    );
    let started = built
        .await
        .unwrap_or(Err(EngineError::Panicked))
        .map_err(FrontendError::from)
        .and_then(|()| immediate(builder.build()?));
    if started.is_err() {
        shutdown.cancel();
    }
    let Err(_) = stopped.await;
    shutdown.cancel();
    started
}

async fn pump(
    host: AppHost,
    receiver: wasm::HostReceiver<AppPools, AppHostOwner>,
    cancel: CancelToken,
) {
    const INTERVAL: Duration = Duration::from_millis(16);

    let _host = host;
    while !cancel.is_cancelled() {
        wasm::tick_and_poll(&receiver);
        sleep(INTERVAL).await;
    }
}
