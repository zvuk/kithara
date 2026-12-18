use std::mem;

use kithara::{
    host::Tap,
    output::{LiveOutput, OutputGroup},
    play::{PlayError, SessionError},
    signal::AudioSpec,
};
use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Observer, Producer, Split},
};

use crate::pools::AppHost;

const RING_CAP: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MasterSlot {
    Recording = 0,
    Broadcast = 1,
}

type SlotCmd = (MasterSlot, Option<Box<dyn LiveOutput>>);

pub(crate) struct MasterOutputs {
    slots: [Option<Box<dyn LiveOutput>>; 2],
    last_spec: Option<AudioSpec>,
    commands: HeapCons<SlotCmd>,
    retired: HeapProd<Box<dyn LiveOutput>>,
}

impl MasterOutputs {
    fn drain_commands(&mut self) {
        while self.retired.vacant_len() > 0 {
            let Some((slot, mut next)) = self.commands.try_pop() else {
                break;
            };
            if let (Some(out), Some(spec)) = (next.as_mut(), self.last_spec) {
                out.reconfigure(spec);
            }
            if let Some(old) = mem::replace(&mut self.slots[slot as usize], next) {
                let _ = self.retired.try_push(old);
            }
        }
    }
}

impl LiveOutput for MasterOutputs {
    fn reconfigure(&mut self, spec: AudioSpec) {
        self.last_spec = Some(spec);
        self.drain_commands();
        for o in self.slots.iter_mut().flatten() {
            o.reconfigure(spec);
        }
    }

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        self.drain_commands();
        for o in self.slots.iter_mut().flatten() {
            o.write_stereo(frames, left, right);
        }
    }
}

pub(crate) struct MasterOutputsHandle {
    channel: Option<(HeapProd<SlotCmd>, HeapCons<Box<dyn LiveOutput>>)>,
    pending_clears: [bool; 2],
}

impl MasterOutputsHandle {
    pub(crate) fn new() -> Self {
        Self {
            channel: None,
            pending_clears: [false; 2],
        }
    }

    pub(crate) fn set_slot(
        &mut self,
        host: &AppHost,
        slot: MasterSlot,
        output: Option<Box<dyn LiveOutput>>,
    ) -> Result<(), PlayError> {
        if output.is_some() && self.channel.is_none() {
            let ((ct, cr), (rt, rr)) =
                (HeapRb::new(RING_CAP).split(), HeapRb::new(RING_CAP).split());
            let mut group = OutputGroup::new();
            group.push(MasterOutputs {
                slots: [None, None],
                last_spec: None,
                commands: cr,
                retired: rt,
            });
            host.attach_outputs(Tap::Master, group)?;
            self.channel = Some((ct, rr));
        }
        self.drain_retired();
        if let Some((tx, _)) = self.channel.as_mut() {
            tx.try_push((slot, output))
                .map_err(|_| PlayError::Session(SessionError::TapActive))?;
            self.pending_clears[slot as usize] = false;
        }
        Ok(())
    }

    pub(crate) fn clear_slot(&mut self, slot: MasterSlot) {
        self.drain_retired();
        if let Some((tx, _)) = self.channel.as_mut() {
            self.pending_clears[slot as usize] = tx.try_push((slot, None)).is_err();
        }
    }

    pub(crate) fn drain_retired(&mut self) {
        let Some((tx, rx)) = self.channel.as_mut() else {
            return;
        };
        while rx.try_pop().is_some() {}
        for slot in [MasterSlot::Recording, MasterSlot::Broadcast] {
            if self.pending_clears[slot as usize] && tx.try_push((slot, None)).is_ok() {
                self.pending_clears[slot as usize] = false;
            }
        }
    }

    pub(crate) fn detach(&mut self, host: &AppHost) {
        self.clear_slot(MasterSlot::Recording);
        self.clear_slot(MasterSlot::Broadcast);
        let _ = host.detach_outputs(Tap::Master);
        self.drain_retired();
        (self.channel, self.pending_clears) = (None, [false; 2]);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU32,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use kithara::{platform::sync::Arc, signal::ChannelLayout};
    use kithara_test_utils::kithara;

    use super::*;

    struct Probe(Arc<AtomicUsize>, Arc<AtomicBool>);
    impl LiveOutput for Probe {
        fn reconfigure(&mut self, _: AudioSpec) {}
        fn write_stereo(&mut self, _: usize, _: &[f32], _: &[f32]) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    impl Drop for Probe {
        fn drop(&mut self) {
            self.1.store(true, Ordering::Release);
        }
    }

    #[kithara::test(native)]
    fn recording_and_broadcast_slots_coexist_without_drops_or_rt_drops() {
        let spec = AudioSpec::new(
            ChannelLayout::Stereo,
            NonZeroU32::new(48_000).expect("rate"),
        );
        for (keep, other) in [
            (MasterSlot::Recording, MasterSlot::Broadcast),
            (MasterSlot::Broadcast, MasterSlot::Recording),
        ] {
            let ((mut tx, cr), (rt, mut rx)) =
                (HeapRb::new(RING_CAP).split(), HeapRb::new(RING_CAP).split());
            let mut out = MasterOutputs {
                slots: [None, None],
                last_spec: None,
                commands: cr,
                retired: rt,
            };
            out.reconfigure(spec);
            let (kb, pb, pd) = (
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
            let kept: Box<dyn LiveOutput> =
                Box::new(Probe(Arc::clone(&kb), Arc::new(AtomicBool::new(false))));
            let peer: Box<dyn LiveOutput> = Box::new(Probe(Arc::clone(&pb), Arc::clone(&pd)));
            for (cmd, n) in [
                ((keep, Some(kept)), 3),
                ((other, Some(peer)), 4),
                ((other, None), 5),
            ] {
                assert!(tx.try_push(cmd).is_ok());
                for _ in 0..n {
                    out.write_stereo(2, &[0.1, 0.2], &[-0.1, -0.2]);
                }
            }
            assert_eq!(
                (kb.load(Ordering::Relaxed), pb.load(Ordering::Relaxed)),
                (12, 4)
            );
            assert!(!pd.load(Ordering::Acquire));
            drop(rx.try_pop().expect("retired off-RT"));
            assert!(pd.load(Ordering::Acquire) && rx.try_pop().is_none());
        }
    }
}
