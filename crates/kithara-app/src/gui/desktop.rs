use std::path::Path;

use arc_swap::ArcSwap;
use kithara::{
    platform::{
        CancelToken,
        sync::Arc,
        tokio::{runtime::Handle, sync::mpsc},
    },
    worker::Worker,
};
use kithara_app_library::Registration;

#[cfg(feature = "masonry")]
use super::frontend::retained;
use super::{
    frontend::{Boot, FrontendError, immediate},
    media,
};
use crate::{
    config::AppConfig,
    engine::{self, EngineSnapshot},
    gui::settings::{Settings, Writer},
    pools::AppHost,
};

pub type LoopJob = Box<
    dyn FnOnce(
            std::io::Result<()>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send,
>;
pub type LoopSpawner = fn(&str, LoopJob) -> kithara::platform::thread::JoinHandle<()>;

/// Which host draws the studio.
///
/// The retained host is a build the `masonry` feature turns on; without it
/// there is only one host to pick. Both read the same documents and the same
/// state, so the choice is the shell and nothing else.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, clap::ValueEnum)]
pub enum Host {
    /// iced: the tree is rebuilt from the state on every message.
    #[cfg_attr(not(feature = "masonry"), default)]
    Immediate,
    /// masonry and Vello: the tree is kept and told what changed.
    #[cfg(feature = "masonry")]
    #[default]
    Retained,
}

struct AppOwner {
    worker: Option<Worker>,
    shutdown: CancelToken,
}

impl Drop for AppOwner {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(worker) = &self.worker {
            worker.shutdown();
        }
    }
}

/// Builds the engine over `audio` on its own thread, then runs the studio in
/// `host` until the application exits.
///
/// # Errors
/// Returns an error if the studio or the engine cannot be built, or the event
/// loop fails.
pub fn run(
    config: AppConfig,
    config_path: Option<&Path>,
    plugins: Vec<Registration>,
    host: Host,
    audio: AppHost,
    runtime: &Handle,
    spawner: LoopSpawner,
) -> Result<(), FrontendError> {
    let owner = AppOwner {
        worker: config.base_worker.clone(),
        shutdown: config.shutdown.clone(),
    };
    let snapshots = Arc::new(ArcSwap::from_pointee(EngineSnapshot::unpublished()));
    let (commands, receiver) = mpsc::unbounded_channel();
    let shutdown = config.shutdown.clone();
    let mut media = media::Session::new(snapshots.load_full(), commands.clone(), shutdown.child());
    let boot = Boot::builder()
        .maybe_package(config.ui_package.as_deref())
        .maybe_config_path(config_path)
        .ui_config(&config.ui)
        .tracks(config.tracks.clone())
        .palette(config.palette)
        .snapshots(Arc::clone(&snapshots))
        .commands(commands)
        .runtime(runtime.clone())
        .plugins(plugins)
        .settings(Settings::new(
            config.settings.clone(),
            config
                .preferences
                .clone()
                .map_or_else(Writer::detached, |owner| {
                    Writer::attached(owner, runtime.clone())
                }),
        ))
        .build()?;
    let boot = media.mount(boot);
    let snapshot_tx = media.snapshot_tx();
    let driver = engine::spawn(
        runtime,
        move || {
            let mut eng = engine::build(config, audio, snapshots)?;
            media::attach(&mut eng, snapshot_tx);
            Ok(eng)
        },
        receiver,
        shutdown.child(),
    )?;
    media.start(runtime, spawner);
    let result = match host {
        Host::Immediate => immediate(boot),
        #[cfg(feature = "masonry")]
        Host::Retained => retained(boot),
    };

    finish_after_host(result, &mut media, &owner, runtime, || {
        driver.finish().map_err(Into::into)
    })
}

/// Ends the studio after the host returns.
///
/// If the host returns success, submit `AppCmd::Shutdown` before the engine
/// join. The retained host leaves on close without that command. The media
/// session still holds the engine command sender after cancel.
fn finish_after_host(
    result: Result<(), FrontendError>,
    media: &mut media::Session,
    owner: &AppOwner,
    runtime: &Handle,
    finish_engine: impl FnOnce() -> Result<(), FrontendError>,
) -> Result<(), FrontendError> {
    if result.is_ok() {
        media.shutdown_engine();
    }
    media.cancel();
    if result.is_err() {
        owner.shutdown.cancel();
    }
    let finished = finish_engine();
    let media_result = media.finish(runtime);
    result?;
    finished?;
    media_result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ::kithara::{
        host::HostConfig,
        platform::{
            CancelScope,
            sync::{Arc, mpsc},
            thread,
            time::{Duration, Instant},
            tokio::{
                runtime::Runtime,
                sync::{mpsc as tokio_mpsc, watch},
            },
        },
        worker::{DispatcherConfig, Event, Observer, TaskConfig, TaskError, WorkerConfig},
    };
    use arc_swap::ArcSwap;
    use kithara_test_utils::kithara;

    use super::{AppOwner, Worker, finish_after_host, media};
    use crate::{
        analysis::AnalysisHandle,
        broadcast::Broadcaster,
        config::{AppBroadcastConfig, AppConfig},
        deck::DeckSet,
        engine::{self, Engine, EngineSnapshot},
        gui::{rig::Rig, test_fixture},
        pools,
        state::StateController,
    };

    #[cfg(feature = "broadcast")]
    fn idle_broadcast(config: &AppConfig) -> AppBroadcastConfig {
        AppBroadcastConfig::builder(
            Worker::new(WorkerConfig::new()),
            config.worker.pools().clone(),
        )
        .cancel(config.shutdown.child())
        .build()
    }

    #[cfg(not(feature = "broadcast"))]
    fn idle_broadcast(_config: &AppConfig) -> AppBroadcastConfig {
        AppBroadcastConfig::default()
    }

    fn offline_engine() -> (Runtime, AppConfig, Engine, Arc<ArcSwap<EngineSnapshot>>) {
        let (runtime, config) = test_fixture::runtime_and_config();
        let entered = runtime.enter();
        let host = pools::host(
            HostConfig::offline(config.worker.pools().clone())
                .max_block_frames(Rig::DEVICE_BLOCK_FRAMES)
                .build(),
        )
        .expect("test host");
        let analysis = AnalysisHandle::channel(watch::channel(Arc::default()).1).0;
        let session = DeckSet::new(&config, host, {
            let analysis = analysis.clone();
            move |queue, cancel, grids| {
                StateController::new(
                    queue.control().clone(),
                    cancel.child(),
                    analysis.clone(),
                    grids,
                )
            }
        })
        .expect("host accepts the test decks");
        let snapshots = Arc::new(ArcSwap::from_pointee(EngineSnapshot::unpublished()));
        let engine = Engine::new(
            session,
            config.clone(),
            Broadcaster::new(idle_broadcast(&config)),
            Arc::clone(&snapshots),
            analysis,
            Vec::new,
        );
        drop(entered);
        (runtime, config, engine, snapshots)
    }

    struct HeldCleanup {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    impl Observer for HeldCleanup {
        fn on_event(&mut self, _: Event) {}
    }

    impl Drop for HeldCleanup {
        fn drop(&mut self) {
            self.entered.send(()).ok();
            self.release.recv().ok();
        }
    }

    #[kithara::test(native, flash(false))]
    #[case::normal(false)]
    #[case::error(true)]
    fn the_app_owner_joins_shared_worker_cleanup_on_every_return(#[case] fail: bool) {
        let scope = CancelScope::new(None);
        let shutdown = scope.token();
        let worker = Worker::new(WorkerConfig::new().with_cancel(shutdown.child()));
        let (entered, entered_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let dispatcher = worker.dispatcher(
            DispatcherConfig::builder()
                .name("app-owner-cleanup")
                .observer(HeldCleanup {
                    entered,
                    release: release_rx,
                })
                .build(),
        );
        let owner = AppOwner {
            worker: Some(worker.clone()),
            shutdown: shutdown.clone(),
        };
        let (returned, returned_rx) = mpsc::channel();
        let closer = thread::spawn(move || {
            let run = move || {
                let _owner = owner;
                if fail { Err(()) } else { Ok(()) }
            };
            returned.send(run()).expect("application returned");
        });

        let entered = entered_rx.recv_timeout(Instant::now() + Duration::from_secs(2));
        let premature = returned_rx.recv_timeout(Instant::now() + Duration::from_millis(50));
        drop(release);
        closer.join().expect("application owner exits");

        entered.expect("dispatcher cleanup started");
        assert!(
            premature.is_err(),
            "application return must wait for its worker"
        );
        assert_eq!(
            returned_rx
                .try_recv()
                .expect("application returned after cleanup"),
            if fail { Err(()) } else { Ok(()) }
        );
        assert!(shutdown.is_cancelled());
        assert!(worker.is_cancelled());
        assert!(matches!(
            dispatcher.reserve(TaskConfig::new()),
            Err(TaskError::Stopped)
        ));
    }

    #[kithara::test(native, flash(false), timeout(Long))]
    fn retained_close_finishes_the_engine_while_the_session_holds_its_sender() {
        let (runtime, config, engine, snapshots) = offline_engine();
        let (commands, receiver) = tokio_mpsc::unbounded_channel();
        let mut media = media::Session::new(
            snapshots.load_full(),
            commands.clone(),
            config.shutdown.child(),
        );
        let snapshot_tx = media.snapshot_tx();
        let driver = engine::spawn(
            runtime.handle(),
            move || {
                let mut engine = engine;
                media::attach(&mut engine, snapshot_tx);
                Ok(engine)
            },
            receiver,
            config.shutdown.child(),
        )
        .expect("engine starts");
        drop(commands);

        let owner = AppOwner {
            worker: config.base_worker.clone(),
            shutdown: config.shutdown.clone(),
        };
        let (returned, returned_rx) = mpsc::channel();
        let handle = runtime.handle().clone();
        let closer = thread::spawn(move || {
            let finished = finish_after_host(Ok(()), &mut media, &owner, &handle, || {
                driver.finish().map_err(Into::into)
            });
            returned
                .send((finished.map_err(|error| error.to_string()), media, owner))
                .expect("finish reports");
        });

        let returned = returned_rx.recv_timeout(Instant::now() + Duration::from_secs(2));
        if returned.is_err() {
            config.shutdown.cancel();
        }
        closer.join().expect("finish thread exits");
        let (finished, media, owner) = returned
            .expect("retained close must join the engine while the session holds its sender");
        finished.expect("studio finish succeeds");
        assert!(
            !config.shutdown.is_cancelled(),
            "a successful close must not cancel the engine to unblock the join"
        );
        drop(media);
        drop(owner);
        drop(runtime);
    }
}
