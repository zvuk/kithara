use std::{
    collections::VecDeque,
    io,
    io::ErrorKind,
    num::{NonZeroU16, NonZeroU64},
    sync::atomic::{AtomicBool, Ordering},
};

use kithara_platform::{
    sync::{Arc, mpsc, mpsc::TryRecvError},
    thread,
    thread::ThreadClass,
};
use kithara_stream::{NotReadyCause, PendingReason, ReaderControl};
use symphonia_core::{
    codecs::audio::{
        AudioCodecParameters,
        well_known::{CODEC_ID_ADPCM_IMA_WAV, CODEC_ID_ADPCM_MS},
    },
    errors::{Error, Result},
    formats::{
        FormatId, FormatReader, SeekMode, SeekTo, SeekedTo,
        well_known::{FORMAT_ID_AIFF, FORMAT_ID_WAVE},
    },
    packet::Packet,
    units::{Duration, Timestamp},
};

use super::{adapter::ParserCursor, track::pcm_bytes_per_sample};
use crate::{
    DecodeError, DecodeResult, InputState, PrepareWait,
    consts::{NATIVE_PARSER_ENCODED_BYTE_TARGET, NATIVE_PARSER_MAX_PREPARED_PACKETS},
};

pub(super) struct PacketLayout<'a> {
    pub(super) track_id: u32,
    pub(super) params: &'a AudioCodecParameters,
    pub(super) wav_block_align: Option<NonZeroU16>,
    pub(super) byte_pos_handle: Option<Arc<ParserCursor>>,
}

#[derive(Debug)]
pub(super) struct PacketInfo {
    pub(super) dur: Duration,
    pub(super) pts: Timestamp,
    pub(super) track_id: u32,
}

struct PreparedRead {
    result: Result<Option<Packet>>,
    byte_pos: Option<u64>,
}

enum Request {
    Read {
        generation: u64,
        credits: usize,
        retained_bytes: usize,
    },
    Stop {
        generation: u64,
    },
    Seek {
        generation: u64,
        mode: SeekMode,
        to: SeekTo,
    },
    Retire,
}

enum Reply {
    Read {
        generation: u64,
        read: PreparedRead,
    },
    Stopped {
        generation: u64,
    },
    Seek {
        generation: u64,
        result: Result<SeekedTo>,
        byte_pos: Option<u64>,
    },
    Retired,
}

impl Reply {
    const fn generation(&self) -> Option<u64> {
        match self {
            Self::Read { generation, .. }
            | Self::Stopped { generation }
            | Self::Seek { generation, .. } => Some(*generation),
            Self::Retired => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Idle,
    Reading,
    Stopping,
    Seeking,
    Retiring,
    Retired,
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(super) struct Packets {
    cursor: Option<Arc<ParserCursor>>,
    requests: Option<mpsc::Sender<Request>>,
    completion: mpsc::Receiver<Reply>,
    operation: Operation,
    generation: u64,
    in_flight: usize,
    ready: VecDeque<PreparedRead>,
    ready_bytes: usize,
    terminal_queued: bool,
    packet: Option<Packet>,
    #[field(get, vis = "pub(super)", copy)]
    byte_pos: Option<u64>,
    control: ReaderControl,
    worker: Option<thread::JoinHandle<()>>,
    restore: Option<Arc<AtomicBool>>,
}

struct NativePacketGeometry {
    track_id: u32,
    block_bytes: NonZeroU64,
    frames_per_block: NonZeroU64,
}

impl NativePacketGeometry {
    fn new(
        format: FormatId,
        track_id: u32,
        params: &AudioCodecParameters,
        wav_block_align: Option<NonZeroU16>,
    ) -> DecodeResult<Option<Self>> {
        if !matches!(format, FORMAT_ID_WAVE | FORMAT_ID_AIFF) {
            return Ok(None);
        }
        let (block_bytes, frames_per_block) = if let Some(width) =
            pcm_bytes_per_sample(params.codec)
        {
            let block_bytes = params
                .channels
                .as_ref()
                .and_then(|channels| u64::try_from(channels.count()).ok())
                .and_then(|channels| channels.checked_mul(u64::from(width)))
                .and_then(NonZeroU64::new)
                .ok_or(DecodeError::InvalidData {
                    detail: "native PCM track has no valid frame stride",
                })?;
            if format == FORMAT_ID_WAVE
                && wav_block_align.is_some_and(|align| u64::from(align.get()) != block_bytes.get())
            {
                return Err(DecodeError::InvalidData {
                    detail: "WAV block alignment disagrees with native PCM storage width",
                });
            }
            (block_bytes, NonZeroU64::MIN)
        } else if format == FORMAT_ID_WAVE
            && matches!(params.codec, CODEC_ID_ADPCM_IMA_WAV | CODEC_ID_ADPCM_MS)
        {
            let block_bytes =
                wav_block_align
                    .map(NonZeroU64::from)
                    .ok_or(DecodeError::InvalidData {
                        detail: "native WAV ADPCM track has no header block alignment",
                    })?;
            let frames_per_block = params.frames_per_block.and_then(NonZeroU64::new).ok_or(
                DecodeError::InvalidData {
                    detail: "native WAV ADPCM track has no frames per block",
                },
            )?;
            (block_bytes, frames_per_block)
        } else {
            return Ok(None);
        };
        Ok(Some(Self {
            track_id,
            block_bytes,
            frames_per_block,
        }))
    }

    fn normalize(&self, packet: &mut Packet) -> Result<bool> {
        if packet.track_id != self.track_id {
            return Ok(true);
        }
        if packet.data.is_empty() {
            return Ok(false);
        }
        let bytes = u64::try_from(packet.data.len())
            .map_err(|_| Error::DecodeError("native audio packet byte count overflows"))?;
        if bytes % self.block_bytes != 0 {
            tracing::error!(
                bytes,
                block_bytes = self.block_bytes.get(),
                frames_per_block = self.frames_per_block.get(),
                track_id = packet.track_id,
                pts = packet.pts.get(),
                declared_frames = packet.dur.get(),
                "native audio packet contains an incomplete encoded block"
            );
            return Err(Error::DecodeError(
                "native audio packet contains an incomplete encoded block",
            ));
        }
        let frames = (bytes / self.block_bytes)
            .checked_mul(self.frames_per_block.get())
            .ok_or(Error::DecodeError("native audio packet duration overflows"))?;
        packet.dur = Duration::new(frames);
        Ok(true)
    }
}

fn interrupted(reason: PendingReason) -> Error {
    Error::IoError(io::Error::new(ErrorKind::Interrupted, reason))
}

fn read_bytes(read: &PreparedRead) -> usize {
    read.result
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .map_or(0, |packet| packet.data.len())
}

fn push_ready(packets: &mut Packets, read: PreparedRead) {
    packets.ready_bytes = packets.ready_bytes.saturating_add(read_bytes(&read));
    packets.ready.push_back(read);
}

fn pop_ready(packets: &mut Packets) -> Option<PreparedRead> {
    let read = packets.ready.pop_front()?;
    packets.ready_bytes = packets.ready_bytes.saturating_sub(read_bytes(&read));
    Some(read)
}

fn send_stop(requests: &Option<mpsc::Sender<Request>>, generation: u64) {
    if let Some(requests) = requests {
        drop(requests.send(Request::Stop { generation }));
    }
}

const fn finish_op(packets: &mut Packets, operation: Operation) {
    packets.in_flight = 0;
    packets.operation = operation;
    packets.generation = packets.generation.wrapping_add(1);
}

fn ensure_read_allowed(packets: &Packets) -> Result<()> {
    match packets.operation {
        Operation::Idle | Operation::Reading | Operation::Retired => Ok(()),
        Operation::Stopping | Operation::Seeking => Err(interrupted(packets.pending_reason())),
        Operation::Retiring => Err(interrupted(PendingReason::SessionRetired)),
    }
}

fn apply_read_outcome(packets: &mut Packets, read: PreparedRead, keep_reads: bool) {
    let is_eof = matches!(read.result, Ok(None));
    let is_err = read.result.is_err();
    if keep_reads {
        push_ready(packets, read);
    }
    if is_err {
        packets.terminal_queued = keep_reads;
        finish_op(packets, Operation::Retired);
    } else if is_eof {
        packets.terminal_queued = keep_reads;
        finish_op(packets, Operation::Idle);
    } else {
        packets.in_flight = packets.in_flight.saturating_sub(1);
        if packets.in_flight == 0 {
            finish_op(packets, Operation::Idle);
        }
    }
}

fn retained_bytes(packets: &Packets) -> usize {
    packets
        .packet
        .as_ref()
        .map_or(0, |packet| packet.data.len())
        .saturating_add(packets.ready_bytes)
}

fn used_credits(packets: &Packets) -> usize {
    usize::from(packets.packet.is_some())
        .saturating_add(packets.ready.len())
        .saturating_add(packets.in_flight)
}

fn available_credits(packets: &Packets) -> usize {
    NATIVE_PARSER_MAX_PREPARED_PACKETS.saturating_sub(used_credits(packets))
}

fn clear_prepared(packets: &mut Packets) {
    packets.packet = None;
    packets.byte_pos = None;
    packets.ready.clear();
    packets.ready_bytes = 0;
    packets.terminal_queued = false;
}

fn submit(packets: &mut Packets, request: Request, operation: Operation) -> Result<()> {
    packets.control.clear_pending();
    let Some(requests) = &packets.requests else {
        packets.in_flight = 0;
        packets.operation = Operation::Retired;
        return Err(interrupted(PendingReason::SessionRetired));
    };
    if requests.send(request).is_err() {
        packets.in_flight = 0;
        packets.operation = Operation::Retired;
        return Err(interrupted(PendingReason::SessionRetired));
    }
    packets.operation = operation;
    Ok(())
}

fn receive(packets: &mut Packets, wait: PrepareWait) -> Result<Option<Reply>> {
    let result = match wait {
        PrepareWait::Wait => packets.completion.recv().map(Some).map_err(|_| ()),
        PrepareWait::Poll => match packets.completion.try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(_) => Err(()),
        },
    };
    if let Ok(reply) = result {
        Ok(reply)
    } else {
        packets.in_flight = 0;
        packets.operation = Operation::Retired;
        Err(interrupted(PendingReason::SessionRetired))
    }
}

fn start_read_batch(packets: &mut Packets, credits: usize) -> Result<()> {
    packets.generation = packets.generation.wrapping_add(1);
    packets.terminal_queued = false;
    packets.in_flight = credits;
    let retained = retained_bytes(packets);
    submit(
        packets,
        Request::Read {
            generation: packets.generation,
            credits,
            retained_bytes: retained,
        },
        Operation::Reading,
    )
}

fn finish_read(
    packets: &mut Packets,
    prepared: PreparedRead,
    wait: PrepareWait,
) -> Result<Option<PacketInfo>> {
    packets.byte_pos = prepared.byte_pos;
    match prepared.result {
        Ok(Some(packet)) => {
            let info = PacketInfo {
                track_id: packet.track_id,
                pts: packet.pts,
                dur: packet.dur,
            };
            packets.packet = Some(packet);
            if matches!(packets.operation, Operation::Idle)
                && packets.ready.is_empty()
                && !packets.terminal_queued
                && !packets.control.is_cancelled()
                && retained_bytes(packets) < NATIVE_PARSER_ENCODED_BYTE_TARGET
            {
                let credits = available_credits(packets);
                if credits > 0 {
                    drop(start_read_batch(packets, credits));
                }
            }
            if wait == PrepareWait::Poll && !packets.ready.is_empty() && packets.in_flight > 0 {
                packets.control.notify_progress();
            }
            Ok(Some(info))
        }
        Ok(None) => {
            packets.packet = None;
            packets.terminal_queued = false;
            Ok(None)
        }
        Err(error) => {
            packets.packet = None;
            packets.terminal_queued = false;
            packets.operation = Operation::Retired;
            Err(error)
        }
    }
}

fn apply_reply(packets: &mut Packets, reply: Reply, keep_reads: bool) -> Result<()> {
    if matches!(reply, Reply::Retired) {
        finish_op(packets, Operation::Retired);
        return Ok(());
    }
    if reply.generation() != Some(packets.generation) {
        return Ok(());
    }
    match (packets.operation, reply) {
        (Operation::Reading | Operation::Stopping, Reply::Read { read, .. }) => {
            apply_read_outcome(packets, read, keep_reads);
        }
        (Operation::Reading | Operation::Stopping, Reply::Stopped { .. }) => {
            finish_op(packets, Operation::Idle);
        }
        (Operation::Seeking, Reply::Seek { result, .. }) if !keep_reads => {
            let op = if result.is_ok() {
                Operation::Idle
            } else {
                Operation::Retired
            };
            finish_op(packets, op);
        }
        (Operation::Retiring | Operation::Retired, _) => {}
        _ => {
            return Err(Error::DecodeError(
                "parser replied to a different operation",
            ));
        }
    }
    Ok(())
}

fn drain_replies(packets: &mut Packets, keep_reads: bool) -> Result<()> {
    loop {
        match packets.completion.try_recv() {
            Ok(reply) => apply_reply(packets, reply, keep_reads)?,
            Err(TryRecvError::Empty) => return Ok(()),
            Err(_) => {
                packets.in_flight = 0;
                packets.operation = Operation::Retired;
                return Ok(());
            }
        }
    }
}

/// The parser thread drops its input before it replies `Retired`.
fn retire(packets: &mut Packets) {
    packets.control.cancel();
    if let Some(requests) = &packets.requests {
        drop(requests.send(Request::Retire));
    }
    finish_op(packets, Operation::Retiring);
}

impl Packets {
    pub(super) fn new(
        reader: Box<dyn FormatReader>,
        layout: PacketLayout<'_>,
        control: ReaderControl,
    ) -> DecodeResult<Self> {
        let native_geometry = NativePacketGeometry::new(
            reader.format_info().format,
            layout.track_id,
            layout.params,
            layout.wav_block_align,
        )?;
        let byte_pos_handle = layout.byte_pos_handle;
        let cursor = byte_pos_handle.clone();
        let (requests, requested) = mpsc::channel();
        let (completed, completion) = mpsc::channel();
        let worker_control = control.clone();
        let restore = control.take_parser_restore();
        let worker = thread::spawn_named("kithara-native-parser", move || {
            drop(thread::set_current_class(ThreadClass::AudioFeed));
            Worker {
                reader: Some(reader),
                geometry: native_geometry.as_ref(),
                byte_pos_handle,
                #[cfg(feature = "symphonia")]
                exhausted_isomp4: false,
                queued: None,
                requests: &requested,
                completed: &completed,
                control: &worker_control,
            }
            .run();
        });
        Ok(Self {
            cursor,
            requests: Some(requests),
            completion,
            operation: Operation::Idle,
            generation: 0,
            in_flight: 0,
            ready: VecDeque::with_capacity(NATIVE_PARSER_MAX_PREPARED_PACKETS),
            ready_bytes: 0,
            terminal_queued: false,
            packet: None,
            byte_pos: None,
            control,
            worker: Some(worker),
            restore,
        })
    }

    pub(super) fn data(&self) -> &[u8] {
        self.packet
            .as_ref()
            .map_or(&[], |packet| packet.data.as_ref())
    }

    pub(super) const fn input_state(&self) -> InputState {
        match self.operation {
            Operation::Idle => InputState::Idle,
            Operation::Retired => InputState::Retired,
            Operation::Reading | Operation::Stopping | Operation::Seeking => InputState::Busy,
            Operation::Retiring => InputState::Retiring,
        }
    }

    pub(super) fn pending_reason(&self) -> PendingReason {
        self.control
            .pending_reason()
            .unwrap_or(PendingReason::NotReady(NotReadyCause::OperationPending))
    }

    pub(super) fn prepare_seek(&mut self, wait: PrepareWait) -> Result<Option<SeekedTo>> {
        if !matches!(self.operation, Operation::Seeking) {
            return Ok(None);
        }
        loop {
            let Some(reply) = receive(self, wait)? else {
                return Ok(None);
            };
            match reply {
                Reply::Retired => {
                    finish_op(self, Operation::Retired);
                    return Err(interrupted(PendingReason::SessionRetired));
                }
                Reply::Seek {
                    generation,
                    result,
                    byte_pos,
                } if generation == self.generation => {
                    let op = if result.is_ok() {
                        Operation::Idle
                    } else {
                        Operation::Retired
                    };
                    finish_op(self, op);
                    self.byte_pos = byte_pos;
                    return result.map(Some);
                }
                reply if reply.generation() != Some(self.generation) => {}
                _ => {
                    return Err(Error::DecodeError(
                        "parser replied to a different operation",
                    ));
                }
            }
        }
    }

    pub(super) fn read(&mut self, wait: PrepareWait) -> Result<Option<PacketInfo>> {
        ensure_read_allowed(self)?;
        self.packet = None;
        self.byte_pos = None;

        loop {
            drain_replies(self, true)?;
            if let Some(prepared) = pop_ready(self) {
                return finish_read(self, prepared, wait);
            }
            match self.operation {
                Operation::Retired | Operation::Retiring => {
                    return Err(interrupted(PendingReason::SessionRetired));
                }
                Operation::Seeking | Operation::Stopping => {
                    return Err(interrupted(self.pending_reason()));
                }
                Operation::Idle => start_read_batch(self, available_credits(self).max(1))?,
                Operation::Reading => {}
            }
            let Some(reply) = receive(self, wait)? else {
                return Err(interrupted(self.pending_reason()));
            };
            apply_reply(self, reply, true)?;
        }
    }

    pub(super) fn release_input(&mut self) -> InputState {
        clear_prepared(self);
        drop(drain_replies(self, false));
        match self.operation {
            Operation::Idle if self.control.is_cancelled() => {
                retire(self);
                drop(drain_replies(self, false));
            }
            Operation::Reading | Operation::Stopping | Operation::Seeking => {
                if self.control.pending_reason().is_some() || self.control.is_cancelled() {
                    retire(self);
                    drop(drain_replies(self, false));
                } else if matches!(self.operation, Operation::Reading) {
                    self.operation = Operation::Stopping;
                    if self.in_flight > 1 {
                        send_stop(&self.requests, self.generation);
                    }
                }
            }
            Operation::Idle | Operation::Retiring | Operation::Retired => {}
        }
        self.input_state()
    }

    pub(super) fn seek(
        &mut self,
        mode: SeekMode,
        to: SeekTo,
        wait: PrepareWait,
    ) -> Result<Option<SeekedTo>> {
        if matches!(self.operation, Operation::Retiring | Operation::Retired)
            || (self.operation == Operation::Seeking && wait == PrepareWait::Wait)
        {
            return Err(interrupted(PendingReason::SessionRetired));
        }
        drop(drain_replies(self, false));
        clear_prepared(self);
        if matches!(self.operation, Operation::Retired) {
            return Err(interrupted(PendingReason::SessionRetired));
        }
        if matches!(self.operation, Operation::Reading | Operation::Stopping) {
            if self.control.is_cancelled()
                || (wait == PrepareWait::Wait && self.control.pending_reason().is_some())
            {
                retire(self);
                return Err(interrupted(PendingReason::SessionRetired));
            }
            if matches!(self.operation, Operation::Reading) {
                send_stop(&self.requests, self.generation);
            }
        }
        finish_op(self, Operation::Seeking);
        if let Some(cursor) = &self.cursor {
            cursor
                .pending_seek
                .store(self.generation, Ordering::Release);
            self.control.notify();
        }
        submit(
            self,
            Request::Seek {
                mode,
                to,
                generation: self.generation,
            },
            Operation::Seeking,
        )?;
        self.prepare_seek(wait)
    }
}

/// When `restore` is set, joining the worker keeps a failed open from returning
/// before the worker's dropped reader has run the origin hold's seek-back.
impl Drop for Packets {
    fn drop(&mut self) {
        let restore = self
            .restore
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire));
        self.control.cancel();
        drop(self.requests.take());
        let worker = self.worker.take();
        if restore && let Some(worker) = worker {
            let _ = worker.join();
        }
    }
}

enum BatchStop {
    Continue,
    Fail(Reply),
    Exit,
}

struct Worker<'a> {
    reader: Option<Box<dyn FormatReader>>,
    geometry: Option<&'a NativePacketGeometry>,
    byte_pos_handle: Option<Arc<ParserCursor>>,
    #[cfg(feature = "symphonia")]
    exhausted_isomp4: bool,
    queued: Option<Request>,
    requests: &'a mpsc::Receiver<Request>,
    completed: &'a mpsc::Sender<Reply>,
    control: &'a ReaderControl,
}

fn send_stopped(
    completed: &mpsc::Sender<Reply>,
    control: &ReaderControl,
    generation: u64,
) -> BatchStop {
    if completed.send(Reply::Stopped { generation }).is_err() {
        return BatchStop::Exit;
    }
    control.notify_progress();
    BatchStop::Continue
}

impl Worker<'_> {
    fn poll_batch_control(&mut self, generation: u64, retained_bytes: usize) -> Option<BatchStop> {
        if self.control.is_cancelled() {
            return Some(BatchStop::Exit);
        }
        loop {
            match self.requests.try_recv() {
                Err(TryRecvError::Empty) => break,
                Ok(Request::Retire) | Err(_) => return Some(BatchStop::Exit),
                Ok(Request::Stop { generation: stop }) if stop == generation => {
                    return Some(send_stopped(self.completed, self.control, generation));
                }
                Ok(Request::Stop { .. }) => {}
                Ok(other) => {
                    self.queued = Some(other);
                    return Some(send_stopped(self.completed, self.control, generation));
                }
            }
        }
        if retained_bytes >= NATIVE_PARSER_ENCODED_BYTE_TARGET {
            return Some(send_stopped(self.completed, self.control, generation));
        }
        None
    }

    fn run(mut self) {
        let mut failed = None;
        while let Some(request) = self.queued.take().or_else(|| self.requests.recv().ok()) {
            if self.control.is_cancelled() || matches!(request, Request::Retire) {
                break;
            }
            let stop = match request {
                Request::Read {
                    generation,
                    credits,
                    retained_bytes,
                } => self.run_read_batch(generation, credits, retained_bytes),
                Request::Stop { generation } => {
                    send_stopped(self.completed, self.control, generation)
                }
                Request::Seek {
                    generation,
                    mode,
                    to,
                } => self.run_seek(generation, mode, to),
                Request::Retire => BatchStop::Exit,
            };
            match stop {
                BatchStop::Continue => {}
                BatchStop::Fail(reply) => {
                    failed = Some(reply);
                    break;
                }
                BatchStop::Exit => break,
            }
        }
        drop(self.reader.take());
        if let Some(reply) = failed {
            drop(self.completed.send(reply));
        }
        drop(self.completed.send(Reply::Retired));
        self.control.notify_progress();
    }

    fn run_read_batch(
        &mut self,
        generation: u64,
        mut credits: usize,
        mut retained_bytes: usize,
    ) -> BatchStop {
        while credits > 0 {
            if let Some(stop) = self.poll_batch_control(generation, retained_bytes) {
                return stop;
            }
            let Some(reader) = self.reader.as_deref_mut() else {
                return BatchStop::Exit;
            };
            let read = read_packet(reader, self.geometry);
            if self.control.is_cancelled() {
                return BatchStop::Exit;
            }
            let byte_pos = self
                .byte_pos_handle
                .as_ref()
                .map(|handle| handle.load(Ordering::Acquire));
            let is_eof = matches!(read, Ok(None));
            #[cfg(feature = "symphonia")]
            {
                self.exhausted_isomp4 = isomp4::is_exhausted(reader, is_eof);
            }
            let is_err = read.is_err();
            let prepared = PreparedRead {
                result: read,
                byte_pos,
            };
            let packet_bytes = read_bytes(&prepared);
            let reply = Reply::Read {
                generation,
                read: prepared,
            };
            if is_err && !self.superseded() {
                return BatchStop::Fail(reply);
            }
            if self.completed.send(reply).is_err() {
                return BatchStop::Exit;
            }
            self.control.notify_progress();
            if is_eof {
                return BatchStop::Continue;
            }
            credits -= 1;
            retained_bytes = retained_bytes.saturating_add(packet_bytes);
        }
        BatchStop::Continue
    }

    fn superseded(&self) -> bool {
        self.byte_pos_handle
            .as_ref()
            .is_some_and(|c| c.pending_seek.load(Ordering::Acquire) != 0)
    }

    fn run_seek(&mut self, generation: u64, mode: SeekMode, to: SeekTo) -> BatchStop {
        #[cfg(feature = "symphonia")]
        if let Err(error) = isomp4::rewind_if_needed(
            &mut self.reader,
            &mut self.exhausted_isomp4,
            self.byte_pos_handle.as_deref(),
        ) {
            return BatchStop::Fail(Reply::Seek {
                generation,
                result: Err(error),
                byte_pos: None,
            });
        }
        if let Some(cursor) = &self.byte_pos_handle
            && cursor
                .pending_seek
                .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return BatchStop::Continue;
        }
        let Some(reader) = self.reader.as_deref_mut() else {
            return BatchStop::Exit;
        };
        let result = reader.seek(mode, to);
        if self.control.is_cancelled() {
            return BatchStop::Exit;
        }
        let byte_pos = self
            .byte_pos_handle
            .as_ref()
            .map(|handle| handle.load(Ordering::Acquire));
        let is_err = result.is_err();
        let reply = Reply::Seek {
            generation,
            result,
            byte_pos,
        };
        if is_err && !self.superseded() {
            return BatchStop::Fail(reply);
        }
        if self.completed.send(reply).is_err() {
            return BatchStop::Exit;
        }
        self.control.notify_progress();
        BatchStop::Continue
    }
}

#[cfg(feature = "symphonia")]
mod isomp4 {
    use std::io::{Seek, SeekFrom};

    use symphonia::default::formats::IsoMp4Reader;
    use symphonia_core::{
        errors::Result,
        formats::{FormatOptions, FormatReader, well_known::FORMAT_ID_ISOMP4},
    };

    pub(super) fn is_exhausted(reader: &dyn FormatReader, is_eof: bool) -> bool {
        is_eof && reader.format_info().format == FORMAT_ID_ISOMP4
    }

    /// The isomp4 reader drops its atom cursor past the last atom. Later
    /// packet reads cannot resync even after seek, so rebuild exhausted
    /// readers first.
    pub(super) fn rewind_if_needed(
        reader: &mut Option<Box<dyn FormatReader>>,
        exhausted: &mut bool,
        cursor: Option<&super::ParserCursor>,
    ) -> Result<()> {
        if !std::mem::take(exhausted) {
            return Ok(());
        }
        let Some(owned) = reader.take() else {
            return Ok(());
        };
        let rebuild = || {
            let mut stream = owned.into_inner();
            stream.seek(SeekFrom::Start(0))?;
            IsoMp4Reader::try_new(stream, FormatOptions::default())
        };
        let rebuilt = match cursor {
            Some(cursor) => cursor.rebuild(rebuild),
            None => rebuild(),
        }?;
        *reader = Some(Box::new(rebuilt));
        Ok(())
    }
}

fn read_packet(
    reader: &mut dyn FormatReader,
    geometry: Option<&NativePacketGeometry>,
) -> Result<Option<Packet>> {
    let mut packet = loop {
        match reader.next_packet() {
            Err(Error::ResetRequired) => {}
            result => break result?,
        }
    };
    if let (Some(geometry), Some(packet)) = (geometry, &mut packet)
        && !geometry.normalize(packet)?
    {
        return Ok(None);
    }
    Ok(packet)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    use kithara_test_utils::kithara;
    use symphonia_core::{
        audio::Channels,
        codecs::audio::well_known::{
            CODEC_ID_MP3, CODEC_ID_PCM_ALAW, CODEC_ID_PCM_F32LE, CODEC_ID_PCM_MULAW,
            CODEC_ID_PCM_S16LE, CODEC_ID_PCM_S24LE,
        },
    };

    use super::*;

    fn test_packets(
        control: &ReaderControl,
    ) -> (Packets, mpsc::Receiver<Request>, mpsc::Sender<Reply>) {
        let (requests, requested) = mpsc::channel();
        let (completed, completion) = mpsc::channel();
        let packets = Packets {
            cursor: None,
            requests: Some(requests),
            completion,
            operation: Operation::Idle,
            generation: 0,
            in_flight: 0,
            ready: VecDeque::with_capacity(NATIVE_PARSER_MAX_PREPARED_PACKETS),
            ready_bytes: 0,
            terminal_queued: false,
            packet: None,
            byte_pos: None,
            control: control.clone(),
            worker: None,
            restore: None,
        };
        (packets, requested, completed)
    }

    fn make_packet(pts: i64, dur: u64, data: Vec<u8>) -> Packet {
        Packet::new(0, Timestamp::new(pts), Duration::new(dur), data)
    }

    fn send_read(
        completed: &mpsc::Sender<Reply>,
        generation: u64,
        result: Result<Option<Packet>>,
        byte_pos: Option<u64>,
    ) {
        assert!(
            completed
                .send(Reply::Read {
                    generation,
                    read: PreparedRead { result, byte_pos },
                })
                .is_ok()
        );
    }

    fn next_read_gen(requested: &mpsc::Receiver<Request>) -> (u64, usize, usize) {
        let Ok(Request::Read {
            generation,
            credits,
            retained_bytes,
        }) = requested.try_recv()
        else {
            panic!("expected Read request");
        };
        (generation, credits, retained_bytes)
    }

    #[kithara::test]
    fn native_operations_wait_for_completion_without_resubmitting() {
        let control = ReaderControl::new(None);
        let (mut packets, requested, completed) = test_packets(&control);
        assert_eq!(packets.input_state(), InputState::Idle);
        let pending = PendingReason::NotReady(NotReadyCause::OperationPending);
        for reason in [
            pending,
            PendingReason::NotReady(NotReadyCause::WaitBudgetExhausted),
            PendingReason::Retry,
        ] {
            if reason != pending {
                control.set_pending(reason);
            }
            let Err(error) = packets.read(PrepareWait::Poll) else {
                panic!("a retained read has no packet before completion");
            };
            assert_eq!(super::super::error::pending_reason(&error), Some(reason));
            assert_eq!(packets.input_state(), InputState::Busy);
        }
        let (read_gen, credits, retained_bytes) = next_read_gen(&requested);
        assert_eq!(credits, NATIVE_PARSER_MAX_PREPARED_PACKETS);
        assert_eq!(retained_bytes, 0);
        assert!(matches!(requested.try_recv(), Err(TryRecvError::Empty)));
        control.notify();
        assert_eq!(packets.pending_reason(), pending);
        let packet = Packet::new(7, Timestamp::new(17), Duration::new(3), vec![1, 2, 3]);
        send_read(&completed, read_gen, Ok(Some(packet)), Some(42));
        let read = packets
            .read(PrepareWait::Poll)
            .expect("completed read")
            .expect("one packet");
        assert_eq!(packets.input_state(), InputState::Busy);
        assert_eq!(packets.byte_pos(), Some(42));
        assert_eq!(
            (read.track_id, read.pts, read.dur),
            (7, Timestamp::new(17), Duration::new(3))
        );
        assert_eq!(packets.data(), [1, 2, 3]);

        assert!(
            completed
                .send(Reply::Stopped {
                    generation: read_gen
                })
                .is_ok()
        );
        assert_eq!(packets.release_input(), InputState::Idle);

        let target = Timestamp::new(19);
        assert!(
            packets
                .seek(
                    SeekMode::Accurate,
                    SeekTo::Timestamp {
                        ts: target,
                        track_id: 7
                    },
                    PrepareWait::Poll
                )
                .expect("pending seek")
                .is_none()
        );
        assert_eq!(packets.input_state(), InputState::Busy);
        assert_eq!(packets.pending_reason(), pending);
        let Err(error) = packets.read(PrepareWait::Poll) else {
            panic!("a pending seek cannot produce a read");
        };
        assert_eq!(super::super::error::pending_reason(&error), Some(pending));
        let Ok(Request::Seek {
            generation: seek_gen,
            ..
        }) = requested.try_recv()
        else {
            panic!("expected Seek request");
        };
        assert!(
            packets
                .prepare_seek(PrepareWait::Poll)
                .expect("same seek")
                .is_none()
        );
        assert!(matches!(requested.try_recv(), Err(TryRecvError::Empty)));
        let landed = SeekedTo {
            track_id: 7,
            required_ts: target,
            actual_ts: Timestamp::new(17),
        };
        assert!(
            completed
                .send(Reply::Seek {
                    generation: seek_gen,
                    result: Ok(landed),
                    byte_pos: Some(99)
                })
                .is_ok()
        );
        let actual = packets
            .prepare_seek(PrepareWait::Poll)
            .expect("completed seek")
            .expect("seek landing");
        assert_eq!(packets.input_state(), InputState::Idle);
        assert_eq!(packets.byte_pos(), Some(99));
        assert_eq!(
            (actual.track_id, actual.required_ts, actual.actual_ts),
            (7, target, landed.actual_ts)
        );

        assert!(packets.read(PrepareWait::Poll).is_err());
        let (eof_gen, ..) = next_read_gen(&requested);
        send_read(&completed, eof_gen, Ok(None), Some(100));
        assert!(
            packets
                .read(PrepareWait::Poll)
                .expect("completed EOF")
                .is_none()
        );
        assert!(matches!(requested.try_recv(), Err(TryRecvError::Empty)));
    }

    #[kithara::test]
    #[case::read(false)]
    #[case::seek(true)]
    fn healthy_native_work_finishes_before_input_release(#[case] seeking: bool) {
        let control = ReaderControl::new(None);
        let (mut packets, requested, completed) = test_packets(&control);
        let landed = SeekedTo {
            track_id: 7,
            required_ts: Timestamp::new(19),
            actual_ts: Timestamp::new(17),
        };
        let op_gen = if seeking {
            assert!(
                packets
                    .seek(
                        SeekMode::Accurate,
                        SeekTo::Timestamp {
                            ts: landed.required_ts,
                            track_id: 7
                        },
                        PrepareWait::Poll,
                    )
                    .expect("submit native seek")
                    .is_none()
            );
            let Ok(Request::Seek { generation, .. }) = requested.try_recv() else {
                panic!("expected Seek request");
            };
            generation
        } else {
            assert!(packets.read(PrepareWait::Poll).is_err());
            next_read_gen(&requested).0
        };
        assert_eq!(packets.input_state(), InputState::Busy);
        assert_eq!(packets.release_input(), InputState::Busy);
        assert!(
            !control.is_cancelled(),
            "healthy native work must finish without retirement"
        );
        if seeking {
            assert!(matches!(requested.try_recv(), Err(TryRecvError::Empty)));
        } else {
            assert!(
                matches!(requested.try_recv(), Ok(Request::Stop { generation }) if generation == op_gen)
            );
        }
        control.set_pending(PendingReason::Retry);
        if seeking {
            assert!(
                completed
                    .send(Reply::Seek {
                        generation: op_gen,
                        result: Ok(landed),
                        byte_pos: None
                    })
                    .is_ok()
            );
        } else {
            send_read(&completed, op_gen, Ok(None), None);
        }
        assert_eq!(packets.release_input(), InputState::Idle);
        assert_eq!(packets.input_state(), InputState::Idle);
        assert!(!control.is_cancelled());

        assert!(packets.read(PrepareWait::Poll).is_err());
        assert!(matches!(requested.try_recv(), Ok(Request::Read { .. })));
        assert_eq!(packets.release_input(), InputState::Busy);
        assert_eq!(packets.input_state(), InputState::Busy);
        assert!(!control.is_cancelled());
        drop(requested.try_recv());

        control.set_pending(PendingReason::NotReady(NotReadyCause::SourcePending));
        assert_eq!(packets.release_input(), InputState::Retiring);
        assert_eq!(packets.input_state(), InputState::Retiring);
        assert!(
            control.is_cancelled(),
            "source wait must cancel the retained operation"
        );
        assert!(matches!(requested.try_recv(), Ok(Request::Retire)));
        assert!(completed.send(Reply::Retired).is_ok());
        assert_eq!(packets.release_input(), InputState::Retired);
        assert_eq!(packets.input_state(), InputState::Retired);
    }

    #[kithara::test]
    fn ready_backlog_and_in_flight_io_coexist_with_canonical_input_state() {
        let control = ReaderControl::new(None);
        let (mut packets, requested, completed) = test_packets(&control);

        assert!(packets.read(PrepareWait::Poll).is_err());
        let (generation, ..) = next_read_gen(&requested);

        for idx in 0..2_i64 {
            send_read(
                &completed,
                generation,
                Ok(Some(make_packet(
                    idx,
                    1,
                    vec![u8::try_from(idx).expect("byte"); 16],
                ))),
                None,
            );
        }

        // Remaining credits stay in flight with source wait while ready backlog is consumed.
        control.set_pending(PendingReason::NotReady(NotReadyCause::SourcePending));
        let p0 = packets.read(PrepareWait::Poll).expect("p0").expect("some");
        assert_eq!(p0.pts, Timestamp::ZERO);
        assert_eq!(packets.input_state(), InputState::Busy);

        // Consuming p0 in Poll mode with ready backlog + in-flight I/O restores the coalesced wake permit.
        let mut cx = Context::from_waker(Waker::noop());
        let mut wake = pin!(control.wait_for_progress());
        assert_eq!(wake.as_mut().poll(&mut cx), Poll::Ready(()));

        let p1 = packets.read(PrepareWait::Poll).expect("p1").expect("some");
        assert_eq!(p1.pts, Timestamp::new(1));
        assert_eq!(packets.input_state(), InputState::Busy);
        let mut no_wake = pin!(control.wait_for_progress());
        assert_eq!(no_wake.as_mut().poll(&mut cx), Poll::Pending);

        let Err(pending_err) = packets.read(PrepareWait::Poll) else {
            panic!("empty backlog with in-flight I/O must yield pending");
        };
        assert_eq!(
            super::super::error::pending_reason(&pending_err),
            Some(PendingReason::NotReady(NotReadyCause::SourcePending))
        );
        assert_eq!(packets.input_state(), InputState::Busy);

        // Ready backlog with 0 in-flight I/O keeps InputState::Idle.
        send_read(
            &completed,
            generation,
            Ok(Some(make_packet(2, 1, vec![2; 16]))),
            None,
        );
        send_read(
            &completed,
            generation,
            Ok(Some(make_packet(3, 1, vec![3; 16]))),
            None,
        );
        assert!(completed.send(Reply::Stopped { generation }).is_ok());
        assert!(
            packets
                .read(PrepareWait::Poll)
                .expect("ready packet after stop")
                .is_some()
        );
        assert_eq!(packets.input_state(), InputState::Idle);
    }

    #[kithara::test]
    fn partial_window_eof_and_error_drain_prior_packets_in_order() {
        let control = ReaderControl::new(None);
        let (mut eof_packets, requested, completed) = test_packets(&control);
        assert!(eof_packets.read(PrepareWait::Poll).is_err());
        let (generation, ..) = next_read_gen(&requested);
        for idx in 0..2_i64 {
            send_read(
                &completed,
                generation,
                Ok(Some(make_packet(
                    idx,
                    1,
                    vec![u8::try_from(idx + 1).expect("byte")],
                ))),
                None,
            );
        }
        send_read(&completed, generation, Ok(None), None);
        assert_eq!(
            eof_packets
                .read(PrepareWait::Poll)
                .expect("p0")
                .expect("pkt")
                .pts,
            Timestamp::ZERO
        );
        assert_eq!(
            eof_packets
                .read(PrepareWait::Poll)
                .expect("p1")
                .expect("pkt")
                .pts,
            Timestamp::new(1)
        );
        assert!(eof_packets.read(PrepareWait::Poll).expect("EOF").is_none());

        let err_control = ReaderControl::new(None);
        let (mut err_packets, err_req, err_comp) = test_packets(&err_control);
        assert!(err_packets.read(PrepareWait::Poll).is_err());
        let (err_gen, ..) = next_read_gen(&err_req);
        for idx in 0..2_i64 {
            send_read(
                &err_comp,
                err_gen,
                Ok(Some(make_packet(
                    idx,
                    1,
                    vec![u8::try_from(idx + 10).expect("byte")],
                ))),
                None,
            );
        }
        send_read(
            &err_comp,
            err_gen,
            Err(Error::DecodeError("truncated tail")),
            None,
        );
        assert!(err_comp.send(Reply::Retired).is_ok());

        assert_eq!(
            err_packets
                .read(PrepareWait::Poll)
                .expect("e0")
                .expect("pkt")
                .pts,
            Timestamp::ZERO
        );
        assert_eq!(
            err_packets
                .read(PrepareWait::Poll)
                .expect("e1")
                .expect("pkt")
                .pts,
            Timestamp::new(1)
        );
        assert!(matches!(
            err_packets.read(PrepareWait::Poll),
            Err(Error::DecodeError("truncated tail"))
        ));
        let retired = err_packets
            .read(PrepareWait::Poll)
            .expect_err("retired after error");
        assert_eq!(
            super::super::error::pending_reason(&retired),
            Some(PendingReason::SessionRetired)
        );
    }

    #[kithara::test]
    fn release_input_state_table_handles_idle_busy_retiring_and_stale_replies() {
        // Row 1: Ready backlog with no Read in flight -> discards backlog, returns Idle, allows in-place seek.
        let c1 = ReaderControl::new(None);
        let (mut p1, req1, comp1) = test_packets(&c1);
        assert!(p1.read(PrepareWait::Poll).is_err());
        let (g1, ..) = next_read_gen(&req1);
        for idx in 0..4_i64 {
            send_read(&comp1, g1, Ok(Some(make_packet(idx, 1, vec![1; 16]))), None);
        }
        assert!(p1.read(PrepareWait::Poll).expect("p0").is_some());
        assert_eq!(p1.input_state(), InputState::Idle);
        assert_eq!(p1.release_input(), InputState::Idle);
        assert_eq!(used_credits(&p1), 0);
        assert_eq!(retained_bytes(&p1), 0);
        assert!(
            p1.seek(
                SeekMode::Accurate,
                SeekTo::Timestamp {
                    ts: Timestamp::ZERO,
                    track_id: 0
                },
                PrepareWait::Poll,
            )
            .expect("in-place seek allowed")
            .is_none()
        );
        assert!(matches!(req1.try_recv(), Ok(Request::Seek { .. })));

        // Rows 2-5: Healthy Read -> Busy across partial reply -> Idle on Stopped ->
        // SourcePending -> Retiring discards stale Read/Stopped/Seek -> Retired.
        let c2 = ReaderControl::new(None);
        let (mut p2, req2, comp2) = test_packets(&c2);
        assert!(p2.read(PrepareWait::Poll).is_err());
        let (g2, ..) = next_read_gen(&req2);
        assert_eq!(p2.release_input(), InputState::Busy);
        assert!(matches!(req2.try_recv(), Ok(Request::Stop { generation }) if generation == g2));
        send_read(&comp2, g2, Ok(Some(make_packet(0, 1, vec![1]))), None);
        assert_eq!(p2.release_input(), InputState::Busy);
        assert!(comp2.send(Reply::Stopped { generation: g2 }).is_ok());
        assert_eq!(p2.release_input(), InputState::Idle);

        assert!(p2.read(PrepareWait::Poll).is_err());
        let (g3, ..) = next_read_gen(&req2);
        c2.set_pending(PendingReason::NotReady(NotReadyCause::SourcePending));
        assert_eq!(p2.release_input(), InputState::Retiring);
        assert!(c2.is_cancelled());
        assert!(matches!(req2.try_recv(), Ok(Request::Retire)));

        // Stale replies during Retiring must never restore Idle.
        send_read(&comp2, g3, Ok(Some(make_packet(0, 1, vec![9]))), None);
        assert!(comp2.send(Reply::Stopped { generation: g3 }).is_ok());
        let dummy_landed = SeekedTo {
            track_id: 0,
            required_ts: Timestamp::ZERO,
            actual_ts: Timestamp::ZERO,
        };
        assert!(
            comp2
                .send(Reply::Seek {
                    generation: g3,
                    result: Ok(dummy_landed),
                    byte_pos: None
                })
                .is_ok()
        );
        assert_eq!(p2.release_input(), InputState::Retiring);
        assert_eq!(p2.input_state(), InputState::Retiring);
        assert_eq!(used_credits(&p2), 0);

        assert!(comp2.send(Reply::Retired).is_ok());
        assert_eq!(p2.release_input(), InputState::Retired);
        assert_eq!(p2.input_state(), InputState::Retired);
    }

    #[kithara::test]
    fn availability_notify_and_pending_do_not_replace_operation_identity() {
        let control = ReaderControl::new(None);
        let (mut packets, requested, completed) = test_packets(&control);

        assert_eq!(packets.input_state(), InputState::Idle);
        control.set_pending(PendingReason::Retry);
        assert_eq!(packets.input_state(), InputState::Idle);

        let rev_before = control.revision();
        let mut cx = Context::from_waker(Waker::noop());
        let mut waiting = pin!(control.wait_for_progress());
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Pending);

        control.notify();
        assert_eq!(control.revision(), rev_before.wrapping_add(1));
        assert_eq!(control.pending_reason(), None);
        assert_eq!(packets.input_state(), InputState::Idle);
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Pending);

        let Err(pending_err) = packets.read(PrepareWait::Poll) else {
            panic!("empty idle window submits read batch");
        };
        assert_eq!(
            super::super::error::pending_reason(&pending_err),
            Some(PendingReason::NotReady(NotReadyCause::OperationPending))
        );
        assert_eq!(packets.input_state(), InputState::Busy);
        let (active_gen, ..) = next_read_gen(&requested);

        // Availability notify updates revision without invalidating the active read generation.
        control.notify();
        assert_eq!(control.revision(), rev_before.wrapping_add(2));
        assert_eq!(packets.input_state(), InputState::Busy);
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Pending);
        send_read(
            &completed,
            active_gen.wrapping_add(1),
            Ok(Some(make_packet(99, 1, vec![9; 8]))),
            None,
        );
        assert!(packets.read(PrepareWait::Poll).is_err());
        assert_eq!(packets.input_state(), InputState::Busy);

        send_read(
            &completed,
            active_gen,
            Ok(Some(make_packet(0, 1, vec![1; 16]))),
            Some(16),
        );
        send_read(
            &completed,
            active_gen,
            Ok(Some(make_packet(1, 1, vec![2; 16]))),
            Some(32),
        );
        assert!(
            completed
                .send(Reply::Stopped {
                    generation: active_gen
                })
                .is_ok()
        );
        let first = packets
            .read(PrepareWait::Poll)
            .expect("matching generation reply arrives")
            .expect("packet");
        assert_eq!(first.pts, Timestamp::ZERO);
        assert_eq!(packets.data(), &[1; 16]);
        assert_eq!(packets.byte_pos(), Some(16));
        assert_eq!(packets.input_state(), InputState::Idle);
        assert_eq!(retained_bytes(&packets), 32);
        assert_eq!(used_credits(&packets), 2);

        assert_eq!(packets.release_input(), InputState::Idle);
        assert_eq!(retained_bytes(&packets), 0);
        assert_eq!(used_credits(&packets), 0);

        assert!(packets.read(PrepareWait::Poll).is_err());
        let (eof_gen, ..) = next_read_gen(&requested);
        send_read(&completed, eof_gen, Ok(None), None);
        assert!(packets.read(PrepareWait::Poll).expect("EOF").is_none());
        assert_eq!(packets.input_state(), InputState::Idle);
        assert_eq!(retained_bytes(&packets), 0);
        assert_eq!(used_credits(&packets), 0);
    }

    #[kithara::test]
    fn standalone_seek_stops_healthy_read_ahead_and_discards_stale_replies() {
        let control = ReaderControl::new(None);
        let (mut packets, requested, completed) = test_packets(&control);

        assert!(packets.read(PrepareWait::Poll).is_err());
        let (old_gen, ..) = next_read_gen(&requested);
        control.set_pending(PendingReason::Retry);
        assert!(
            packets
                .seek(
                    SeekMode::Accurate,
                    SeekTo::Timestamp {
                        ts: Timestamp::new(90),
                        track_id: 0
                    },
                    PrepareWait::Poll,
                )
                .expect("pending seek")
                .is_none()
        );
        assert!(
            matches!(requested.try_recv(), Ok(Request::Stop { generation }) if generation == old_gen)
        );
        let Ok(Request::Seek {
            generation: seek_gen,
            ..
        }) = requested.try_recv()
        else {
            panic!("expected Seek");
        };
        assert!(!control.is_cancelled());
        control.set_pending(PendingReason::Retry);
        let to = SeekTo::Timestamp {
            ts: Timestamp::new(50),
            track_id: 0,
        };
        assert!(
            packets
                .seek(SeekMode::Accurate, to, PrepareWait::Poll)
                .unwrap()
                .is_none()
        );
        let Ok(Request::Seek { generation, .. }) = requested.try_recv() else {
            panic!()
        };
        assert_ne!(generation, seek_gen);
        let seek_gen = generation;
        control.notify();
        send_read(
            &completed,
            old_gen,
            Ok(Some(make_packet(0, 1, vec![7]))),
            None,
        );
        assert!(
            completed
                .send(Reply::Stopped {
                    generation: old_gen
                })
                .is_ok()
        );
        assert!(
            packets
                .prepare_seek(PrepareWait::Poll)
                .expect("stale ignored")
                .is_none()
        );
        let landed = SeekedTo {
            track_id: 0,
            required_ts: Timestamp::new(50),
            actual_ts: Timestamp::new(48),
        };
        assert!(
            completed
                .send(Reply::Seek {
                    generation: seek_gen,
                    result: Ok(landed),
                    byte_pos: Some(128)
                })
                .is_ok()
        );
        let actual = packets
            .prepare_seek(PrepareWait::Poll)
            .expect("settled")
            .expect("landed");
        assert_eq!(actual.actual_ts, Timestamp::new(48));
        assert_eq!(packets.byte_pos(), Some(128));
        assert_eq!(packets.input_state(), InputState::Idle);

        assert!(packets.read(PrepareWait::Poll).is_err());
        let (new_gen, ..) = next_read_gen(&requested);
        send_read(
            &completed,
            new_gen,
            Ok(Some(make_packet(48, 2, vec![9]))),
            Some(129),
        );
        let post = packets
            .read(PrepareWait::Poll)
            .expect("post-seek packet")
            .expect("present");
        assert_eq!(post.pts, Timestamp::new(48));
        assert_eq!(packets.data(), &[9]);
    }

    #[kithara::test]
    fn native_pcm_geometry_uses_storage_width_and_preserves_packet_fields() {
        for (codec, width) in [
            (CODEC_ID_PCM_S16LE, 2_u16),
            (CODEC_ID_PCM_S24LE, 3),
            (CODEC_ID_PCM_F32LE, 4),
            (CODEC_ID_PCM_ALAW, 1),
            (CODEC_ID_PCM_MULAW, 1),
        ] {
            let mut params = AudioCodecParameters::new();
            params
                .for_codec(codec)
                .with_channels(Channels::Discrete(2))
                .with_bits_per_sample(12);
            for format in [FORMAT_ID_WAVE, FORMAT_ID_AIFF] {
                let geometry =
                    NativePacketGeometry::new(format, 7, &params, NonZeroU16::new(width * 2))
                        .expect("valid native PCM geometry")
                        .expect("native track geometry");
                let data = vec![23; usize::from(width) * 2 * 3];
                let mut packet =
                    Packet::new(7, Timestamp::new(17), Duration::new(99), data.clone());
                packet.dts = Timestamp::new(13);
                packet.trim_start = Duration::new(1);
                packet.trim_end = Duration::new(2);
                assert!(
                    geometry
                        .normalize(&mut packet)
                        .expect("complete PCM frames")
                );
                assert_eq!(packet.dur, Duration::new(3));
                assert_eq!(packet.pts, Timestamp::new(17));
                assert_eq!(packet.dts, Timestamp::new(13));
                assert_eq!(packet.track_id, 7);
                assert_eq!(packet.trim_start, Duration::new(1));
                assert_eq!(packet.trim_end, Duration::new(2));
                assert_eq!(packet.data.as_ref(), data);
            }
        }
    }

    #[kithara::test]
    fn native_geometry_rejects_incomplete_blocks_and_inconsistent_headers() {
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_ADPCM_IMA_WAV)
            .with_channels(Channels::Discrete(1))
            .with_frames_per_block(9);
        assert!(matches!(
            NativePacketGeometry::new(FORMAT_ID_WAVE, 0, &params, None),
            Err(DecodeError::InvalidData { .. })
        ));
        let geometry = NativePacketGeometry::new(FORMAT_ID_WAVE, 0, &params, NonZeroU16::new(8))
            .expect("IMA geometry")
            .expect("IMA track geometry");
        let mut packet = make_packet(0, 18, vec![0; 8]);
        assert!(geometry.normalize(&mut packet).expect("one IMA block"));
        assert_eq!(packet.dur, Duration::new(9));
        packet.data = vec![0; 7].into_boxed_slice();
        assert!(matches!(
            geometry.normalize(&mut packet),
            Err(Error::DecodeError(_))
        ));
        packet.data = Box::default();
        assert!(!geometry.normalize(&mut packet).expect("physical EOF"));
        params.for_codec(CODEC_ID_PCM_S16LE);
        assert!(matches!(
            NativePacketGeometry::new(FORMAT_ID_WAVE, 0, &params, NonZeroU16::new(4)),
            Err(DecodeError::InvalidData { .. })
        ));
    }

    #[kithara::test]
    fn riff_mpeg_packets_do_not_acquire_native_block_geometry() {
        let mut params = AudioCodecParameters::new();
        params.for_codec(CODEC_ID_MP3);
        assert!(
            NativePacketGeometry::new(FORMAT_ID_WAVE, 0, &params, NonZeroU16::new(1))
                .expect("MPEG track uses its packet clock")
                .is_none()
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod native {
        use std::sync::atomic::AtomicUsize;

        use kithara_platform::sync::CondvarGate;
        use symphonia_core::{
            formats::{FormatInfo, MediaInfo, Track, well_known::FORMAT_ID_MP3},
            io::{MediaSourceStream, MediaSourceStreamOptions},
            meta::{Metadata, MetadataLog},
        };

        use super::*;
        use crate::symphonia::error;

        fn wait_gate(gate: &CondvarGate<bool>) {
            let mut guard = gate.lock();
            while !*guard {
                guard = gate.wait(guard);
            }
            drop(guard);
        }

        struct ScriptedFormatReader {
            format: FormatInfo,
            media: MediaInfo,
            metadata: MetadataLog,
            tracks: Vec<Track>,
            items: VecDeque<Result<Option<Packet>>>,
            read_calls: Arc<AtomicUsize>,
            byte_pos: Arc<ParserCursor>,
            gate_after: Option<usize>,
            gate: Option<Arc<CondvarGate<bool>>>,
            gate_entered: Option<Arc<CondvarGate<bool>>>,
        }

        impl ScriptedFormatReader {
            fn new(items: Vec<Result<Option<Packet>>>) -> Self {
                Self {
                    format: FormatInfo {
                        format: FORMAT_ID_MP3,
                        short_name: "mp3",
                        long_name: "MPEG Audio Layer 3",
                    },
                    media: MediaInfo::default(),
                    metadata: MetadataLog::default(),
                    tracks: Vec::new(),
                    items: items.into(),
                    read_calls: Arc::new(AtomicUsize::new(0)),
                    byte_pos: Arc::new(ParserCursor::default()),
                    gate_after: None,
                    gate: None,
                    gate_entered: None,
                }
            }
        }

        impl FormatReader for ScriptedFormatReader {
            fn format_info(&self) -> &FormatInfo {
                &self.format
            }

            fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
            where
                Self: 's,
            {
                MediaSourceStream::new(
                    Box::new(io::Cursor::new(Vec::<u8>::new())),
                    MediaSourceStreamOptions::default(),
                )
            }

            fn media_info(&self) -> &MediaInfo {
                &self.media
            }

            fn metadata(&mut self) -> Metadata<'_> {
                self.metadata.metadata()
            }

            fn next_packet(&mut self) -> Result<Option<Packet>> {
                let index = self.read_calls.fetch_add(1, Ordering::AcqRel);
                if let (Some(limit), Some(gate)) = (self.gate_after, &self.gate)
                    && index >= limit
                {
                    if let Some(entered) = &self.gate_entered {
                        *entered.lock() = true;
                        entered.notify_all();
                    }
                    wait_gate(gate);
                }
                let next = self.items.pop_front().unwrap_or(Ok(None));
                if let Ok(Some(packet)) = &next {
                    self.byte_pos.fetch_add(
                        u64::try_from(packet.data.len()).unwrap_or(0),
                        Ordering::Release,
                    );
                }
                next
            }

            fn seek(&mut self, _mode: SeekMode, to: SeekTo) -> Result<SeekedTo> {
                let target = match to {
                    SeekTo::Timestamp { ts, .. } => ts,
                    SeekTo::Time { .. } => Timestamp::ZERO,
                };
                Ok(SeekedTo {
                    track_id: 0,
                    required_ts: target,
                    actual_ts: target,
                })
            }

            fn tracks(&self) -> &[Track] {
                &self.tracks
            }
        }

        #[kithara::test(native)]
        #[kithara::hang_watchdog]
        fn window_amortizes_requests_and_publishes_first_packet_immediately() {
            let gate = Arc::new(CondvarGate::new(false));
            let entered = Arc::new(CondvarGate::new(false));
            let items = (0..6_i64)
                .map(|i| {
                    Ok(Some(make_packet(
                        i * 10,
                        10,
                        vec![u8::try_from(i).expect("byte"); 32],
                    )))
                })
                .collect();
            let mut reader = ScriptedFormatReader::new(items);
            let read_calls = Arc::clone(&reader.read_calls);
            let byte_pos = Arc::clone(&reader.byte_pos);
            reader.gate_after = Some(1);
            reader.gate = Some(Arc::clone(&gate));
            reader.gate_entered = Some(Arc::clone(&entered));

            let params = AudioCodecParameters::new();
            let layout = PacketLayout {
                track_id: 0,
                params: &params,
                wav_block_align: None,
                byte_pos_handle: Some(byte_pos),
            };
            let mut packets =
                Packets::new(Box::new(reader), layout, ReaderControl::new(None)).expect("packets");

            let first = packets
                .read(PrepareWait::Wait)
                .expect("first packet must arrive while packet 2 is gated")
                .expect("first packet");
            assert_eq!(first.pts, Timestamp::ZERO);
            assert_eq!(packets.data(), &[0; 32]);
            assert_eq!(packets.byte_pos(), Some(32));
            assert!(used_credits(&packets) <= NATIVE_PARSER_MAX_PREPARED_PACKETS);

            wait_gate(&entered);
            assert_eq!(packets.input_state(), InputState::Busy);
            *gate.lock() = true;
            gate.notify_all();

            for i in 1..6_i64 {
                hang_tick!();
                let info = packets
                    .read(PrepareWait::Wait)
                    .expect("packet")
                    .expect("present");
                assert_eq!(info.pts, Timestamp::new(i * 10));
                assert_eq!(packets.data(), &[u8::try_from(i).expect("byte"); 32]);
                assert_eq!(
                    packets.byte_pos(),
                    Some(u64::try_from((i + 1) * 32).expect("byte pos"))
                );
                assert!(used_credits(&packets) <= NATIVE_PARSER_MAX_PREPARED_PACKETS);
            }
            assert!(packets.read(PrepareWait::Wait).expect("EOF").is_none());
            assert_eq!(read_calls.load(Ordering::Acquire), 7);

            let control2 = ReaderControl::new(None);
            let (mut ch_packets, requested, completed) = test_packets(&control2);
            let mut request_count = 0usize;
            for index in 0..13_i64 {
                hang_tick!();
                match ch_packets.read(PrepareWait::Poll) {
                    Err(error)
                        if error::pending_reason(&error)
                            == Some(PendingReason::NotReady(NotReadyCause::OperationPending)) =>
                    {
                        let (generation, credits, _) = next_read_gen(&requested);
                        request_count += 1;
                        for offset in 0..credits {
                            let pts = index + i64::try_from(offset).expect("offset");
                            send_read(
                                &completed,
                                generation,
                                Ok(Some(make_packet(pts, 1, vec![1; 16]))),
                                None,
                            );
                        }
                        let info = ch_packets
                            .read(PrepareWait::Poll)
                            .expect("batched")
                            .expect("info");
                        assert_eq!(info.pts, Timestamp::new(index));
                    }
                    Ok(Some(info)) => assert_eq!(info.pts, Timestamp::new(index)),
                    other => panic!("unexpected outcome at {index}: {other:?}"),
                }
            }
            assert!(matches!(requested.try_recv(), Ok(Request::Read { .. })));
            request_count += 1;
            assert_eq!(
                request_count, 5,
                "13 packets amortize to 1+3+3+3+refill requests"
            );
        }

        #[kithara::test(native)]
        #[kithara::hang_watchdog]
        fn encoded_byte_target_admits_one_crossing_and_halts_over_target_read_ahead() {
            let params = AudioCodecParameters::new();

            // Case A: single oversized packet > 64 KiB crosses target, halts read-ahead until dropped.
            let large_items = vec![
                Ok(Some(make_packet(0, 10, vec![0xaa; 100 * 1024]))),
                Ok(Some(make_packet(10, 10, vec![0xbb; 100 * 1024]))),
            ];
            let large_reader = ScriptedFormatReader::new(large_items);
            let read_calls = Arc::clone(&large_reader.read_calls);
            let layout = PacketLayout {
                track_id: 0,
                params: &params,
                wav_block_align: None,
                byte_pos_handle: None,
            };
            let mut packets =
                Packets::new(Box::new(large_reader), layout, ReaderControl::new(None))
                    .expect("large");

            let pkt0 = packets
                .read(PrepareWait::Wait)
                .expect("oversized pkt0")
                .expect("pkt0");
            assert_eq!(pkt0.pts, Timestamp::ZERO);
            assert_eq!(packets.data().len(), 100 * 1024);
            assert_eq!(retained_bytes(&packets), 100 * 1024);
            while packets.input_state() == InputState::Busy {
                hang_tick!();
                drain_replies(&mut packets, true).expect("drain large stop");
                thread::yield_runnable();
            }
            assert_eq!(packets.input_state(), InputState::Idle);
            assert_eq!(used_credits(&packets), 1);
            assert_eq!(
                read_calls.load(Ordering::Acquire),
                1,
                "oversized admitted crossing must halt further read-ahead until consumed"
            );

            let pkt1 = packets
                .read(PrepareWait::Wait)
                .expect("oversized pkt1")
                .expect("pkt1");
            assert_eq!(pkt1.pts, Timestamp::new(10));
            assert_eq!(packets.data().len(), 100 * 1024);
            assert!(packets.read(PrepareWait::Wait).expect("EOF").is_none());
            assert_eq!(read_calls.load(Ordering::Acquire), 3);

            // Case B: variable packets (20K + 20K + 30K = 70K > 64K) halt after crossing until < 64K.
            let var_items = vec![
                Ok(Some(make_packet(0, 1, vec![1; 20 * 1024]))),
                Ok(Some(make_packet(1, 1, vec![2; 20 * 1024]))),
                Ok(Some(make_packet(2, 1, vec![3; 30 * 1024]))),
                Ok(Some(make_packet(3, 1, vec![4; 10 * 1024]))),
            ];
            let var_reader = ScriptedFormatReader::new(var_items);
            let var_calls = Arc::clone(&var_reader.read_calls);
            let var_layout = PacketLayout {
                track_id: 0,
                params: &params,
                wav_block_align: None,
                byte_pos_handle: None,
            };
            let mut var_packets =
                Packets::new(Box::new(var_reader), var_layout, ReaderControl::new(None))
                    .expect("var");

            assert!(var_packets.read(PrepareWait::Wait).expect("v0").is_some());
            while var_packets.input_state() == InputState::Busy {
                hang_tick!();
                drain_replies(&mut var_packets, true).expect("drain var stop");
                thread::yield_runnable();
            }
            assert_eq!(var_calls.load(Ordering::Acquire), 3);
            assert_eq!(retained_bytes(&var_packets), 70 * 1024);
            assert!(var_packets.read(PrepareWait::Wait).expect("v1").is_some());
            assert_eq!(retained_bytes(&var_packets), 50 * 1024);
            assert_eq!(var_calls.load(Ordering::Acquire), 3);
            assert!(var_packets.read(PrepareWait::Wait).expect("v2").is_some());
            assert!(var_packets.read(PrepareWait::Wait).expect("v3").is_some());
            assert!(
                var_packets
                    .read(PrepareWait::Wait)
                    .expect("v_eof")
                    .is_none()
            );
        }

        struct SlowDropReader {
            released: Arc<AtomicBool>,
            format: FormatInfo,
            media: MediaInfo,
            metadata: MetadataLog,
        }

        impl Drop for SlowDropReader {
            fn drop(&mut self) {
                for _ in 0..4_000_000 {
                    std::hint::spin_loop();
                }
                self.released.store(true, Ordering::Release);
            }
        }

        impl FormatReader for SlowDropReader {
            fn format_info(&self) -> &FormatInfo {
                &self.format
            }

            fn media_info(&self) -> &MediaInfo {
                &self.media
            }

            fn metadata(&mut self) -> Metadata<'_> {
                self.metadata.metadata()
            }

            fn seek(&mut self, _mode: SeekMode, _to: SeekTo) -> Result<SeekedTo> {
                Err(Error::Unsupported("stub seek"))
            }

            fn tracks(&self) -> &[Track] {
                &[]
            }

            fn next_packet(&mut self) -> Result<Option<Packet>> {
                Ok(None)
            }

            fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
            where
                Self: 's,
            {
                MediaSourceStream::new(
                    Box::new(io::Cursor::new(Vec::<u8>::new())),
                    MediaSourceStreamOptions::default(),
                )
            }
        }

        #[kithara::test(native)]
        #[kithara::hang_watchdog]
        fn parser_drop_releases_the_reader_before_it_returns() {
            let released = Arc::new(AtomicBool::new(false));
            let reader = SlowDropReader {
                released: Arc::clone(&released),
                format: FormatInfo {
                    format: FORMAT_ID_MP3,
                    short_name: "mp3",
                    long_name: "MPEG Audio Layer 3",
                },
                media: MediaInfo::default(),
                metadata: MetadataLog::default(),
            };
            let mut params = AudioCodecParameters::new();
            params.for_codec(CODEC_ID_MP3);
            let layout = PacketLayout {
                track_id: 0,
                params: &params,
                wav_block_align: None,
                byte_pos_handle: None,
            };
            let control = ReaderControl::new(None);
            let restore = Arc::new(AtomicBool::new(true));
            control.track_parser_restore(restore);
            let packets = Packets::new(Box::new(reader), layout, control).expect("parser starts");
            drop(packets);
            assert!(released.load(Ordering::Acquire));
        }

        struct GatedReader {
            entered: Arc<CondvarGate<bool>>,
            release: Arc<CondvarGate<bool>>,
            dropped: Arc<CondvarGate<bool>>,
            format: FormatInfo,
            media: MediaInfo,
            metadata: MetadataLog,
        }

        impl Drop for GatedReader {
            fn drop(&mut self) {
                *self.dropped.lock() = true;
                self.dropped.notify_all();
            }
        }

        impl FormatReader for GatedReader {
            fn format_info(&self) -> &FormatInfo {
                &self.format
            }

            fn media_info(&self) -> &MediaInfo {
                &self.media
            }

            fn metadata(&mut self) -> Metadata<'_> {
                self.metadata.metadata()
            }

            fn seek(&mut self, _mode: SeekMode, _to: SeekTo) -> Result<SeekedTo> {
                Err(Error::Unsupported("stub seek"))
            }

            fn tracks(&self) -> &[Track] {
                &[]
            }

            fn next_packet(&mut self) -> Result<Option<Packet>> {
                *self.entered.lock() = true;
                self.entered.notify_all();
                let mut release = self.release.lock();
                while !*release {
                    release = self.release.wait(release);
                }
                drop(release);
                Ok(None)
            }

            fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
            where
                Self: 's,
            {
                MediaSourceStream::new(
                    Box::new(io::Cursor::new(Vec::<u8>::new())),
                    MediaSourceStreamOptions::default(),
                )
            }
        }

        #[kithara::test(native)]
        #[kithara::hang_watchdog]
        fn parser_drop_detaches_when_the_origin_is_already_committed() {
            let entered = Arc::new(CondvarGate::new(false));
            let release = Arc::new(CondvarGate::new(false));
            let dropped = Arc::new(CondvarGate::new(false));
            let reader = GatedReader {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                dropped: Arc::clone(&dropped),
                format: FormatInfo {
                    format: FORMAT_ID_MP3,
                    short_name: "mp3",
                    long_name: "MPEG Audio Layer 3",
                },
                media: MediaInfo::default(),
                metadata: MetadataLog::default(),
            };
            let mut params = AudioCodecParameters::new();
            params.for_codec(CODEC_ID_MP3);
            let layout = PacketLayout {
                track_id: 0,
                params: &params,
                wav_block_align: None,
                byte_pos_handle: None,
            };
            let control = ReaderControl::new(None);
            let committed = Arc::new(AtomicBool::new(true));
            control.track_parser_restore(Arc::clone(&committed));
            let mut packets = Packets::new(Box::new(reader), layout, control).expect("parser");
            committed.store(false, Ordering::Release);
            let _ = packets.read(PrepareWait::Poll);
            wait_gate(&entered);
            drop(packets);
            assert!(!*dropped.lock());
            *release.lock() = true;
            release.notify_all();
            wait_gate(&dropped);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod linux_tests {
        use std::io::Cursor;

        use kithara_platform::thread::{self, ThreadClass};
        use symphonia_core::{
            codecs::audio::well_known::CODEC_ID_MP3,
            formats::{
                FormatInfo, FormatReader, MediaInfo, SeekMode, SeekTo, SeekedTo, Track,
                well_known::FORMAT_ID_MP3,
            },
            io::{MediaSourceStream, MediaSourceStreamOptions},
            meta::{Metadata, MetadataLog},
        };

        use super::*;

        struct NiceProbeReader {
            format: FormatInfo,
            media: MediaInfo,
            metadata: MetadataLog,
            reported: Option<mpsc::Sender<i32>>,
        }

        fn current_nice() -> i32 {
            let stat =
                std::fs::read_to_string("/proc/thread-self/stat").expect("readable thread stat");
            let (_, fields) = stat.rsplit_once(')').expect("stat command name");
            fields
                .split_whitespace()
                .nth(16)
                .and_then(|value| value.parse::<i32>().ok())
                .expect("stat nice field")
        }

        impl FormatReader for NiceProbeReader {
            fn format_info(&self) -> &FormatInfo {
                &self.format
            }

            fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
            where
                Self: 's,
            {
                MediaSourceStream::new(
                    Box::new(Cursor::new(Vec::<u8>::new())),
                    MediaSourceStreamOptions::default(),
                )
            }

            fn media_info(&self) -> &MediaInfo {
                &self.media
            }

            fn metadata(&mut self) -> Metadata<'_> {
                self.metadata.metadata()
            }

            fn next_packet(&mut self) -> Result<Option<Packet>> {
                if let Some(reported) = self.reported.take() {
                    reported
                        .send(current_nice())
                        .expect("receiver waits for parser nice");
                }
                Ok(None)
            }

            fn seek(&mut self, _mode: SeekMode, _to: SeekTo) -> Result<SeekedTo> {
                Err(Error::Unsupported("stub seek"))
            }

            fn tracks(&self) -> &[Track] {
                &[]
            }
        }

        #[kithara::test(native)]
        fn native_parser_thread_claims_audio_feed_class() {
            let (tx, rx) = mpsc::channel();
            let reader = NiceProbeReader {
                format: FormatInfo {
                    format: FORMAT_ID_MP3,
                    short_name: "mp3",
                    long_name: "MPEG Audio Layer 3",
                },
                media: MediaInfo::default(),
                metadata: MetadataLog::default(),
                reported: Some(tx),
            };
            let mut params = AudioCodecParameters::new();
            params.for_codec(CODEC_ID_MP3);
            let layout = PacketLayout {
                track_id: 0,
                params: &params,
                wav_block_align: None,
                byte_pos_handle: None,
            };
            let mut packets = Packets::new(Box::new(reader), layout, ReaderControl::new(None))
                .expect("native parser starts");

            assert!(packets.read(PrepareWait::Wait).expect("EOF").is_none());
            let actual = rx.recv().expect("parser thread reported nice value");
            let expected = thread::spawn(|| {
                drop(thread::set_current_class(ThreadClass::AudioFeed));
                current_nice()
            })
            .join()
            .expect("probe thread joins");
            assert_eq!(actual, expected);
        }
    }
}
