use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

use js_sys::{Float32Array, Object, Uint8Array};
use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_platform::{
    sync::mpsc,
    thread::{assert_not_main_thread, spawn_named},
    time::Duration,
    tokio::{
        sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
        task::spawn as task_spawn,
    },
};
use kithara_signal::{AudioSpec, ChannelLayout};
use num_traits::ToPrimitive;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AudioData, AudioDataCopyToOptions, AudioDecoder, AudioDecoderConfig, AudioDecoderInit,
    AudioSampleFormat, EncodedAudioChunk, EncodedAudioChunkInit, EncodedAudioChunkType,
};

use super::protocol::{HostCmd, HostOut};
use crate::{DecodeError, DecodeResult, types::checked_audio_spec};

struct DecoderHost {
    decoder: AudioDecoder,
    _error_callback: Closure<dyn FnMut(JsValue)>,
    _output_callback: Closure<dyn FnMut(AudioData)>,
    clock: Rc<RefCell<Option<PcmClock>>>,
}

enum PcmClock {
    AwaitingOutput {
        configured_rate: u32,
        inputs: Vec<(Duration, u64)>,
    },
    Output {
        origin: Duration,
        spec: AudioSpec,
        frames_seen: u64,
    },
    Failed,
}

impl PcmClock {
    fn new(configured_rate: u32) -> Self {
        Self::AwaitingOutput {
            configured_rate,
            inputs: Vec::new(),
        }
    }

    fn accept(&mut self, pts: Duration, encoded_us: u64) {
        if let Self::AwaitingOutput { inputs, .. } = self
            && inputs.last() != Some(&(pts, encoded_us))
        {
            inputs.push((pts, encoded_us));
        }
    }

    fn next_pts(
        &mut self,
        spec: AudioSpec,
        frames: u32,
        browser_us: u64,
    ) -> DecodeResult<Duration> {
        let (origin, spec, offset) = match self {
            Self::AwaitingOutput {
                configured_rate,
                inputs,
            } => {
                let origin = match output_origin(
                    inputs,
                    *configured_rate,
                    spec.sample_rate.get(),
                    browser_us,
                ) {
                    Ok(origin) => origin,
                    Err(err) => {
                        *self = Self::Failed;
                        return Err(err);
                    }
                };
                *self = Self::Output {
                    origin,
                    spec,
                    frames_seen: u64::from(frames),
                };
                (origin, spec, 0)
            }
            Self::Output {
                origin,
                spec,
                frames_seen,
            } => {
                let offset = *frames_seen;
                *frames_seen =
                    offset
                        .checked_add(u64::from(frames))
                        .ok_or(DecodeError::InvalidData {
                            detail: "WebCodecs PCM output frame count overflows",
                        })?;
                (*origin, *spec, offset)
            }
            Self::Failed => {
                return Err(DecodeError::InvalidData {
                    detail: "WebCodecs PCM clock origin is unavailable",
                });
            }
        };
        let start = spec.frame_at(origin)?;
        let end = start.checked_add(offset).ok_or(DecodeError::InvalidData {
            detail: "WebCodecs PCM output frame offset overflows",
        })?;
        let elapsed = spec.duration_for(end)? - spec.duration_for(start)?;
        origin.checked_add(elapsed).ok_or(DecodeError::InvalidData {
            detail: "WebCodecs PCM output timestamp overflows",
        })
    }
}

fn output_origin(
    inputs: &[(Duration, u64)],
    configured_rate: u32,
    actual_rate: u32,
    browser_us: u64,
) -> DecodeResult<Duration> {
    let candidate_count = if configured_rate == actual_rate {
        1
    } else {
        inputs.len()
    };
    let mut matching = inputs
        .iter()
        .take(candidate_count)
        .filter(|(_, encoded_us)| *encoded_us == browser_us)
        .map(|(pts, _)| *pts);
    let origin = matching.next().ok_or(DecodeError::InvalidData {
        detail: "WebCodecs PCM clock origin has no accepted input",
    })?;
    if matching.any(|pts| pts != origin) {
        return Err(DecodeError::InvalidData {
            detail: "WebCodecs PCM clock origin is ambiguous",
        });
    }
    Ok(origin)
}

struct DecoderState {
    host: DecoderHost,
    announced_generation: Rc<Cell<Option<u64>>>,
    generation: Rc<Cell<u64>>,
    out_tx: mpsc::Sender<HostOut>,
}

#[derive(Debug, thiserror::Error)]
enum HostError {
    #[error("WebCodecs {op} failed: {detail}")]
    Api { op: &'static str, detail: String },
    #[error("WebCodecs AudioData has no sample format")]
    MissingFormat,
    #[error("WebCodecs AudioData channel count {channels} exceeds u16")]
    ChannelCount { channels: u32 },
    #[error("WebCodecs {field} value is invalid: {value}")]
    Number { field: &'static str, value: f64 },
    #[error("WebCodecs PCM buffer size overflow: {frames} frames, {channels} channels")]
    BufferSize { frames: u32, channels: u32 },
}

pub(crate) fn spawn_host<S>(pools: PoolRegion<S>) -> UnboundedSender<HostCmd>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    let (cmd, cmd_rx) = unbounded_channel();
    let worker = spawn_named("kithara-webcodecs-host", move || {
        host_main(cmd_rx, pools);
    });
    std::mem::forget(worker);
    cmd
}

fn host_main<S>(cmd_rx: UnboundedReceiver<HostCmd>, pools: PoolRegion<S>)
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    task_spawn(run_host(cmd_rx, pools));
}

/// Runs commands until every sender drops, then closes the decoders.
///
/// The channel must report its close to a parked host. `sync::mpsc` can lose
/// that wakeup, so the host uses the platform `tokio` channel. It registers the
/// receiver under the same lock as the last sender drop.
async fn run_host<S>(mut cmd_rx: UnboundedReceiver<HostCmd>, pools: PoolRegion<S>)
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    assert_not_main_thread(concat!(module_path!(), "::host_main"));

    let mut decoders = HashMap::new();

    while let Some(cmd) = cmd_rx.recv().await {
        dispatch(cmd, &mut decoders, &pools).await;
    }

    for (decoder_id, state) in decoders {
        close_decoder(decoder_id, state);
    }
}

async fn dispatch<S>(cmd: HostCmd, decoders: &mut HashMap<u64, DecoderState>, pools: &PoolRegion<S>)
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    match cmd {
        HostCmd::Open { id, reply_tx } => on_open(id, reply_tx, decoders, pools),
        HostCmd::Configure {
            decoder_id,
            codec_string,
            description,
            sample_rate,
            channels,
            generation,
        } => {
            let Some(state) = decoders.get_mut(&decoder_id) else {
                tracing::warn!(
                    decoder_id,
                    generation,
                    "ignoring configure for unknown WebCodecs decoder"
                );
                return;
            };
            if generation < state.generation.get() {
                return;
            }
            state.generation.set(generation);
            state.announced_generation.set(None);
            if let Err(err) =
                state
                    .host
                    .configure(&codec_string, description.as_deref(), sample_rate, channels)
            {
                tracing::error!(decoder_id, codec = %codec_string, generation, error = %err, "failed to configure WebCodecs decoder");
                send_error(&state.out_tx, &err, generation);
            }
        }
        HostCmd::Decode {
            decoder_id,
            data,
            pts,
            key,
            generation,
        } => {
            let Some(state) = decoders.get(&decoder_id) else {
                tracing::warn!(
                    decoder_id,
                    generation,
                    "ignoring decode for unknown WebCodecs decoder"
                );
                return;
            };
            if generation != state.generation.get() {
                return;
            }
            let result = state.host.decode(&data, pts, key);
            if let Err(err) = result {
                tracing::error!(decoder_id, generation, pts = ?pts, error = %err, "failed to queue WebCodecs chunk");
                send_error(&state.out_tx, &err, generation);
            }
        }
        HostCmd::Reset {
            decoder_id,
            generation,
        } => {
            let Some(state) = decoders.get_mut(&decoder_id) else {
                tracing::warn!(
                    decoder_id,
                    generation,
                    "ignoring reset for unknown WebCodecs decoder"
                );
                return;
            };
            if generation < state.generation.get() {
                return;
            }
            state.generation.set(generation);
            state.announced_generation.set(None);
            state.host.clock.borrow_mut().take();
            if let Err(err) = state.host.decoder.reset() {
                let err = api_error("reset", &err);
                tracing::error!(decoder_id, generation, error = %err, "failed to reset WebCodecs decoder");
                send_error(&state.out_tx, &err, generation);
            }
        }
        HostCmd::Flush {
            decoder_id,
            generation,
        } => {
            let Some(state) = decoders.get(&decoder_id) else {
                tracing::warn!(
                    decoder_id,
                    generation,
                    "ignoring flush for unknown WebCodecs decoder"
                );
                return;
            };
            if generation != state.generation.get() {
                return;
            }
            let result = JsFuture::from(state.host.decoder.flush())
                .await
                .map(|_| ())
                .map_err(|err| api_error("flush", &err));
            match result {
                Ok(()) => {
                    state.out_tx.send(HostOut::Flushed { generation }).ok();
                }
                Err(err) => {
                    tracing::error!(decoder_id, generation, error = %err, "failed to flush WebCodecs decoder");
                    send_error(&state.out_tx, &err, generation);
                }
            }
        }
        HostCmd::Close { id } => {
            if let Some(state) = decoders.remove(&id) {
                close_decoder(id, state);
            }
        }
    }
}

fn on_open<S>(
    decoder_id: u64,
    out_tx: mpsc::Sender<HostOut>,
    decoders: &mut HashMap<u64, DecoderState>,
    pools: &PoolRegion<S>,
) where
    S: HasPool<f32> + Send + Sync + 'static,
{
    if decoders.contains_key(&decoder_id) {
        let err = DecodeError::backend(HostError::Api {
            op: "open",
            detail: "decoder id is already registered".to_owned(),
        });
        send_error(&out_tx, &err, 0);
        return;
    }
    let generation = Rc::new(Cell::new(0));
    let announced_generation = Rc::new(Cell::new(None));
    match DecoderHost::new(
        decoder_id,
        out_tx.clone(),
        Rc::clone(&generation),
        Rc::clone(&announced_generation),
        pools.clone(),
    ) {
        Ok(host) => {
            decoders.insert(
                decoder_id,
                DecoderState {
                    host,
                    announced_generation,
                    generation,
                    out_tx,
                },
            );
            tracing::debug!(decoder_id, "opened WebCodecs decoder");
        }
        Err(err) => {
            tracing::error!(decoder_id, error = %err, "failed to open WebCodecs decoder");
            send_error(&out_tx, &err, 0);
        }
    }
}

fn close_decoder(decoder_id: u64, state: DecoderState) {
    let DecoderState { host, .. } = state;
    if let Err(err) = host.decoder.close() {
        tracing::warn!(decoder_id, detail = %js_detail(&err), "failed to close WebCodecs decoder");
    } else {
        tracing::debug!(decoder_id, "closed WebCodecs decoder");
    }
}

impl DecoderHost {
    fn new<S>(
        decoder_id: u64,
        out_tx: mpsc::Sender<HostOut>,
        generation: Rc<Cell<u64>>,
        announced_generation: Rc<Cell<Option<u64>>>,
        pools: PoolRegion<S>,
    ) -> DecodeResult<Self>
    where
        S: HasPool<f32> + 'static,
    {
        let error_tx = out_tx.clone();
        let error_generation = Rc::clone(&generation);
        let error_callback = Closure::new(move |value: JsValue| {
            let generation = error_generation.get();
            let detail = js_detail(&value);
            tracing::error!(decoder_id, generation, detail = %detail, "WebCodecs decoder callback failed");
            error_tx.send(HostOut::Error { detail, generation }).ok();
        });

        let clock = Rc::new(RefCell::new(None::<PcmClock>));
        let output_clock = Rc::clone(&clock);
        let output_callback = Closure::new(move |data: AudioData| {
            let generation = generation.get();
            let mut clock = output_clock.borrow_mut();
            let Some(clock) = clock.as_mut() else {
                data.close();
                tracing::debug!(
                    decoder_id,
                    generation,
                    "dropping WebCodecs output without an accepted input"
                );
                return;
            };
            match copy_audio(&data, generation, clock, &pools) {
                Ok(output) => {
                    if announced_generation.get() != Some(generation)
                        && let HostOut::Pcm {
                            sample_rate,
                            channels,
                            ..
                        } = &output
                    {
                        out_tx
                            .send(HostOut::Configured {
                                generation,
                                sample_rate: *sample_rate,
                                channels: *channels,
                            })
                            .ok();
                        announced_generation.set(Some(generation));
                    }
                    out_tx.send(output).ok();
                }
                Err(err) => {
                    tracing::error!(decoder_id, generation, error = %err, "failed to copy WebCodecs AudioData");
                    send_error(&out_tx, &err, generation);
                }
            }
        });

        let init = AudioDecoderInit::new(
            error_callback.as_ref().unchecked_ref(),
            output_callback.as_ref().unchecked_ref(),
        );
        let decoder = AudioDecoder::new(&init).map_err(|err| api_error("create", &err))?;
        Ok(Self {
            decoder,
            clock,
            _error_callback: error_callback,
            _output_callback: output_callback,
        })
    }

    fn configure(
        &self,
        codec: &str,
        description: Option<&[u8]>,
        sample_rate: u32,
        channels: u16,
    ) -> DecodeResult<()> {
        self.clock.borrow_mut().take();
        let config: AudioDecoderConfig = Object::new().unchecked_into();
        config.set_codec(codec);
        config.set_sample_rate(sample_rate);
        config.set_number_of_channels(u32::from(channels));
        if let Some(description) = description {
            let description = Uint8Array::from(description);
            config.set_description_u8_array(&description);
        }
        self.decoder
            .configure(&config)
            .map_err(|err| api_error("configure", &err))?;
        *self.clock.borrow_mut() = Some(PcmClock::new(sample_rate));
        Ok(())
    }

    fn decode(&self, data: &[u8], pts: Duration, key: bool) -> DecodeResult<()> {
        let data = Uint8Array::from(data);
        let chunk_type = if key {
            EncodedAudioChunkType::Key
        } else {
            EncodedAudioChunkType::Delta
        };
        let init = EncodedAudioChunkInit::new_with_u8_array(&data, 0, chunk_type);
        let pts_us = u64::try_from(pts.as_micros())?;
        let timestamp = pts_us.to_f64().ok_or_else(|| {
            DecodeError::backend(HostError::Number {
                field: "timestamp",
                value: f64::INFINITY,
            })
        })?;
        init.set_timestamp_f64(timestamp);
        let chunk = EncodedAudioChunk::new(&init).map_err(|err| api_error("chunk", &err))?;
        let encoded_us = chunk.timestamp().to_u64().ok_or_else(|| {
            DecodeError::backend(HostError::Number {
                field: "encoded timestamp",
                value: chunk.timestamp(),
            })
        })?;
        self.decoder
            .decode(&chunk)
            .map_err(|err| api_error("decode", &err))?;
        let mut clock = self.clock.borrow_mut();
        let clock = clock.as_mut().ok_or(DecodeError::InvalidData {
            detail: "WebCodecs PCM clock has no configuration",
        })?;
        clock.accept(pts, encoded_us);
        Ok(())
    }
}

fn copy_audio<S>(
    data: &AudioData,
    generation: u64,
    clock: &mut PcmClock,
    pools: &PoolRegion<S>,
) -> DecodeResult<HostOut>
where
    S: HasPool<f32>,
{
    let result = copy_audio_inner(data, generation, clock, pools);
    data.close();
    result
}

fn copy_audio_inner<S>(
    data: &AudioData,
    generation: u64,
    clock: &mut PcmClock,
    pools: &PoolRegion<S>,
) -> DecodeResult<HostOut>
where
    S: HasPool<f32>,
{
    let frames = data.number_of_frames();
    let channel_count = data.number_of_channels();
    let channels = u16::try_from(channel_count).map_err(|_| {
        DecodeError::backend(HostError::ChannelCount {
            channels: channel_count,
        })
    })?;
    let sample_rate_value = f64::from(data.sample_rate());
    let sample_rate = sample_rate_value.to_u32().ok_or_else(|| {
        DecodeError::backend(HostError::Number {
            field: "sample rate",
            value: sample_rate_value,
        })
    })?;
    let spec = checked_audio_spec(
        ChannelLayout::unspecified(channels),
        sample_rate,
        "webcodecs.output.sample_rate",
    )?;
    let browser_us = data.timestamp().to_u64().ok_or_else(|| {
        DecodeError::backend(HostError::Number {
            field: "timestamp",
            value: data.timestamp(),
        })
    })?;
    let pts = clock.next_pts(spec, frames, browser_us)?;
    let sample_count = usize::try_from(frames)
        .ok()
        .and_then(|frames| frames.checked_mul(usize::from(channels)))
        .ok_or_else(|| {
            DecodeError::backend(HostError::BufferSize {
                frames,
                channels: channel_count,
            })
        })?;
    let format = data
        .format()
        .ok_or_else(|| DecodeError::backend(HostError::MissingFormat))?;
    let interleaved = if matches!(
        format,
        AudioSampleFormat::U8Planar
            | AudioSampleFormat::S16Planar
            | AudioSampleFormat::S32Planar
            | AudioSampleFormat::F32Planar
    ) {
        copy_planar(data, frames, channels, sample_count, pools)?
    } else {
        copy_interleaved(data, sample_count, pools)?
    };

    Ok(HostOut::Pcm {
        interleaved,
        frames,
        sample_rate,
        channels,
        pts,
        generation,
    })
}

fn copy_interleaved<S>(
    data: &AudioData,
    sample_count: usize,
    pools: &PoolRegion<S>,
) -> DecodeResult<SampleBuffer>
where
    S: HasPool<f32>,
{
    let length = u32::try_from(sample_count).map_err(|_| {
        DecodeError::backend(HostError::BufferSize {
            frames: data.number_of_frames(),
            channels: data.number_of_channels(),
        })
    })?;
    let buffer = Float32Array::new_with_length(length);
    let options = AudioDataCopyToOptions::new(0);
    options.set_format(AudioSampleFormat::F32);
    data.copy_to_with_buffer_source(buffer.as_ref(), &options)
        .map_err(|err| api_error("copyTo", &err))?;
    let mut interleaved = pools.get_with_len::<f32>(sample_count)?;
    buffer.copy_to(&mut interleaved[..]);
    Ok(interleaved)
}

fn copy_planar<S>(
    data: &AudioData,
    frames: u32,
    channels: u16,
    sample_count: usize,
    pools: &PoolRegion<S>,
) -> DecodeResult<SampleBuffer>
where
    S: HasPool<f32>,
{
    let mut interleaved = pools.get_with_len::<f32>(sample_count)?;
    let frame_count = usize::try_from(frames)?;
    let mut scratch = pools.get_with_len::<f32>(frame_count)?;
    let buffer = Float32Array::new_with_length(frames);
    for channel in 0..channels {
        let options = AudioDataCopyToOptions::new(u32::from(channel));
        options.set_format(AudioSampleFormat::F32Planar);
        data.copy_to_with_buffer_source(buffer.as_ref(), &options)
            .map_err(|err| api_error("copyTo", &err))?;
        buffer.copy_to(&mut scratch[..]);
        for (frame, &sample) in scratch.iter().enumerate() {
            interleaved[frame * usize::from(channels) + usize::from(channel)] = sample;
        }
    }
    Ok(interleaved)
}

fn api_error(op: &'static str, value: &JsValue) -> DecodeError {
    DecodeError::backend(HostError::Api {
        op,
        detail: js_detail(value),
    })
}

fn js_detail(value: &JsValue) -> String {
    value.as_string().unwrap_or_else(|| format!("{value:?}"))
}

fn send_error(out_tx: &mpsc::Sender<HostOut>, err: &DecodeError, generation: u64) {
    out_tx
        .send(HostOut::Error {
            generation,
            detail: err.to_string(),
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use kithara_platform::{
        thread::JoinHandle,
        time::{self, Duration, Instant},
    };
    use kithara_test_utils::kithara;
    use wasm_bindgen::prelude::wasm_bindgen;

    use super::*;
    use crate::{
        test_pools::pools,
        webcodecs::protocol::{HostCmd, HostOut},
    };

    fn open_host() -> (UnboundedSender<HostCmd>, mpsc::Receiver<HostOut>) {
        let cmd = spawn_host(pools());
        let (reply_tx, out) = mpsc::channel();
        cmd.send(HostCmd::Open { reply_tx, id: 1 })
            .expect("BUG: host cmd channel closed at spawn");
        (cmd, out)
    }

    #[wasm_bindgen(inline_js = "
let hostSetTimeout;
let hostTimeouts;
export function disableHostTimers() {
    hostSetTimeout = globalThis.setTimeout;
    hostTimeouts = [];
    globalThis.setTimeout = (...args) => {
        hostTimeouts.push(args);
        return 0;
    };
}
export function restoreHostTimers() {
    globalThis.setTimeout = hostSetTimeout;
    for (const args of hostTimeouts) globalThis.setTimeout(...args);
    hostTimeouts = [];
}
")]
    extern "C" {
        #[wasm_bindgen(js_name = disableHostTimers)]
        fn disable_host_timers();
        #[wasm_bindgen(js_name = restoreHostTimers)]
        fn restore_host_timers();
    }

    fn spawn_timerless_host(
        name: &'static str,
        cmd_rx: UnboundedReceiver<HostCmd>,
    ) -> JoinHandle<()> {
        spawn_named(name, move || {
            task_spawn(async move {
                disable_host_timers();
                run_host(cmd_rx, pools()).await;
                restore_host_timers();
            });
        })
    }

    async fn join_timerless_host(worker: JoinHandle<()>) {
        time::timeout(Duration::from_secs(5), worker.join_async())
            .await
            .expect("host worker must stop after the command channel closes")
            .expect("host worker must exit successfully");
    }

    #[kithara::test(wasm, timeout(Long))]
    async fn host_receives_commands_without_browser_timers() {
        let (cmd, cmd_rx) = unbounded_channel();
        let worker = spawn_named("webcodecs-host-without-timers", move || {
            task_spawn(async move {
                disable_host_timers();
                run_host(cmd_rx, pools()).await;
                restore_host_timers();
            });
        });
        let (reply_tx, out) = mpsc::channel();
        cmd.send(HostCmd::Open { reply_tx, id: 1 })
            .expect("open host");
        cmd.send(HostCmd::Configure {
            decoder_id: 1,
            codec_string: "mp3".to_owned(),
            description: None,
            sample_rate: 44_100,
            channels: 2,
            generation: 0,
        })
        .expect("configure host");
        for _ in 0..2 {
            cmd.send(HostCmd::Flush {
                decoder_id: 1,
                generation: 0,
            })
            .expect("flush host");
            let output = time::timeout(Duration::from_secs(5), out.recv_async())
                .await
                .expect("host must wake without a browser timer")
                .expect("host reply");
            assert!(matches!(output, HostOut::Flushed { generation: 0 }));
        }
        drop(cmd);
        time::timeout(Duration::from_secs(5), worker.join_async())
            .await
            .expect("host worker must terminate after the command channel closes")
            .expect("host worker must exit successfully");
    }

    #[kithara::test(wasm, timeout(Long))]
    async fn host_worker_stops_when_channel_closes_before_first_command() {
        let (cmd, cmd_rx) = unbounded_channel();
        let worker = spawn_timerless_host("webcodecs-host-close-before-recv", cmd_rx);
        drop(cmd);
        join_timerless_host(worker).await;
    }

    /// A closed channel must not skip commands that were already queued.
    #[kithara::test(wasm, timeout(Long))]
    async fn host_worker_drains_queued_commands_before_it_stops() {
        let (cmd, cmd_rx) = unbounded_channel();
        let worker = spawn_timerless_host("webcodecs-host-close-with-queue", cmd_rx);
        let (reply_tx, out) = mpsc::channel();
        cmd.send(HostCmd::Open { reply_tx, id: 1 })
            .expect("open host");
        cmd.send(HostCmd::Configure {
            decoder_id: 1,
            codec_string: "mp3".to_owned(),
            description: None,
            sample_rate: 44_100,
            channels: 2,
            generation: 0,
        })
        .expect("configure host");
        cmd.send(HostCmd::Flush {
            decoder_id: 1,
            generation: 0,
        })
        .expect("flush host");
        drop(cmd);
        join_timerless_host(worker).await;
        let output = time::timeout(Duration::from_secs(5), out.recv_async())
            .await
            .expect("host must answer the queued flush")
            .expect("host reply");
        assert!(matches!(output, HostOut::Flushed { generation: 0 }));
    }

    #[kithara::test(wasm, timeout(Long))]
    async fn host_worker_stops_only_after_the_last_sender_drops() {
        let (cmd, cmd_rx) = unbounded_channel();
        let worker = spawn_timerless_host("webcodecs-host-last-sender", cmd_rx);
        let cmd_clone = cmd.clone();
        let (reply_tx, out) = mpsc::channel();
        cmd.send(HostCmd::Open { reply_tx, id: 1 })
            .expect("open host");
        cmd.send(HostCmd::Configure {
            decoder_id: 1,
            codec_string: "mp3".to_owned(),
            description: None,
            sample_rate: 44_100,
            channels: 2,
            generation: 0,
        })
        .expect("configure host");
        cmd.send(HostCmd::Flush {
            decoder_id: 1,
            generation: 0,
        })
        .expect("flush host");
        let output = time::timeout(Duration::from_secs(5), out.recv_async())
            .await
            .expect("host must wake without a browser timer")
            .expect("host reply");
        assert!(matches!(output, HostOut::Flushed { generation: 0 }));
        drop(cmd);
        cmd_clone
            .send(HostCmd::Flush {
                decoder_id: 1,
                generation: 0,
            })
            .expect("clone must keep the host alive");
        let output = time::timeout(Duration::from_secs(5), out.recv_async())
            .await
            .expect("host must wake without a browser timer")
            .expect("host reply");
        assert!(matches!(output, HostOut::Flushed { generation: 0 }));
        drop(cmd_clone);
        join_timerless_host(worker).await;
    }

    #[kithara::test(wasm, timeout(Long))]
    async fn host_flushes_empty_configured_decoder() {
        let (cmd, out) = open_host();
        cmd.send(HostCmd::Configure {
            decoder_id: 1,
            codec_string: "mp3".to_owned(),
            description: None,
            sample_rate: 44_100,
            channels: 2,
            generation: 0,
        })
        .expect("BUG: host cmd channel closed at spawn");
        cmd.send(HostCmd::Flush {
            decoder_id: 1,
            generation: 0,
        })
        .expect("BUG: host cmd channel closed after configure");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(output) = out.try_recv() {
                assert!(
                    matches!(output, HostOut::Flushed { generation: 0 }),
                    "expected HostOut::Flushed, got {output:?}"
                );
                return;
            }
            assert!(
                Instant::now() <= deadline,
                "flush promise never resolved on an empty configured decoder"
            );
            time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[kithara::test(wasm, timeout(Long))]
    async fn host_replies_error_to_garbage_configure() {
        let (cmd, out) = open_host();
        cmd.send(HostCmd::Configure {
            decoder_id: 1,
            codec_string: "garbage/codec".to_owned(),
            description: None,
            sample_rate: 44_100,
            channels: 2,
            generation: 0,
        })
        .expect("BUG: host cmd channel closed at spawn");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(output) = out.try_recv() {
                assert!(
                    matches!(output, HostOut::Error { .. }),
                    "expected HostOut::Error, got {output:?}"
                );
                return;
            }
            assert!(
                Instant::now() <= deadline,
                "host task never replied to invalid configure"
            );
            time::sleep(Duration::from_millis(100)).await;
        }
    }
}
