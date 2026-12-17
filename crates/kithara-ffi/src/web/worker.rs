use kithara::{
    host::wasm,
    platform::{
        CancelScope,
        thread::{assert_not_main_thread, keep_worker_alive},
        tokio::{
            self,
            sync::{broadcast::error::RecvError, mpsc::UnboundedReceiver},
            task::spawn as task_spawn,
        },
    },
    play::{CrossfadeLength, CrossfadeSettings, PlayError},
    queue::{QueueEvent, QueueSettings},
};

use crate::{
    pools::{FfiPools, Pools},
    web::{
        analysis::{AnalysisRequest, AnalysisRuns},
        bridge::WebQueue,
    },
};

pub(super) fn queue_settings() -> QueueSettings {
    QueueSettings::builder()
        .crossfade(CrossfadeSettings {
            duration: CrossfadeLength::Seconds(5.0),
            ..Default::default()
        })
        .build()
}

/// Registers the unique Queue and hosts source analysis off the browser main thread.
/// Playback commands go directly to the Queue's own postbox.
pub(super) fn worker_main(
    queue: WebQueue,
    host_sender: wasm::HostSender<FfiPools>,
    pools: Pools,
    mut analysis_rx: UnboundedReceiver<AnalysisRequest>,
) {
    assert_not_main_thread(concat!(module_path!(), "::worker_main"));
    tracing::debug!("web queue worker entered");
    keep_worker_alive();
    task_spawn(async move {
        tracing::debug!("web queue owner task started");
        let shutdown = CancelScope::new(None);
        let control = queue.control();
        let mut membership = control.subscribe::<QueueEvent>();
        crate::web::observer::source::spawn(&control, shutdown.token());
        let mut host = wasm::remote_host(host_sender);
        let owner = match host.insert(queue) {
            Ok(owner) => owner,
            Err(error) => {
                shutdown.cancel();
                tracing::error!(%error, "host rejected the Web queue");
                return;
            }
        };
        tracing::debug!("web queue registration returned");
        let mut analysis = AnalysisRuns::new(pools);
        loop {
            tokio::select! {
                request = analysis_rx.recv() => {
                    let Some(request) = request else { break };
                    let AnalysisRequest { id, request_id, resources } = request;
                    if let Err(error) = analysis.start_queued(
                        &control, id, request_id, |url| resources.config(url).ok(),
                    ) {
                        crate::web::interop::send_reply(request_id, Err(error));
                    }
                }
                event = membership.recv() => {
                    if matches!(event, Err(RecvError::Closed)) { break; }
                }
            }
            analysis.reconcile(&control);
        }
        shutdown.cancel();
        analysis.clear();
        match host.remove(&owner) {
            Ok(()) | Err(PlayError::SessionGone { .. }) => {}
            Err(error) => tracing::error!(%error, "host refused Web queue removal"),
        }
    });
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use crate::{
        pools,
        web::resources::{ResourceBuilder, consts},
    };

    #[kithara::test(wasm)]
    fn shared_store_keeps_two_hls_working_sets() {
        let state = ResourceBuilder::new(pools::build().expect("resource pools"));
        assert_eq!(
            state.store.ephemeral_cache_capacity(),
            Some(consts::ASSET_CACHE_CAPACITY)
        );
        assert_eq!(consts::ASSET_CACHE_MAX_BYTES, 128 * 1024 * 1024);
    }
}
