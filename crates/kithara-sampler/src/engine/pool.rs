use kithara_dsp::interp;

use crate::{DfdSlice, consts, voice::StepOutcome};

#[cfg(feature = "dfd")]
mod inner {
    use std::ops::Range;

    use kithara_render::PcmPacket;
    use ringbuf::{
        HeapCons, HeapProd, HeapRb,
        traits::{Consumer, Producer, Split},
    };

    use super::{StepOutcome, consts};
    use crate::{DfdTail, bank::RetiredDfd};

    pub(crate) struct RetirementRx {
        cons: HeapCons<RetiredDfd>,
        lanes: Vec<kithara_render::LaneId>,
    }

    impl RetirementRx {
        pub(crate) fn drain(&mut self) {
            while let Some(retired) = self.cons.try_pop() {
                if let Some(lane) = retired.lane {
                    self.lanes.push(lane);
                }
                drop((retired.packet, retired.overflow, retired.receiver));
            }
        }

        pub(crate) fn take_lanes(&mut self) -> Vec<kithara_render::LaneId> {
            self.drain();
            std::mem::take(&mut self.lanes)
        }
    }

    pub(crate) fn dfd_channel(dfd_streams: usize, commands: usize) -> (DfdPool, RetirementRx) {
        let ring_len = dfd_streams
            .saturating_mul(consts::RETIRE_MULTIPLIER)
            .saturating_add(commands)
            .saturating_add(consts::RETIRE_SLACK);
        let (retire, cons) = HeapRb::new(ring_len).split();
        let slots = (0..dfd_streams).map(|_| DfdStreamSlot::default()).collect();
        (
            DfdPool { slots, retire },
            RetirementRx {
                cons,
                lanes: Vec::new(),
            },
        )
    }

    pub(crate) struct DfdPool {
        slots: Vec<DfdStreamSlot>,
        retire: HeapProd<RetiredDfd>,
    }

    #[derive(Default)]
    struct DfdStreamSlot {
        tail: Option<DfdTail>,
        curr: Option<PcmPacket>,
        curr_range: Range<usize>,
        stream_cursor: usize,
        prev: [[f32; consts::MAX_CHANNELS]; consts::DFD_HISTORY],
        prev_start: Option<usize>,
        failed: bool,
        overflow: Option<PcmPacket>,
    }

    impl DfdPool {
        pub(crate) fn install(&mut self, index: usize, tail: DfdTail) {
            self.retire_slot(index);
            if let Some(slot) = self.slots.get_mut(index) {
                *slot = DfdStreamSlot {
                    stream_cursor: tail.start_frame,
                    tail: Some(tail),
                    ..DfdStreamSlot::default()
                };
            }
        }

        pub(crate) fn retire_slot(&mut self, index: usize) {
            let Some(slot) = self.slots.get_mut(index) else {
                return;
            };
            let Some(tail) = slot.tail.take() else { return };
            let mut receiver = tail.receiver;
            receiver.set_playing(false);
            let packet = slot.curr.take().and_then(|pkt| receiver.recycle(pkt).err());
            let overflow = slot
                .overflow
                .take()
                .and_then(|pkt| receiver.recycle(pkt).err());
            let _ = self.retire.try_push(RetiredDfd {
                receiver,
                packet,
                overflow,
                lane: tail.lane,
            });
            *slot = DfdStreamSlot::default();
        }

        pub(super) fn read_tail(
            &mut self,
            slot_idx: Option<usize>,
            source_start: usize,
            (frame, chs): (usize, usize),
            dest: (&mut [f32; consts::MAX_CHANNELS], Option<&mut StepOutcome>),
        ) -> bool {
            let Some(slot) = slot_idx.and_then(|idx| self.slots.get_mut(idx)) else {
                if let Some(outcome) = dest.1 {
                    outcome.underruns += 1;
                }
                return false;
            };
            slot.read(source_start.saturating_add(frame), chs, dest)
        }
    }

    impl DfdStreamSlot {
        fn read(
            &mut self,
            frame: usize,
            chs: usize,
            (out, outcome): (&mut [f32; consts::MAX_CHANNELS], Option<&mut StepOutcome>),
        ) -> bool {
            while !self.copy_frame(frame, chs, out) {
                let ready = !self.failed
                    && (self.curr.is_none() || frame >= self.curr_range.end)
                    && self.tail.as_ref().and_then(|t| t.receiver.peek()).is_some();
                if !ready {
                    if let Some(o) = outcome {
                        if self.failed {
                            o.failures += 1;
                        } else {
                            o.underruns += 1;
                        }
                    }
                    return false;
                }
                self.pop_next();
            }
            true
        }

        fn copy_frame(
            &self,
            frame: usize,
            chs: usize,
            out: &mut [f32; consts::MAX_CHANNELS],
        ) -> bool {
            if let Some(s) = self.prev_start
                && (s..s + consts::DFD_HISTORY).contains(&frame)
            {
                *out = self.prev[frame - s];
                return true;
            }
            let Some(PcmPacket::Chunk(chunk)) = self
                .curr
                .as_ref()
                .filter(|_| self.curr_range.contains(&frame))
            else {
                return false;
            };
            copy_chunk(chunk, frame - self.curr_range.start, chs, out);
            true
        }

        fn pop_next(&mut self) {
            let Some(tail) = self.tail.as_mut() else {
                return;
            };
            if let Some(old) = self.curr.take() {
                if let PcmPacket::Chunk(ref chunk) = old {
                    self.save_history(chunk);
                }
                if let Err(returned) = tail.receiver.recycle(old) {
                    self.overflow = Some(returned);
                }
            }
            match tail.receiver.pop() {
                Some(PcmPacket::Chunk(chunk)) => {
                    let abs = usize::try_from(chunk.meta.frame_offset).ok();
                    let start = abs
                        .filter(|&a| a > 0 || self.stream_cursor == 0)
                        .unwrap_or(self.stream_cursor);
                    self.curr_range = start..start + chunk.frames();
                    self.stream_cursor = self.curr_range.end;
                    self.curr = Some(PcmPacket::Chunk(chunk));
                }
                Some(PcmPacket::Failed { .. }) => self.failed = true,
                None => {}
            }
        }

        fn save_history(&mut self, chunk: &kithara_signal::AudioChunk) {
            let frames = chunk.frames();
            if frames >= consts::DFD_HISTORY {
                for (h, dst) in self.prev.iter_mut().enumerate() {
                    let at = frames - consts::DFD_HISTORY + h;
                    copy_chunk(chunk, at, consts::MAX_CHANNELS, dst);
                }
                self.prev_start = Some(self.curr_range.end - consts::DFD_HISTORY);
            } else if frames == 1 {
                self.prev[0] = self.prev[1];
                copy_chunk(chunk, 0, consts::MAX_CHANNELS, &mut self.prev[1]);
                self.prev_start = self.curr_range.end.checked_sub(consts::DFD_HISTORY);
            }
        }
    }

    fn copy_chunk(
        chunk: &kithara_signal::AudioChunk,
        frame: usize,
        out_channels: usize,
        out: &mut [f32; consts::MAX_CHANNELS],
    ) {
        let chs = usize::from(chunk.spec().channels()).max(1);
        for (ch, dst) in out.iter_mut().enumerate().take(out_channels) {
            *dst = chunk
                .samples
                .get(frame * chs + (ch % chs))
                .copied()
                .unwrap_or(0.0);
        }
    }
}

#[cfg(not(feature = "dfd"))]
mod inner {
    use super::{StepOutcome, consts};

    pub(crate) struct RetirementRx;

    impl RetirementRx {
        pub(crate) const fn drain(&mut self) {}
    }

    pub(crate) const fn dfd_channel(_: usize, _: usize) -> (DfdPool, RetirementRx) {
        (DfdPool, RetirementRx)
    }

    pub(crate) struct DfdPool;

    impl DfdPool {
        pub(crate) const fn retire_slot(&mut self, _: usize) {}

        pub(super) fn read_tail(
            &mut self,
            _: Option<usize>,
            _: usize,
            _: (usize, usize),
            dest: (&mut [f32; consts::MAX_CHANNELS], Option<&mut StepOutcome>),
        ) -> bool {
            if let Some(o) = dest.1 {
                o.underruns += 1;
            }
            false
        }
    }
}

pub(crate) use inner::{DfdPool, RetirementRx, dfd_channel};

impl DfdPool {
    pub(crate) fn interpolate(
        &mut self,
        slot_idx: Option<usize>,
        dfd: &DfdSlice,
        ([t_prev, t_curr, t_next], fraction): ([usize; 3], f64),
        (out_channels, out, outcome): (usize, &mut [f32; consts::MAX_CHANNELS], &mut StepOutcome),
    ) {
        let Some(c) = self.sample(slot_idx, dfd, (t_curr, out_channels), Some(outcome)) else {
            return;
        };
        if fraction == 0.0 {
            *out = c;
            return;
        }
        let p = self
            .sample(slot_idx, dfd, (t_prev, out_channels), None)
            .unwrap_or(c);
        let Some(n) = self.sample(slot_idx, dfd, (t_next, out_channels), Some(outcome)) else {
            return;
        };
        for ch in 0..out_channels {
            out[ch] = interp::quadratic([p[ch], c[ch], n[ch]], fraction);
        }
    }

    fn sample(
        &mut self,
        slot_idx: Option<usize>,
        dfd: &DfdSlice,
        (frame, out_channels): (usize, usize),
        outcome: Option<&mut StepOutcome>,
    ) -> Option<[f32; consts::MAX_CHANNELS]> {
        let mut out = [0.0_f32; consts::MAX_CHANNELS];
        if dfd.resident_sample(0, frame).is_some() {
            for (ch, dst) in out.iter_mut().enumerate().take(out_channels) {
                *dst = dfd.resident_sample(ch, frame).unwrap_or(0.0);
            }
            return Some(out);
        }
        let start = dfd.source_start();
        self.read_tail(slot_idx, start, (frame, out_channels), (&mut out, outcome))
            .then_some(out)
    }
}
