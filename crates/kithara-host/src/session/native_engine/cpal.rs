use std::sync::atomic::{AtomicU64, Ordering};

use firewheel::{
    ActivateInfo,
    cpal::cpal::{
        self, Device, ErrorKind, FromSample, SampleFormat, SizedSample, StreamConfig,
        traits::{DeviceTrait, StreamTrait},
    },
};
use kithara_play::RouteChangeReason;
use kithara_test_utils::{kithara, probe};
use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Observer, Producer, Split},
};

use super::{
    callback::{CallbackOutcome, OutputCallback},
    device::AcquiredOutput,
    stream::NativeStream,
};
use crate::{consts, session::processor::SessionProcessor};

/// Owns the device callback, whose processor settles before returning to its context.
pub(in crate::session::native_engine) struct CpalStream {
    stream: cpal::Stream,
    install: HeapProd<SessionProcessor>,
    failed: HeapCons<ErrorKind>,
    pause_supported: bool,
    stream_id: u64,
    pub(in crate::session::native_engine) info: ActivateInfo,
}

impl AcquiredOutput {
    pub(in crate::session::native_engine) fn open(self) -> Result<CpalStream, cpal::Error> {
        macro_rules! open_converted {
            ($this:ident, $sid:ident, $scope:ident, $cb:ident, $cap:ident, $failed:ident; $($variant:ident => $ty:ty),+ $(,)?) => {
                match $this.format {
                    SampleFormat::F32 => {
                        let mut handler = F32Output { scope: $scope(SampleFormatCode::F32), callback: $cb };
                        $this.device.build_output_stream(
                            $this.config,
                            move |data: &mut [f32], info| handler.process(data, info),
                            move |error| report_error($sid, &error, &mut $failed),
                            None,
                        )
                    }
                    $(SampleFormat::$variant => ConvertedOutput::open::<$ty>(
                        &$this.device, $this.config, $scope(SampleFormatCode::$variant), $cb, $cap, $failed,
                    ),)+
                    format => return Err(cpal::Error::with_message(ErrorKind::UnsupportedConfig, format!("unsupported output sample format {format}"))),
                }
            };
        }
        let (install, incoming) = HeapRb::new(1).split();
        let (mut failure, failed) = HeapRb::new(2).split();
        let callback = OutputCallback::new(
            incoming,
            usize::from(self.config.channels),
            self.info.sample_rate,
        );
        let (stream_id, rate, channels, cap) = (
            next_stream_id(),
            self.info.sample_rate.get(),
            self.config.channels,
            self.conversion_samples,
        );
        let scope = |code: SampleFormatCode| {
            OutputCallbackScope::new(stream_id, rate, channels, code as u16)
        };
        let stream = open_converted!(
            self, stream_id, scope, callback, cap, failure;
            I8 => i8, I16 => i16, I32 => i32, I64 => i64, U8 => u8, U16 => u16, U32 => u32, U64 => u64, F64 => f64
        )?;
        Ok(CpalStream {
            stream,
            install,
            failed,
            stream_id,
            pause_supported: true,
            info: self.info,
        })
    }
}

/// A missing device displaces the selection. Other route faults only request reopen.
fn route_change_reason(kind: ErrorKind) -> Option<RouteChangeReason> {
    match kind {
        ErrorKind::DeviceNotAvailable => Some(RouteChangeReason::OldDeviceUnavailable),
        ErrorKind::StreamInvalidated | ErrorKind::DeviceChanged => {
            Some(RouteChangeReason::RouteConfigurationChange)
        }
        _ => None,
    }
}

impl CpalStream {
    pub(in crate::session::native_engine) fn take_route_change(
        &mut self,
    ) -> Option<RouteChangeReason> {
        let mut reason = None;
        for _ in 0..2 {
            let Some(kind) = self.failed.try_pop() else {
                break;
            };
            tracing::error!(
                stream_id = self.stream_id,
                ?kind,
                "native output stream reported error"
            );
            let next = route_change_reason(kind);
            if reason != Some(RouteChangeReason::OldDeviceUnavailable) {
                reason = next.or(reason);
            }
        }
        reason
    }

    pub(in crate::session::native_engine) fn reserve_processor(&self) -> Result<(), String> {
        if self.install.is_full() {
            return Err("native processor installation is still occupied".into());
        }
        Ok(())
    }

    pub(in crate::session::native_engine) fn start(
        self,
        processor: SessionProcessor,
    ) -> Result<NativeStream, cpal::Error> {
        let (install, stream) =
            start_with_play(self.install, self.stream, processor, StreamTrait::play)?;
        Ok(Self {
            stream,
            install,
            ..self
        }
        .into())
    }

    /// Probes and pauses the CPAL stream with `Stream::pause()` before idle cleanup drops it.
    pub(in crate::session::native_engine) fn suspend(&mut self) -> Result<bool, String> {
        pause_if_supported(&mut self.pause_supported, || self.stream.pause())
    }
}

pub(in crate::session::native_engine) fn start_with_play<T>(
    mut install: HeapProd<SessionProcessor>,
    stream: T,
    processor: SessionProcessor,
    play: impl FnOnce(&T) -> Result<(), cpal::Error>,
) -> Result<(HeapProd<SessionProcessor>, T), cpal::Error> {
    if let Err(processor) = install.try_push(processor) {
        drop(processor);
        return Err(cpal::Error::with_message(
            ErrorKind::BackendError,
            "native processor installation is still occupied",
        ));
    }
    probe::register_probes();
    if let Err(error) = play(&stream) {
        drop(install);
        drop(stream);
        return Err(error);
    }
    Ok((install, stream))
}

fn next_stream_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug)]
struct OutputCallbackScope {
    stream_id: u64,
    sample_rate: u32,
    channels: u16,
    format_code: u16,
    invocation_seq: u64,
}

impl OutputCallbackScope {
    const fn new(stream_id: u64, sample_rate: u32, channels: u16, format_code: u16) -> Self {
        Self {
            stream_id,
            sample_rate,
            channels,
            format_code,
            invocation_seq: 0,
        }
    }

    fn begin_args(&mut self, frames: u64) -> [u64; 6] {
        self.invocation_seq = self.invocation_seq.saturating_add(1);
        [
            consts::OP_OUTPUT_CALLBACK_BEGIN,
            self.stream_id,
            self.invocation_seq,
            frames,
            u64::from(self.sample_rate),
            (u64::from(self.channels) << consts::CALLBACK_GEOMETRY_CHANNELS_SHIFT)
                | u64::from(self.format_code),
        ]
    }

    #[inline]
    fn emit_begin(&mut self, frames: u64) -> u64 {
        let [a0, a1, a2, a3, a4, a5] = self.begin_args(frames);
        probe::fire_5(a0, a1, a2, a3, a4, a5);
        a2
    }

    #[inline]
    fn emit_end(self, seq: u64, frames: u64, subchunks: u64, outcome: CallbackOutcome) {
        let [a0, a1, a2, a3, a4, a5] = self.end_args(seq, frames, subchunks, outcome);
        probe::fire_5(a0, a1, a2, a3, a4, a5);
    }

    const fn end_args(
        self,
        seq: u64,
        frames: u64,
        subchunks: u64,
        outcome: CallbackOutcome,
    ) -> [u64; 6] {
        let uf = if outcome.inferred_underflow {
            consts::CALLBACK_FLAG_INFERRED_UNDERFLOW
        } else {
            0
        };
        [
            consts::OP_OUTPUT_CALLBACK_END,
            self.stream_id,
            seq,
            frames,
            uf | (subchunks << consts::CALLBACK_END_SUBCHUNKS_SHIFT),
            outcome.inferred_dropped_frames,
        ]
    }

    fn frames_for_samples(self, samples: usize) -> u64 {
        u64::try_from(samples.checked_div(usize::from(self.channels)).unwrap_or(0))
            .unwrap_or(u64::MAX)
    }
}

struct F32Output {
    scope: OutputCallbackScope,
    callback: OutputCallback,
}

impl F32Output {
    #[kithara::rtsan_forbid_blocking]
    fn process(&mut self, data: &mut [f32], info: &cpal::OutputCallbackInfo) {
        let frames = self.scope.frames_for_samples(data.len());
        let seq = self.scope.emit_begin(frames);
        let outcome = self.callback.process(data, info);
        self.scope.emit_end(seq, frames, 1, outcome);
    }
}

struct ConvertedOutput {
    scope: OutputCallbackScope,
    callback: OutputCallback,
    scratch: Box<[f32]>,
    capacity: usize,
}

impl ConvertedOutput {
    fn new(scope: OutputCallbackScope, callback: OutputCallback, capacity: usize) -> Self {
        Self {
            scope,
            callback,
            scratch: vec![0.0_f32; consts::SESSION_OUTPUT_CONVERSION_SAMPLES].into_boxed_slice(),
            capacity,
        }
    }

    fn open<T: SizedSample + FromSample<f32>>(
        device: &Device,
        config: StreamConfig,
        scope: OutputCallbackScope,
        callback: OutputCallback,
        capacity: usize,
        mut failed: HeapProd<ErrorKind>,
    ) -> Result<cpal::Stream, cpal::Error> {
        let stream_id = scope.stream_id;
        let mut handler = Self::new(scope, callback, capacity);
        device.build_output_stream(
            config,
            move |output: &mut [T], info| handler.process(output, info),
            move |error| report_error(stream_id, &error, &mut failed),
            None,
        )
    }

    #[kithara::rtsan_forbid_blocking]
    fn process<T: SizedSample + FromSample<f32>>(
        &mut self,
        output: &mut [T],
        info: &cpal::OutputCallbackInfo,
    ) {
        let total_frames = output
            .len()
            .checked_div(usize::from(self.scope.channels))
            .unwrap_or(0);
        let frames = u64::try_from(total_frames).unwrap_or(u64::MAX);
        let seq = self.scope.emit_begin(frames);
        let mut invocation = self.callback.begin_invocation(total_frames, info);
        let mut subchunks: u64 = 0;
        for chunk in output.chunks_mut(self.capacity) {
            let scratch = self
                .scratch
                .get_mut(..chunk.len())
                .expect("invariant: conversion chunk fits prepared scratch");
            self.callback.render_chunk(&mut invocation, scratch);
            for (dst, sample) in chunk.iter_mut().zip(scratch.iter()) {
                *dst = T::from_sample_(*sample);
            }
            subchunks = subchunks.saturating_add(1);
        }
        self.scope
            .emit_end(seq, frames, subchunks, invocation.outcome);
    }
}

#[repr(u16)]
#[derive(Clone, Copy)]
enum SampleFormatCode {
    F32 = 1,
    I8 = 2,
    I16 = 3,
    I32 = 4,
    I64 = 5,
    U8 = 6,
    U16 = 7,
    U32 = 8,
    U64 = 9,
    F64 = 10,
}

#[repr(u64)]
#[derive(Clone, Copy)]
enum StreamErrorCode {
    Other = 0,
    DeviceNotAvailable = 1,
    StreamInvalidated = 2,
    Xrun = 3,
    BackendError = 4,
}

const fn error_kind_code(kind: ErrorKind) -> StreamErrorCode {
    match kind {
        ErrorKind::DeviceNotAvailable => StreamErrorCode::DeviceNotAvailable,
        ErrorKind::StreamInvalidated => StreamErrorCode::StreamInvalidated,
        ErrorKind::Xrun => StreamErrorCode::Xrun,
        ErrorKind::BackendError => StreamErrorCode::BackendError,
        _ => StreamErrorCode::Other,
    }
}

/// Reserves one notification slot for route changes so diagnostic traffic cannot hide them.
#[kithara::rtsan_forbid_blocking]
fn report_error(stream_id: u64, error: &cpal::Error, failed: &mut HeapProd<ErrorKind>) {
    let kind = error.kind();
    if matches!(
        kind,
        ErrorKind::DeviceNotAvailable | ErrorKind::StreamInvalidated | ErrorKind::DeviceChanged
    ) || failed.vacant_len() > 1
    {
        let _ = failed.try_push(kind);
    }
    probe::fire_5(
        consts::OP_OUTPUT_STREAM_ERROR,
        stream_id,
        error_kind_code(error.kind()) as u64,
        0,
        0,
        0,
    );
}

fn pause_if_supported<F>(supported: &mut bool, pause: F) -> Result<bool, String>
where
    F: FnOnce() -> Result<(), cpal::Error>,
{
    if !*supported {
        return Ok(false);
    }
    match pause() {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::UnsupportedOperation => {
            *supported = false;
            Ok(false)
        }
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, hint::black_box, num::NonZeroU32};

    use kithara_command::When;
    use kithara_events::{EventBus, EventReceiver};
    use kithara_platform::tokio::sync::broadcast::error::TryRecvError;
    use kithara_play::Tempo;
    use kithara_test_utils::test::usdt;
    use kithara_warp::BeatGridId;
    use ringbuf::HeapCons;

    use super::*;
    use crate::{
        session::{TransportEvent, context::SessionGraph, tests::graph::GraphSession},
        settings::HostSettingsChange,
    };

    fn test_callback_info(playback_ms: u64) -> cpal::OutputCallbackInfo {
        cpal::OutputCallbackInfo::new(cpal::OutputStreamTimestamp {
            callback: cpal::StreamInstant::ZERO,
            playback: cpal::StreamInstant::from_millis(playback_ms),
        })
    }

    fn open_processor(rate: u32, max_block_frames: u32) -> (SessionGraph, SessionProcessor) {
        let mut graph = SessionGraph::new(firewheel::FirewheelConfig::default());
        let processor = graph
            .activate(ActivateInfo {
                sample_rate: NonZeroU32::new(rate).expect("rate"),
                max_block_frames: NonZeroU32::new(max_block_frames).expect("block"),
                num_stream_in_channels: 0,
                num_stream_out_channels: 2,
                input_to_output_latency_seconds: 0.0,
            })
            .expect("processor");
        (graph, processor)
    }

    fn setup_processor(
        rate: u32,
        max_block_frames: u32,
    ) -> (
        SessionGraph,
        HeapProd<SessionProcessor>,
        HeapCons<SessionProcessor>,
    ) {
        let (graph, proc_node) = open_processor(rate, max_block_frames);
        let (mut install, incoming) = HeapRb::new(1).split();
        assert!(install.try_push(proc_node).is_ok());
        (graph, install, incoming)
    }

    fn setup_f32_output(
        rate: u32,
        max_block: u32,
        id: u64,
    ) -> (SessionGraph, HeapProd<SessionProcessor>, F32Output) {
        let (graph, install, incoming) = setup_processor(rate, max_block);
        let output = F32Output {
            scope: OutputCallbackScope::new(id, rate, 2, SampleFormatCode::F32 as u16),
            callback: OutputCallback::new(incoming, 2, NonZeroU32::new(rate).expect("rate")),
        };
        (graph, install, output)
    }

    #[kithara::test]
    fn hardware_loss_notifies_owner_while_xrun_keeps_the_route() {
        let (mut failed, mut received) = HeapRb::new(2).split();
        report_error(1, &cpal::Error::new(ErrorKind::Xrun), &mut failed);
        assert_eq!(received.try_pop(), Some(ErrorKind::Xrun));
        report_error(
            1,
            &cpal::Error::new(ErrorKind::DeviceNotAvailable),
            &mut failed,
        );
        assert_eq!(received.try_pop(), Some(ErrorKind::DeviceNotAvailable));
        report_error(
            1,
            &cpal::Error::new(ErrorKind::StreamInvalidated),
            &mut failed,
        );
        assert_eq!(received.try_pop(), Some(ErrorKind::StreamInvalidated));
    }

    #[kithara::test]
    fn a_system_default_change_requests_reopen_without_displacing_a_named_selection() {
        let (mut failed, mut received) = HeapRb::new(2).split();
        report_error(1, &cpal::Error::new(ErrorKind::DeviceChanged), &mut failed);
        assert_eq!(received.try_pop(), Some(ErrorKind::DeviceChanged));
    }

    #[kithara::test]
    #[case::stream_invalidated(ErrorKind::StreamInvalidated)]
    #[case::device_changed(ErrorKind::DeviceChanged)]
    fn an_invalidated_stream_or_changed_default_only_requests_a_reopen(#[case] kind: ErrorKind) {
        assert_eq!(
            route_change_reason(kind),
            Some(RouteChangeReason::RouteConfigurationChange)
        );
    }

    #[kithara::test]
    fn only_a_missing_device_displaces_the_selection() {
        assert_eq!(
            route_change_reason(ErrorKind::DeviceNotAvailable),
            Some(RouteChangeReason::OldDeviceUnavailable)
        );
        assert_eq!(route_change_reason(ErrorKind::Xrun), None);
        assert_eq!(route_change_reason(ErrorKind::BackendError), None);
    }

    #[kithara::test]
    #[case::device_changed(ErrorKind::DeviceChanged)]
    #[case::device_unavailable(ErrorKind::DeviceNotAvailable)]
    #[case::stream_invalidated(ErrorKind::StreamInvalidated)]
    fn callback_notifications_reserve_room_for_route_changes_after_repeated_underruns(
        #[case] kind: ErrorKind,
    ) {
        let (mut failed, mut received) = HeapRb::new(2).split();
        for _ in 0..4 {
            report_error(1, &cpal::Error::new(ErrorKind::Xrun), &mut failed);
        }
        report_error(1, &cpal::Error::new(kind), &mut failed);
        assert_eq!(received.try_pop(), Some(ErrorKind::Xrun));
        assert_eq!(received.try_pop(), Some(kind));
        assert!(received.try_pop().is_none());
    }

    #[kithara::test]
    fn an_unsupported_pause_disables_pausing_for_the_stream() {
        let mut supported = true;
        assert_eq!(
            pause_if_supported(&mut supported, || Err(
                ErrorKind::UnsupportedOperation.into()
            )),
            Ok(false)
        );
        assert!(!supported);
        assert_eq!(
            pause_if_supported(&mut supported, || panic!("skip paused")),
            Ok(false)
        );
    }

    #[kithara::test]
    fn a_failed_pause_is_reported_and_keeps_pausing_enabled() {
        let mut supported = true;
        assert!(
            pause_if_supported(&mut supported, || Err(ErrorKind::DeviceNotAvailable.into()))
                .is_err()
        );
        assert!(supported);
    }

    #[kithara::test]
    fn f32_output_callback_and_enabled_raw_emitter_are_rt_safe_without_permit() {
        probe::register_probes();
        let (graph, _install, mut output) = setup_f32_output(48_000, 512, next_stream_id());
        let (info, mut buffer, trace) = (test_callback_info(0), [0.0_f32; 512 * 2], usdt::scope());
        for frames in [128_usize, 256, 512] {
            output.process(&mut buffer[..frames * 2], &info);
        }
        let recorded = trace.events();
        assert_eq!((output.scope.invocation_seq, graph.heartbeat()), (3, 896));
        assert!(
            graph.audio_clock_instant().is_some()
                && recorded.iter().all(|e| e.target != "kithara_host_probe")
        );
    }

    #[kithara::test]
    fn converted_output_callback_covers_whole_invocation_and_is_rt_safe_without_permit() {
        probe::register_probes();
        let (graph, _install, incoming) = setup_processor(48_000, 128);
        let mut output = ConvertedOutput::new(
            OutputCallbackScope::new(next_stream_id(), 48_000, 2, SampleFormatCode::I16 as u16),
            OutputCallback::new(incoming, 2, NonZeroU32::new(48_000).expect("rate")),
            128 * 2,
        );
        let (mut buffer, trace) = ([i16::MAX; 512 * 2], usdt::scope());
        output.process(&mut buffer, &test_callback_info(0));
        let recorded = trace.events();
        assert_eq!((output.scope.invocation_seq, graph.heartbeat()), (1, 512));
        assert!(
            buffer.iter().all(|&s| s == 0)
                && recorded.iter().all(|e| e.target != "kithara_host_probe")
        );
    }

    #[kithara::test]
    fn converted_output_converts_a_trailing_partial_chunk_before_its_end_record() {
        probe::register_probes();
        let (graph, _install, incoming) = setup_processor(48_000, 128);
        let mut output = ConvertedOutput::new(
            OutputCallbackScope::new(next_stream_id(), 48_000, 2, SampleFormatCode::I16 as u16),
            OutputCallback::new(incoming, 2, NonZeroU32::new(48_000).expect("rate")),
            128 * 2,
        );
        let mut buffer = [i16::MAX; 500 * 2];
        output.process(&mut buffer, &test_callback_info(0));
        assert!(
            buffer.iter().all(|&sample| sample == 0),
            "every sample of every chunk, the trailing one included, reached the device buffer"
        );
        assert_eq!(
            (
                output.scope.invocation_seq,
                graph.heartbeat(),
                output.scope.frames_for_samples(buffer.len())
            ),
            (1, 500, 500)
        );
    }

    #[kithara::test]
    fn a_registered_emitter_publishes_no_record_without_an_invocation() {
        probe::register_probes();
        let (graph, _install, output) = setup_f32_output(48_000, 512, next_stream_id());
        assert_eq!((output.scope.invocation_seq, graph.heartbeat()), (0, 0));
    }

    #[kithara::test]
    fn enabled_raw_emitter_retains_underflow_inference_and_event_clock_controls() {
        probe::register_probes();
        let mut scope = OutputCallbackScope::new(7, 44_100, 2, SampleFormatCode::I16 as u16);
        let [op, _, seq, .., packed] = scope.begin_args(512);
        let exp_packed = (2_u64 << consts::CALLBACK_GEOMETRY_CHANNELS_SHIFT)
            | u64::from(SampleFormatCode::I16 as u16);
        assert_eq!((op, packed), (consts::OP_OUTPUT_CALLBACK_BEGIN, exp_packed));
        let outcome = CallbackOutcome {
            inferred_underflow: true,
            inferred_dropped_frames: 960,
        };
        let [end_op, _, _, _, flags, dropped] = scope.end_args(seq, 512, 4, outcome);
        assert_eq!(
            (
                end_op,
                flags >> consts::CALLBACK_END_SUBCHUNKS_SHIFT,
                dropped
            ),
            (consts::OP_OUTPUT_CALLBACK_END, 4, 960)
        );
        assert_ne!(flags & consts::CALLBACK_FLAG_INFERRED_UNDERFLOW, 0);
        assert_eq!(
            (
                error_kind_code(ErrorKind::Xrun) as u64,
                error_kind_code(ErrorKind::Other) as u64
            ),
            (StreamErrorCode::Xrun as u64, StreamErrorCode::Other as u64)
        );

        let (graph, _install, mut output) = setup_f32_output(48_000, 512, 8);
        let mut buf = [0.0_f32; 480 * 2];
        output.process(&mut buf, &test_callback_info(0));
        let t0 = graph.audio_clock_instant().expect("clock instant");
        let second = output.callback.process(&mut buf, &test_callback_info(10));
        assert!(
            !second.inferred_underflow
                && second.inferred_dropped_frames == 0
                && graph.heartbeat() == 960
        );
        assert!(graph.audio_clock_instant().expect("second instant") >= t0);
    }

    #[kithara::rtsan_forbid_blocking]
    fn forbidden_allocation_fixture() -> usize {
        let alloc = black_box(Vec::<f32>::with_capacity(64));
        black_box(alloc.capacity())
    }

    #[kithara::test]
    #[ignore = "deliberate RTSan negative control: must abort under RTSan without permit"]
    fn deliberate_forbidden_allocation_in_callback_fixture_aborts_under_rtsan() {
        probe::register_probes();
        let (_graph, _install, mut output) = setup_f32_output(48_000, 128, next_stream_id());
        let mut buf = [0.0_f32; 128 * 2];
        output.process(&mut buf, &test_callback_info(0));
        let _ = black_box(forbidden_allocation_fixture());
    }

    #[kithara::test]
    fn start_with_play_registers_probes_off_rt_before_first_callback_runs() {
        let (graph, processor) = open_processor(48_000, 256);
        let (install, incoming) = HeapRb::new(1).split();
        let output = RefCell::new(F32Output {
            scope: OutputCallbackScope::new(
                next_stream_id(),
                48_000,
                2,
                SampleFormatCode::F32 as u16,
            ),
            callback: OutputCallback::new(incoming, 2, NonZeroU32::new(48_000).expect("rate")),
        });
        let mut buffer = [0.0_f32; 256 * 2];
        let trace = usdt::scope();
        let (_install, output) = start_with_play(install, output, processor, |stream| {
            stream
                .borrow_mut()
                .process(&mut buffer, &test_callback_info(0));
            Ok(())
        })
        .expect("f32 start");
        let recorded = trace.events();
        drop(trace);
        assert_eq!(output.into_inner().scope.invocation_seq, 1);
        assert_eq!(graph.heartbeat(), 256);
        assert!(
            recorded
                .iter()
                .all(|event| event.target != "kithara_host_probe")
        );

        let (graph, processor) = open_processor(48_000, 128);
        let (install, incoming) = HeapRb::new(1).split();
        let output = RefCell::new(ConvertedOutput::new(
            OutputCallbackScope::new(next_stream_id(), 48_000, 2, SampleFormatCode::I16 as u16),
            OutputCallback::new(incoming, 2, NonZeroU32::new(48_000).expect("rate")),
            128 * 2,
        ));
        let mut buffer = [i16::MAX; 500 * 2];
        let trace = usdt::scope();
        let (_install, output) = start_with_play(install, output, processor, |stream| {
            stream
                .borrow_mut()
                .process(&mut buffer, &test_callback_info(0));
            Ok(())
        })
        .expect("converted start");
        let recorded = trace.events();
        drop(trace);
        assert!(buffer.iter().all(|&sample| sample == 0));
        assert_eq!(output.into_inner().scope.invocation_seq, 1);
        assert_eq!(graph.heartbeat(), 500);
        assert!(
            recorded
                .iter()
                .all(|event| event.target != "kithara_host_probe")
        );

        let (_graph, held) = open_processor(48_000, 128);
        let (mut install, _incoming) = HeapRb::new(1).split();
        assert!(install.try_push(held).is_ok());
        let (_graph, extra) = open_processor(48_000, 128);
        let error = start_with_play(install, (), extra, |_| Ok(()))
            .err()
            .expect("full install");
        assert_eq!(error.kind(), ErrorKind::BackendError);

        let (_graph, processor) = open_processor(48_000, 128);
        let (install, _incoming) = HeapRb::new(1).split();
        let error = start_with_play(install, (), processor, |_| {
            Err(cpal::Error::new(ErrorKind::DeviceNotAvailable))
        })
        .err()
        .expect("play");
        assert_eq!(error.kind(), ErrorKind::DeviceNotAvailable);
    }

    #[kithara::test]
    fn converted_multi_subchunk_stream_retains_geometry_error_wire_and_on_time_period() {
        probe::register_probes();
        let (graph, _install, incoming) = setup_processor(48_000, 128);
        let mut output = ConvertedOutput::new(
            OutputCallbackScope::new(next_stream_id(), 48_000, 2, SampleFormatCode::I16 as u16),
            OutputCallback::new(incoming, 2, NonZeroU32::new(48_000).expect("rate")),
            128 * 2,
        );
        let trace = usdt::scope();
        let mut first = [i16::MAX; 500 * 2];
        output.process(&mut first, &test_callback_info(0));
        let mut second = [i16::MAX; 512 * 2];
        output.process(&mut second, &test_callback_info(10));
        let recorded = trace.events();
        drop(trace);
        assert!(first.iter().all(|&sample| sample == 0));
        assert!(second.iter().all(|&sample| sample == 0));
        assert_eq!(output.scope.invocation_seq, 2);
        assert_eq!(graph.heartbeat(), 1_012);
        assert!(graph.audio_clock_instant().is_some());
        assert!(
            recorded
                .iter()
                .all(|event| event.target != "kithara_host_probe")
        );

        let first_id = next_stream_id();
        let second_id = next_stream_id();
        assert!(second_id > first_id);

        for (channels, rate, format) in [
            (1_u16, 44_100_u32, SampleFormatCode::I8),
            (2, 48_000, SampleFormatCode::I32),
            (6, 96_000, SampleFormatCode::F64),
        ] {
            let mut scope = OutputCallbackScope::new(1, rate, channels, format as u16);
            let [op, _, _, _, packed_rate, packed] = scope.begin_args(64);
            assert_eq!(op, consts::OP_OUTPUT_CALLBACK_BEGIN);
            assert_eq!(packed_rate, u64::from(rate));
            assert_eq!(
                packed,
                (u64::from(channels) << consts::CALLBACK_GEOMETRY_CHANNELS_SHIFT)
                    | u64::from(format as u16)
            );
        }
        assert_eq!(
            [
                SampleFormatCode::F32 as u16,
                SampleFormatCode::I8 as u16,
                SampleFormatCode::I16 as u16,
                SampleFormatCode::I32 as u16,
                SampleFormatCode::I64 as u16,
                SampleFormatCode::U8 as u16,
                SampleFormatCode::U16 as u16,
                SampleFormatCode::U32 as u16,
                SampleFormatCode::U64 as u16,
                SampleFormatCode::F64 as u16,
            ],
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
        );
        assert_eq!(
            (
                error_kind_code(ErrorKind::DeviceNotAvailable) as u64,
                error_kind_code(ErrorKind::StreamInvalidated) as u64,
                error_kind_code(ErrorKind::Xrun) as u64,
                error_kind_code(ErrorKind::BackendError) as u64,
                error_kind_code(ErrorKind::Other) as u64,
            ),
            (1, 2, 3, 4, 0)
        );

        let (mut failed, _received) = HeapRb::new(2).split();
        let trace = usdt::scope();
        report_error(
            1,
            &cpal::Error::new(ErrorKind::DeviceNotAvailable),
            &mut failed,
        );
        report_error(
            1,
            &cpal::Error::new(ErrorKind::StreamInvalidated),
            &mut failed,
        );
        report_error(1, &cpal::Error::new(ErrorKind::Xrun), &mut failed);
        report_error(1, &cpal::Error::new(ErrorKind::BackendError), &mut failed);
        report_error(1, &cpal::Error::new(ErrorKind::Other), &mut failed);
        let recorded = trace.events();
        drop(trace);
        assert!(
            recorded
                .iter()
                .all(|event| event.target != "kithara_host_probe")
        );
    }

    fn stream_activation_boundary(trace: &usdt::Scope) -> usize {
        if !cfg!(feature = "usdt") {
            return 0;
        }
        let recorded = trace.events();
        let (index, event) = recorded
            .iter()
            .enumerate()
            .find(|(_, event)| event.target == "kithara_host_probe")
            .expect("host activation probe");
        assert_eq!(event.probe, "start_stream");
        assert_eq!(event.field("sample_rate"), Some(48_000));
        index + 1
    }

    #[kithara::test]
    fn enabled_raw_emitter_preserves_transport_event_publication_order_and_timestamps() {
        const TRANSPORT_CALLBACK_INVOCATIONS: u64 = 4;
        let mut session =
            GraphSession::<(HeapProd<SessionProcessor>, ConvertedOutput)>::with_sample_rate(
                NonZeroU32::new(48_000).expect("rate"),
                |ctx, sample_rate, _decks| {
                    let rate = NonZeroU32::new(sample_rate).expect("rate");
                    let processor = ctx
                        .activate(ActivateInfo {
                            sample_rate: rate,
                            max_block_frames: NonZeroU32::new(128).expect("block"),
                            num_stream_in_channels: 0,
                            num_stream_out_channels: 2,
                            input_to_output_latency_seconds: 0.0,
                        })
                        .map_err(|error| error.to_string())?;
                    let (install, incoming) = HeapRb::new(1).split();
                    let output = ConvertedOutput::new(
                        OutputCallbackScope::new(
                            next_stream_id(),
                            sample_rate,
                            2,
                            SampleFormatCode::I16 as u16,
                        ),
                        OutputCallback::new(incoming, 2, rate),
                        128 * 2,
                    );
                    start_with_play(install, output, processor, |_| Ok(()))
                        .map_err(|error| error.to_string())
                },
            );
        let trace = usdt::scope();
        let bus = EventBus::default();
        let mut events: EventReceiver<TransportEvent> = bus.subscribe();
        session
            .install(BeatGridId::allocate().expect("grid id"), bus)
            .expect("install");
        let after_start = stream_activation_boundary(&trace);
        let mut buf = [i16::MAX; 512 * 2];
        session
            .stream_mut()
            .expect("stream")
            .1
            .process(&mut buf, &test_callback_info(0));
        session.tick().expect("tick");
        let initial = session.transport().expect("initial transport");
        let t0 = session
            .ctx_mut()
            .expect("ctx")
            .audio_clock_instant()
            .expect("clock");
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));

        session
            .configure(
                HostSettingsChange::Tempo(Tempo::new(90.0).expect("tempo")),
                When::Next,
            )
            .expect("configure");
        buf = [i16::MAX; 512 * 2];
        session
            .stream_mut()
            .expect("stream")
            .1
            .process(&mut buf, &test_callback_info(10));
        buf = [i16::MAX; 512 * 2];
        session
            .stream_mut()
            .expect("stream")
            .1
            .process(&mut buf, &test_callback_info(20));
        session.tick().expect("tick");
        let committed = session.transport().expect("committed transport");
        assert_eq!(
            events.try_recv().expect("tempo event").event,
            TransportEvent::TempoCommitted {
                beats_per_minute: 90.0,
                revision: u64::from(committed.revision()),
            }
        );
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
        assert!(committed.revision() > initial.revision());
        assert!(f64::from(committed.position()) > f64::from(initial.position()));
        assert!(
            session
                .ctx_mut()
                .expect("ctx")
                .audio_clock_instant()
                .expect("clock")
                >= t0
        );

        buf = [i16::MAX; 512 * 2];
        session
            .stream_mut()
            .expect("stream")
            .1
            .process(&mut buf, &test_callback_info(30));
        session.tick().expect("tick");
        assert_eq!(
            session.transport().expect("transport").revision(),
            committed.revision()
        );
        assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
        assert_eq!(
            session.stream_mut().expect("stream").1.scope.invocation_seq,
            TRANSPORT_CALLBACK_INVOCATIONS
        );
        let recorded = trace.events();
        drop(trace);
        assert!(
            recorded
                .iter()
                .skip(after_start)
                .all(|event| event.target != "kithara_host_probe")
        );
    }
}
