use std::mem;

use kithara::{
    host::Tap,
    output::{LiveOutput, OutputGroup},
    play::PlayError,
    signal::AudioSpec,
};
use ringbuf::{
    HeapCons, HeapProd, HeapRb,
    traits::{Consumer, Producer, Split},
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
        while let Some((slot, mut next)) = self.commands.try_pop() {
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
        for out in self.slots.iter_mut().flatten() {
            out.reconfigure(spec);
        }
    }

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        self.drain_commands();
        for out in self.slots.iter_mut().flatten() {
            out.write_stereo(frames, left, right);
        }
    }
}

pub(crate) struct MasterOutputsHandle {
    channel: Option<(HeapProd<SlotCmd>, HeapCons<Box<dyn LiveOutput>>)>,
}

impl MasterOutputsHandle {
    pub(crate) fn new() -> Self {
        Self { channel: None }
    }

    pub(crate) fn set_slot(
        &mut self,
        host: &AppHost,
        slot: MasterSlot,
        output: Option<Box<dyn LiveOutput>>,
    ) -> Result<(), PlayError> {
        if output.is_some() && self.channel.is_none() {
            let (outputs, tx, rx) = open_pair();
            let mut group = OutputGroup::new();
            group.push(outputs);
            host.attach_outputs(Tap::Master, group)?;
            self.channel = Some((tx, rx));
        }
        self.drain_retired();
        if let Some((tx, _)) = self.channel.as_mut() {
            let _ = tx.try_push((slot, output));
        }
        Ok(())
    }

    pub(crate) fn clear_slot(&mut self, slot: MasterSlot) {
        self.drain_retired();
        if let Some((tx, _)) = self.channel.as_mut() {
            let _ = tx.try_push((slot, None));
        }
    }

    pub(crate) fn drain_retired(&mut self) {
        if let Some((_, rx)) = self.channel.as_mut() {
            while rx.try_pop().is_some() {}
        }
    }

    pub(crate) fn detach(&mut self, host: &AppHost) {
        self.clear_slot(MasterSlot::Recording);
        self.clear_slot(MasterSlot::Broadcast);
        let _ = host.detach_outputs(Tap::Master);
        self.drain_retired();
        self.channel = None;
    }
}

fn open_pair() -> (
    MasterOutputs,
    HeapProd<SlotCmd>,
    HeapCons<Box<dyn LiveOutput>>,
) {
    let (cmd_tx, cmd_rx) = HeapRb::new(RING_CAP).split();
    let (ret_tx, ret_rx) = HeapRb::new(RING_CAP).split();
    let outputs = MasterOutputs {
        slots: [None, None],
        last_spec: None,
        commands: cmd_rx,
        retired: ret_tx,
    };
    (outputs, cmd_tx, ret_rx)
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
        fn reconfigure(&mut self, _spec: AudioSpec) {}
        fn write_stereo(&mut self, _frames: usize, _left: &[f32], _right: &[f32]) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.1.store(true, Ordering::Release);
        }
    }

    fn probe() -> (Box<dyn LiveOutput>, Arc<AtomicUsize>, Arc<AtomicBool>) {
        let (b, d) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        (Box::new(Probe(Arc::clone(&b), Arc::clone(&d))), b, d)
    }

    fn check(keep: MasterSlot, other: MasterSlot) {
        let (mut outputs, mut tx, mut rx) = open_pair();
        outputs.reconfigure(AudioSpec::new(
            ChannelLayout::Stereo,
            NonZeroU32::new(48_000).expect("rate"),
        ));
        let (kept, kb, _) = probe();
        let _ = tx.try_push((keep, Some(kept)));
        for _ in 0..3 {
            outputs.write_stereo(2, &[0.1, 0.2], &[-0.1, -0.2]);
        }
        let (peer, pb, pd) = probe();
        let _ = tx.try_push((other, Some(peer)));
        for _ in 0..4 {
            outputs.write_stereo(2, &[0.1, 0.2], &[-0.1, -0.2]);
        }
        assert_eq!(
            (kb.load(Ordering::Relaxed), pb.load(Ordering::Relaxed)),
            (7, 4)
        );
        let _ = tx.try_push((other, None));
        for _ in 0..5 {
            outputs.write_stereo(2, &[0.1, 0.2], &[-0.1, -0.2]);
        }
        assert_eq!(
            (kb.load(Ordering::Relaxed), pb.load(Ordering::Relaxed)),
            (12, 4)
        );
        assert!(!pd.load(Ordering::Acquire));
        drop(rx.try_pop().expect("retired off-RT"));
        assert!(pd.load(Ordering::Acquire) && rx.try_pop().is_none());
    }

    #[kithara::test(native)]
    fn recording_and_broadcast_slots_coexist_without_drops_or_rt_drops() {
        check(MasterSlot::Recording, MasterSlot::Broadcast);
        check(MasterSlot::Broadcast, MasterSlot::Recording);
    }
}
