use clap::Parser;
use kithara::{
    host::{
        DEFAULT_MAX_SAMPLE_RATE, HostConfig, HostSettings, production_fx_rack, production_master_fx,
    },
    platform::{CancelToken, tokio},
};
use kithara_app::{
    config::AppConfig,
    document::Config,
    gui::{self, LoopJob},
    logging::init_tracing,
    memory, plugins, pools,
};
use kithara_app_library::{Environment, Secrets};

/// Kithara - audio player application.
#[derive(Parser)]
#[command(name = "kithara", about = "Audio player")]
struct Args {
    /// Which host draws the studio. A build without the `masonry` feature has
    /// only the immediate one.
    #[arg(long, value_enum, default_value_t)]
    host: gui::Host,

    /// Configuration document to read. Bundled apps use Application Support;
    /// unpackaged binaries use `kithara.yaml` beside the executable.
    #[arg(long)]
    config: Option<std::path::PathBuf>,

    /// Preferences document to read and update instead of the system user path.
    #[arg(long)]
    preferences: Option<std::path::PathBuf>,

    /// Folder holding the UI package to draw from. An override on top of the
    /// document's `app.ui_package`: a path here wins regardless of what the
    /// document says. With neither, the release's packaged resources draw.
    #[arg(long)]
    ui_package: Option<std::path::PathBuf>,

    /// Audio files or URLs to play.
    tracks: Vec<String>,

    /// Print the effective configuration and exit.
    #[arg(long)]
    dump_config: bool,

    /// Accept invalid TLS certificates (self-signed, expired). For test servers only.
    /// An override on top of the document's `net.is_insecure`: `true` here
    /// forces it on regardless of the document.
    #[arg(long)]
    insecure: bool,
}

#[cfg(debug_assertions)]
#[global_allocator]
static HEAP: memory::Ceiling = memory::Ceiling;

fn shipped_ui_package() -> Option<std::path::PathBuf> {
    Some(super::resources::directory(&std::env::current_exe().ok()?)?.join("assets/ui"))
}

fn default_config() -> Option<std::path::PathBuf> {
    super::resources::configuration(
        &std::env::current_exe().ok()?,
        std::env::home_dir().as_deref(),
    )
}

/// The value `result` holds; its error is printed and ends the process.
fn or_exit<T>(result: Result<T, impl std::fmt::Display>) -> T {
    result.unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(1)
    })
}

type AppError = Box<dyn std::error::Error + Send + Sync>;
pub(super) type AppResult<T = ()> = Result<T, AppError>;

fn spawn_single_thread_loop(name: &str, job: LoopJob) -> kithara::platform::thread::JoinHandle<()> {
    kithara::platform::thread::spawn_named(name, move || {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime.block_on(job(Ok(()))),
            Err(error) => drop(job(Err(error))),
        }
    })
}

pub(super) fn main(shutdown: CancelToken) -> AppResult {
    let args = Args::parse();
    let config_path = args.config.as_deref();
    let default_path = default_config();
    let document = or_exit(args.preferences.as_deref().map_or_else(
        || Config::load(config_path, default_path.as_deref()),
        |preferences| Config::load_at(config_path, default_path.as_deref(), preferences),
    ));
    if args.dump_config {
        println!("{}", document.dump());
        return Ok(());
    }

    if let Some(parent) = document.overlay().and_then(std::path::Path::parent) {
        std::fs::create_dir_all(parent)?;
    }

    let directives = document
        .app()
        .log_directives
        .unwrap_or_else(|| vec!["info".to_string()]);
    init_tracing(&directives.iter().map(String::as_str).collect::<Vec<&str>>())?;
    for warning in document.preference_warnings() {
        tracing::warn!("{warning}");
    }
    for provider in document.disabled_providers() {
        tracing::warn!("{provider}");
    }
    let runtime = tokio::runtime::Runtime::new()?;
    let _runtime_guard = runtime.enter();

    let pools = pools::build(&document.pools())?;
    let net = AppConfig::client(&document, &pools, &shutdown, args.insecure);
    let environment = Environment::new(
        runtime.handle().clone(),
        net.clone(),
        Secrets::native(document.overlay()),
    );
    let registered = or_exit(plugins::mount(&document, &environment, &shutdown));
    let mut config = or_exit(
        AppConfig::assemble()
            .document(&document)
            .pools(pools)
            .net(net)
            .grants(&plugins::grants(&registered))
            .shutdown(shutdown)
            .runtime(runtime.handle().clone())
            .maybe_ui_package(shipped_ui_package())
            .call(),
    );
    if !args.tracks.is_empty() {
        config.tracks = args.tracks;
    }
    memory::set_limit(config.memory_limit_bytes);
    if let Some(package) = args.ui_package {
        config.ui_package = Some(package);
    }

    let rate = config
        .sample_rate
        .unwrap_or_else(|| HostSettings::default().sample_rate());
    let host = pools::host(
        HostConfig::builder(config.worker.pools().clone())
            .fx_rack(production_fx_rack(rate, DEFAULT_MAX_SAMPLE_RATE))
            .master_fx(production_master_fx())
            .limiter(document.limiter())
            .settings(
                HostSettings::builder()
                    .maybe_sample_rate(config.sample_rate)
                    .build(),
            )
            .maybe_output_block_frames(config.output_block_frames)
            .build(),
    )?;
    gui::run(
        config,
        document.preferences_path().or_else(|| document.overlay()),
        registered,
        args.host,
        host,
        runtime.handle(),
        spawn_single_thread_loop,
    )?;

    Ok(())
}
