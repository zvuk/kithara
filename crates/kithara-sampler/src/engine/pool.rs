use kithara_dsp::interp;

use crate::{Command, DfdSlice, consts, voice::StepOutcome};

type Frame = [f32; consts::MAX_CHANNELS];

/// Retirement intake of one channel.
pub(crate) trait RetirementOps {
    fn drain(&mut self);
    fn collect(&mut self, commands: &mut [Command]);
    fn protect(&self, commands: &mut [Command]);
}

/// Resident DFD tails of one channel.
pub(crate) trait DfdPoolOps {
    fn attach(&mut self, state: &crate::engine::state::State, commands: &mut [Command]);
    fn admits(&self, commands: &[Command]) -> bool;
    fn retire_slot(&mut self, index: usize);

    fn read_tail(
        &mut self,
        index: Option<usize>,
        dfd: &DfdSlice,
        frame: usize,
        status: &mut StepOutcome,
    ) -> Option<Frame>;
}

#[cfg(feature = "dfd")]
mod inner {
    use kithara_platform::sync::mpsc;
    use kithara_render::{LaneId, PcmPacket};
    use kithara_signal::AudioChunk;
    use ringbuf::{
        HeapCons, HeapProd, HeapRb,
        traits::{Consumer, Observer, Producer, Split},
    };

    use super::{Command, DfdPoolOps, DfdSlice, Frame, RetirementOps, StepOutcome, consts};
    use crate::{DfdTail, engine::state::State};

    type Retired = (DfdTail, Option<PcmPacket>);

    pub(crate) struct RetirementRx {
        cons: HeapCons<Retired>,
        lanes: Vec<LaneId>,
        returns: mpsc::Sender<LaneId>,
        abandoned: mpsc::Receiver<LaneId>,
    }

    impl RetirementOps for RetirementRx {
        fn drain(&mut self) {
            while let Some((tail, _)) = self.cons.try_pop() {
                self.lanes.extend(tail.lane);
            }
        }

        fn collect(&mut self, commands: &mut [Command]) {
            self.lanes
                .extend(commands.iter_mut().filter_map(|command| match command {
                    Command::AttachTail { tail, .. } if tail.as_ref()?.lane.is_some() => {
                        let mut owned = tail.take()?;
                        owned.lane.take()
                    }
                    _ => None,
                }));
        }

        fn protect(&self, commands: &mut [Command]) {
            let tails = commands.iter_mut().filter_map(|command| match command {
                Command::AttachTail {
                    tail: Some(tail), ..
                } if tail.lane.is_some() => Some(tail),
                _ => None,
            });
            for tail in tails {
                tail.on_abandon.get_or_insert_with(|| self.returns.clone());
            }
        }
    }

    impl RetirementRx {
        pub(crate) fn take_lanes(&mut self) -> Vec<LaneId> {
            self.drain();
            self.lanes.extend(self.abandoned.try_iter());
            std::mem::take(&mut self.lanes)
        }
    }

    pub(crate) fn dfd_channel(streams: usize, commands: usize) -> (DfdPool, RetirementRx) {
        let (retire, cons) = HeapRb::new(streams.saturating_add(commands)).split();
        let (returns, abandoned) = mpsc::channel();
        let slots = (0..streams).map(|_| None).collect();
        (
            DfdPool { retire, slots },
            RetirementRx {
                cons,
                returns,
                abandoned,
                lanes: Vec::new(),
            },
        )
    }

    pub(crate) struct DfdPool {
        retire: HeapProd<Retired>,
        slots: Vec<Option<StreamSlot>>,
    }

    struct StreamSlot {
        tail: DfdTail,
        packet: Option<PcmPacket>,
        history: [Option<(usize, Frame)>; consts::DFD_HISTORY],
        failed: bool,
    }

    impl DfdPoolOps for DfdPool {
        fn admits(&self, commands: &[Command]) -> bool {
            let incoming = commands
                .iter()
                .filter(|cmd| matches!(cmd, Command::AttachTail { tail: Some(_), .. }))
                .count();
            self.slots.iter().flatten().count() + incoming <= self.retire.vacant_len()
        }

        fn attach(&mut self, state: &State, commands: &mut [Command]) {
            for command in commands {
                let Command::AttachTail { voice, tail } = command else {
                    continue;
                };
                if let Some(idx) = state.slot_index_of(*voice)
                    && let Some(dfd_idx) = state.voices[idx].and_then(|v| v.dfd)
                {
                    match tail.take() {
                        Some(t) => self.install(dfd_idx, t),
                        None => self.retire_slot(dfd_idx),
                    }
                }
            }
        }

        fn retire_slot(&mut self, index: usize) {
            if let Some(mut slot) = self.slots[index].take() {
                slot.tail.receiver.set_playing(false);
                self.retire
                    .try_push((slot.tail, slot.packet))
                    .expect("invariant: admission reserves one retirement per installed receiver");
            }
        }

        fn read_tail(
            &mut self,
            index: Option<usize>,
            dfd: &DfdSlice,
            frame: usize,
            status: &mut StepOutcome,
        ) -> Option<Frame> {
            let slot = index.and_then(|idx| self.slots[idx].as_mut());
            if let Some(slot) = slot {
                if let Some(pcm) = slot.read(dfd, dfd.source_start() + frame) {
                    return Some(pcm);
                }
                if slot.failed || slot.tail.receiver.is_closed() {
                    status.failures += 1;
                    return None;
                }
            }
            status.underruns += 1;
            None
        }
    }

    impl DfdPool {
        fn install(&mut self, index: usize, tail: DfdTail) {
            self.retire_slot(index);
            self.slots[index] = Some(StreamSlot {
                tail,
                packet: None,
                history: [None; consts::DFD_HISTORY],
                failed: false,
            });
        }
    }

    impl StreamSlot {
        fn read(&mut self, dfd: &DfdSlice, frame: usize) -> Option<Frame> {
            if let Some((_, pcm)) = self.history.iter().flatten().find(|(at, _)| *at == frame) {
                return Some(*pcm);
            }
            for _ in 0..consts::PACKETS_PER_TAP {
                if self.failed {
                    return None;
                }
                let receiver = &mut self.tail.receiver;
                if self.packet.is_none() {
                    self.packet = receiver.pop();
                }
                let PcmPacket::Chunk(chunk) = self.packet.as_ref()? else {
                    self.failed = true;
                    return None;
                };
                let Some((start, end)) = chunk_bounds(chunk, dfd, frame) else {
                    self.failed = true;
                    return None;
                };
                if frame < end {
                    return Some(copy_frame(chunk, frame - start));
                }
                for at in start.max(end.saturating_sub(self.history.len()))..end {
                    self.history[at % consts::DFD_HISTORY] =
                        Some((at, copy_frame(chunk, at - start)));
                }
                let old = self.packet.take()?;
                if let Err(packet) = receiver.recycle(old) {
                    self.packet = Some(packet);
                    self.failed = true;
                    return None;
                }
            }
            None
        }
    }

    fn copy_frame(chunk: &AudioChunk, frame: usize) -> Frame {
        let channels = usize::from(chunk.spec().channels());
        std::array::from_fn(|ch| chunk.samples[frame * channels + ch % channels])
    }

    fn chunk_bounds(chunk: &AudioChunk, dfd: &DfdSlice, frame: usize) -> Option<(usize, usize)> {
        let start = dfd.tail_offset(&chunk.meta)?;
        let frames = usize::try_from(chunk.meta.frames).ok()?;
        let end = start.checked_add(frames)?;
        (frames != 0
            && frames.checked_mul(dfd.channels()) == Some(chunk.samples.len())
            && start <= frame)
            .then_some((start, end))
    }
}

#[cfg(not(feature = "dfd"))]
mod inner {
    use super::{Command, DfdSlice, Frame, StepOutcome};

    pub(crate) struct RetirementRx;

    impl super::RetirementOps for RetirementRx {
        fn drain(&mut self) {}
        fn collect(&mut self, _: &mut [Command]) {}
        fn protect(&self, _: &mut [Command]) {}
    }

    pub(crate) const fn dfd_channel(_: usize, _: usize) -> (DfdPool, RetirementRx) {
        (DfdPool, RetirementRx)
    }

    pub(crate) struct DfdPool;

    impl super::DfdPoolOps for DfdPool {
        fn attach(&mut self, _: &crate::engine::state::State, _: &mut [Command]) {}

        fn admits(&self, _: &[Command]) -> bool {
            true
        }

        fn retire_slot(&mut self, _: usize) {}

        fn read_tail(
            &mut self,
            _: Option<usize>,
            _: &DfdSlice,
            _: usize,
            status: &mut StepOutcome,
        ) -> Option<Frame> {
            status.underruns += 1;
            None
        }
    }
}

pub(crate) use inner::{DfdPool, RetirementRx, dfd_channel};

impl DfdPool {
    pub(crate) fn interpolate(
        &mut self,
        slot: Option<usize>,
        dfd: &DfdSlice,
        ([prev, curr, next], fraction): ([usize; 3], f64),
        (channels, out, status): (usize, &mut Frame, &mut StepOutcome),
    ) {
        let mut sample = |frame| {
            if dfd.resident_sample(0, frame).is_some() {
                Some(std::array::from_fn(|ch| {
                    dfd.resident_sample(ch, frame).unwrap_or_default()
                }))
            } else {
                self.read_tail(slot, dfd, frame, status)
            }
        };
        if fraction == 0.0 {
            if let Some(pcm) = sample(curr) {
                *out = pcm;
            }
            return;
        }
        let Some(p) = sample(prev) else { return };
        let Some(c) = sample(curr) else { return };
        let Some(n) = sample(next) else { return };
        for (idx, dst) in out.iter_mut().take(channels).enumerate() {
            *dst = interp::quadratic([p[idx], c[idx], n[idx]], fraction);
        }
    }
}
