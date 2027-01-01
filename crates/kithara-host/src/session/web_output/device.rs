use std::num::NonZeroU32;

use bevy_platform::time::Instant;
use firewheel::ActivateInfo;
use kithara_platform::sync::Arc;
use num_traits::ToPrimitive;
use send_wrapper::SendWrapper;
use wasm_bindgen::prelude::*;

use super::{
    clock::{WebClock, WebReadiness},
    worklet::{ClockStamp, HostOutput},
};
use crate::session::{
    context::SessionGraph,
    state::{DeckNode, SessionStream},
    transport::TransportState,
};

#[wasm_bindgen(module = "/src/session/web_output/device.js")]
extern "C" {
    #[wasm_bindgen(js_name = HostDevice)]
    #[derive(Clone)]
    pub(super) type OutputLease;
    #[wasm_bindgen(constructor, catch, js_class = HostDevice)]
    fn new(
        rate: u32,
        root: &str,
        script: &str,
        module: &JsValue,
        memory: &JsValue,
        channels: u32,
    ) -> Result<OutputLease, JsValue>;
    #[wasm_bindgen(method, getter, js_name = sampleRate)]
    fn sample_rate(this: &OutputLease) -> f64;
    #[wasm_bindgen(method, getter, js_name = currentTime)]
    pub(super) fn current_time(this: &OutputLease) -> f64;
    #[wasm_bindgen(method, getter)]
    fn acquired(this: &OutputLease) -> bool;
    #[wasm_bindgen(method, getter)]
    pub(super) fn ready(this: &OutputLease) -> bool;
    #[wasm_bindgen(method, getter)]
    pub(super) fn error(this: &OutputLease) -> Option<String>;
    #[wasm_bindgen(method, catch)]
    fn install(this: &OutputLease, owner: JsValue) -> Result<(), JsValue>;
    #[wasm_bindgen(method)]
    fn fail(this: &OutputLease, error: &str);
    #[wasm_bindgen(method)]
    fn close(this: &OutputLease);
    #[wasm_bindgen(method)]
    fn observe(this: &OutputLease, notify: &Closure<dyn Fn(bool)>);
}

#[wasm_bindgen]
extern "C" {
    type ImportMeta;
    #[wasm_bindgen(method, getter)]
    fn url(this: &ImportMeta) -> String;
    #[wasm_bindgen(thread_local_v2, js_namespace = import, js_name = meta)]
    static IMPORT_META: ImportMeta;
}

pub(crate) struct WebOutput {
    lease: OutputLease,
    _observer: Closure<dyn Fn(bool)>,
    clock: Option<triple_buffer::Output<ClockStamp>>,
    info: Option<ActivateInfo>,
    requested: u32,
}

impl WebOutput {
    fn acquire(graph: &mut SessionGraph, requested: u32) -> Result<Self, String> {
        let root = IMPORT_META.with(ImportMeta::url);
        let lease = OutputLease::new(
            requested,
            &root,
            include_str!("worklet.js"),
            &wasm_bindgen::module(),
            &wasm_bindgen::memory(),
            2,
        )
        .map_err(|error| format!("audio acquisition failed: {error:?}"))?;
        let source = Arc::new(SendWrapper::new(lease.clone()));
        let readiness = Arc::new(WebReadiness::new(&source));
        let signal = Arc::clone(&readiness);
        let observer = Closure::new(move |running: bool| signal.update(running));
        lease.observe(&observer);
        let mut acquired = Self {
            lease,
            _observer: observer,
            clock: None,
            info: None,
            requested,
        };
        let reported = acquired.lease.sample_rate();
        let rate = reported
            .to_u32()
            .filter(|rate| f64::from(*rate) == reported)
            .and_then(NonZeroU32::new)
            .ok_or("invalid actual AudioContext sample rate")?;
        let block = NonZeroU32::new(
            u32::try_from(crate::consts::WEB_RENDER_QUANTUM).map_err(|error| error.to_string())?,
        )
        .ok_or("empty web processing quantum")?;
        let info = ActivateInfo {
            sample_rate: rate,
            max_block_frames: block,
            num_stream_in_channels: 0,
            num_stream_out_channels: 2,
            input_to_output_latency_seconds: 0.0,
        };
        let (input, output) = triple_buffer::triple_buffer(&ClockStamp {
            main: Instant::now(),
            audio: acquired.lease.current_time(),
        });
        acquired.clock = Some(output);
        acquired.info = Some(info);
        graph.install_web_clock(
            WebClock {
                lease: source,
                input,
                requested,
                info,
                initial: graph.initial_output(),
            },
            Arc::new(move || readiness.ready()),
        );
        Ok(acquired)
    }

    fn advance<S>(&mut self, graph: &mut SessionGraph, decks: &mut [DeckNode]) -> Result<(), String>
    where
        S: kithara_bufpool::HasPool<f32> + Send + Sync + 'static,
    {
        if self.clock.is_none() {
            return Ok(());
        }
        let info = self.info.ok_or("actual web format is unavailable")?;
        let shape = kithara_render::rt::StreamShape::new(info.max_block_frames, info.sample_rate);
        graph.cycle_detected().map_err(|error| error.to_string())?;
        for deck in decks
            .iter()
            .filter(|deck| deck.sampler.is_none() && graph.node_info(deck.node).is_some())
        {
            kithara_render::PlayerNode::<S, TransportState>::prepare_if_initial(
                graph, deck.node, shape,
            )
            .map_err(|error| error.to_string())?;
        }
        if !self.lease.acquired() {
            return Ok(());
        }
        if graph.is_active() {
            return Err("previous web processor is still active".into());
        }
        let processor = graph.activate(info).map_err(|error| error.to_string())?;
        let output = self
            .clock
            .take()
            .ok_or("web clock receiver already transferred")?;
        let owner = HostOutput::new(processor, output, info.sample_rate);
        self.lease
            .install(owner.into())
            .map_err(|error| format!("audio installation failed: {error:?}"))?;
        if let Some(error) = self.lease.error() {
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn start<S>(
        graph: &mut SessionGraph,
        requested: u32,
        decks: &mut [DeckNode],
        previous: Option<SessionStream<Self>>,
    ) -> Result<Self, String>
    where
        S: kithara_bufpool::HasPool<f32> + Send + Sync + 'static,
    {
        let mut acquired = match previous {
            Some(SessionStream::Realtime { _backend }) => _backend,
            None => Self::acquire(graph, requested)?,
            #[cfg(feature = "offline")]
            Some(SessionStream::Offline(_)) => {
                return Err("an offline stream cannot become web output".into());
            }
        };
        if acquired.requested != requested {
            return Err("the previous output acquisition belongs to another requested rate".into());
        }
        if let Some(error) = acquired.lease.error() {
            return Err(error);
        }
        if let Err(error) = acquired.advance::<S>(graph, decks) {
            acquired.lease.fail(&error);
            return Err(error);
        }
        Ok(acquired)
    }
}

impl Drop for WebOutput {
    fn drop(&mut self) {
        self.lease.close();
    }
}

impl crate::session::activity::StreamControl for WebOutput {}

#[cfg(test)]
mod tests {
    use firewheel::FirewheelConfig;
    use kithara_command::{Refused, When};
    use kithara_platform::time::{Duration, Instant};
    use kithara_sampler::{Sampler, SamplerConfig};
    use kithara_test_utils::{
        bufpool::{TestPools, pools},
        test::OutputStartupProbe,
        wait_until,
    };
    use wasm_bindgen::JsCast;
    use wasm_bindgen_futures::JsFuture;
    use wasm_bindgen_test::wasm_bindgen_test;

    use super::*;
    use crate::{
        BeatCycle, Binding, DestinationId, Host, HostCommand, HostConfig, HostSettings,
        HostSettingsChange, PlayError, SamplerDeck, SamplerError, SamplerOutputs, api::Tempo,
    };

    #[wasm_bindgen_test]
    fn cancellation_before_bootstrap_does_not_activate_the_framework_or_advance_its_clock() {
        let mut graph = SessionGraph::new(FirewheelConfig::default());
        let before = graph.heartbeat();
        let output = WebOutput::start::<TestPools>(&mut graph, 44_100, &mut [], None)
            .expect("real AudioContext acquisition");
        assert!(graph.negotiated_shape().is_some());
        assert!(graph.output_starting());
        assert!(
            !graph.is_active(),
            "asynchronous device creation precedes framework activation"
        );
        drop(output);
        assert_eq!(graph.heartbeat(), before);
        assert!(!graph.is_active());
    }

    #[kithara_test_utils::kithara::hang_watchdog]
    async fn invoke_context(context: &JsValue, name: &str) -> Result<(), JsValue> {
        let promise = js_sys::Reflect::get(context, &JsValue::from_str(name))?
            .dyn_into::<js_sys::Function>()?
            .call0(context)?
            .dyn_into::<js_sys::Promise>()?;
        let mut budget = Duration::ZERO;
        hang_park!(|remaining| budget = remaining);
        let message = format!("AudioContext.{name}() did not settle within {budget:?}");
        kithara_platform::time::timeout(budget, JsFuture::from(promise))
            .await
            .map_err(|_| JsValue::from_str(&message))??;
        Ok(())
    }

    #[kithara_test_utils::kithara::test(wasm)]
    async fn installed_output_is_ready_only_while_its_actual_context_runs() -> Result<(), JsValue> {
        let probe = OutputStartupProbe::new()?;
        let mut graph = SessionGraph::new(FirewheelConfig::default());
        let output = WebOutput::start::<TestPools>(&mut graph, 44_100, &mut [], None)
            .expect("actual output acquisition");
        let context = js_sys::Reflect::get(output.lease.as_ref(), &JsValue::from_str("context"))?;
        invoke_context(&context, "resume").await?;
        let acquired = wait_until(Duration::from_secs(5), "actual worklet acquisition", || {
            output.lease.acquired()
        })
        .await;
        let diagnostic = probe.snapshot().await;
        wasm_bindgen_test::console_log!("OUTPUT_DIAGNOSTIC {diagnostic:?}");
        acquired.expect("worklet booted");
        let output = WebOutput::start::<TestPools>(
            &mut graph,
            44_100,
            &mut [],
            Some(SessionStream::Realtime { _backend: output }),
        )
        .expect("same acquired output installs the real processor");
        wait_until(
            Duration::from_secs(5),
            "actual processor installation",
            || graph.output_ready().expect("output status"),
        )
        .await
        .expect("processor installed");
        graph.acknowledge_output();
        let ready = graph.readiness.as_ref().expect("installed clock");
        assert!(ready());
        invoke_context(&context, "suspend").await?;
        assert!(!graph.output_ready().expect("suspended output status"));
        assert!(!ready());
        assert!(graph.has_session_clock());
        invoke_context(&context, "resume").await?;
        assert!(graph.output_ready().expect("resumed output status"));
        assert!(ready());
        drop(output);
        Ok(())
    }

    #[kithara_test_utils::kithara::test(wasm)]
    async fn suspended_output_closes_sampler_admission_and_preserves_elapsed_beats()
    -> Result<(), JsValue> {
        const INITIAL_BPM: f64 = 120.0;
        const NEXT_BPM: f64 = 180.0;
        const BUDGET: Duration = Duration::from_secs(5);
        let settings = HostSettings::builder()
            .tempo(Tempo::new(INITIAL_BPM).expect("tempo"))
            .build();
        let mut host =
            Host::<TestPools>::new(HostConfig::builder(pools()).settings(settings).build())
                .expect("browser host");
        let (_, owner) = host.browser_channel().expect("local owner");
        let context = {
            let state = owner.state.lock();
            let Some(SessionStream::Realtime { _backend: output }) =
                state.as_ref().expect("owner").session.stream.as_ref()
            else {
                panic!("browser output");
            };
            js_sys::Reflect::get(output.lease.as_ref(), &JsValue::from_str("context"))?
        };
        invoke_context(&context, "resume").await?;
        let sampler = Sampler::new(SamplerConfig::builder().build()).expect("resident bank");
        let (mut control, ticket) = host.post_sampler(sampler).expect("registration");
        assert!(matches!(
            ticket.wait_until_async(Instant::now() + BUDGET).await,
            Ok(Ok(None))
        ));
        wait_until(BUDGET, "applied output", || control.snapshot().is_ok())
            .await
            .expect("clock");
        let before = control.snapshot().expect("before suspension");
        invoke_context(&context, "suspend").await?;
        assert!(matches!(control.snapshot(), Err(SamplerError::Unavailable)));
        assert!(matches!(
            control.batch().submit_next(),
            Err(SamplerError::Unavailable)
        ));
        assert!(matches!(control.resume(), Err(SamplerError::Unavailable)));
        let tempo = Tempo::new(NEXT_BPM).expect("new tempo");
        let ticket = host
            .send(HostCommand::Configure(
                HostSettingsChange::Tempo(tempo),
                When::Next,
            ))
            .expect("tempo");
        assert!(matches!(
            ticket.wait_until_async(Instant::now() + BUDGET).await,
            Ok(Ok(Some(_)))
        ));
        assert!(matches!(control.snapshot(), Err(SamplerError::Unavailable)));
        invoke_context(&context, "resume").await?;
        wait_until(BUDGET, "new tempo", || {
            control.snapshot().is_ok_and(|plan| {
                let at = plan.applied().output_frames().end;
                plan.trajectory().anchor_at(at).target_beats_per_second()
                    == tempo.beats_per_second()
            })
        })
        .await
        .expect("tempo reached");
        let after = control.snapshot().expect("recovered");
        let boundary = after
            .trajectory()
            .anchor_at(after.applied().output_frames().end)
            .frame();
        assert!(boundary >= before.applied().output_frames().end);
        assert_eq!(
            before.trajectory().beat_at(boundary),
            after.trajectory().beat_at(boundary)
        );
        Ok(())
    }

    #[kithara_test_utils::kithara::test(wasm)]
    async fn worklet_admits_a_sampler_deck_and_answers_live_batches() -> Result<(), JsValue> {
        const BUDGET: Duration = Duration::from_secs(5);
        let mut host =
            Host::<TestPools>::new(HostConfig::builder(pools()).build()).expect("browser host");
        let (_, owner) = host.browser_channel().expect("local owner");
        let context = {
            let state = owner.state.lock();
            let Some(SessionStream::Realtime { _backend: output }) =
                state.as_ref().expect("owner").session.stream.as_ref()
            else {
                panic!("browser output");
            };
            js_sys::Reflect::get(output.lease.as_ref(), &JsValue::from_str("context"))?
        };
        invoke_context(&context, "resume").await?;
        let sampler = Sampler::new(SamplerConfig::builder().build()).expect("resident bank");
        let buses = sampler.buses().to_vec();
        let (deck, mut control) = SamplerDeck::try_new(
            sampler,
            BeatCycle::new(Binding::new(DestinationId::new(1), 0)),
            &buses,
            &[],
            SamplerOutputs::new(),
            kithara_play::DeckMixerConfig::builder()
                .slots(0usize)
                .build(),
        )
        .expect("deck");
        let (_owned, ticket) = host.post_deck(deck).expect("registration");
        assert!(matches!(
            ticket.wait_until_async(Instant::now() + BUDGET).await,
            Ok(Ok(None))
        ));
        wait_until(BUDGET, "worklet clock", || control.applied().is_some())
            .await
            .expect("clock");
        let live = control.live().expect("producer");
        let (_, seq) = live
            .trigger_next(kithara_sampler::Start::new(kithara_sampler::SlotId(0)))
            .expect("post");
        wait_until(BUDGET, "worklet receipt", || {
            live.receipts().any(|receipt| {
                receipt.seq() == seq
                    && matches!(
                        receipt.outcome(),
                        kithara_sampler::Outcome::Rejected(kithara_sampler::Rejection::Refused(
                            kithara_sampler::Refusal::Unbound(_)
                        ))
                    )
            })
        })
        .await
        .expect("empty slot");
        Ok(())
    }

    #[kithara_test_utils::kithara::test(wasm)]
    async fn a_release_while_suspended_is_refused_and_settles_after_resume() -> Result<(), JsValue>
    {
        const BUDGET: Duration = Duration::from_secs(5);
        let mut host =
            Host::<TestPools>::new(HostConfig::builder(pools()).build()).expect("browser host");
        let (_, owner) = host.browser_channel().expect("local owner");
        let context = {
            let state = owner.state.lock();
            let Some(SessionStream::Realtime { _backend: output }) =
                state.as_ref().expect("owner").session.stream.as_ref()
            else {
                panic!("browser output");
            };
            js_sys::Reflect::get(output.lease.as_ref(), &JsValue::from_str("context"))?
        };
        invoke_context(&context, "resume").await?;
        let sampler = Sampler::new(SamplerConfig::builder().build()).expect("resident bank");
        let (mut control, ticket) = host.post_sampler(sampler).expect("registration");
        assert!(matches!(
            ticket.wait_until_async(Instant::now() + BUDGET).await,
            Ok(Ok(None))
        ));
        wait_until(BUDGET, "applied output", || control.snapshot().is_ok())
            .await
            .expect("clock");
        invoke_context(&context, "suspend").await?;
        let refused = host.remove_sampler(&control).expect("post release");
        assert!(matches!(
            refused.wait_until_async(Instant::now() + BUDGET).await,
            Ok(Err(Refused::Owner(PlayError::NotReady)))
        ));
        assert!(matches!(control.snapshot(), Err(SamplerError::Unavailable)));
        invoke_context(&context, "resume").await?;
        wait_until(BUDGET, "recovered output", || control.snapshot().is_ok())
            .await
            .expect("clock");
        let closing = host.remove_sampler(&control).expect("post release");
        assert!(matches!(
            closing.wait_until_async(Instant::now() + BUDGET).await,
            Ok(Ok(None))
        ));
        assert!(matches!(control.snapshot(), Err(SamplerError::Retired)));
        Ok(())
    }
}
