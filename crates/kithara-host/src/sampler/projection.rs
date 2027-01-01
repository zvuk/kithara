use kithara_sampler::{Projected, RenderReport, SamplerRender, SlotId, VoiceId};
use kithara_signal::{OutputContext, SessionFrame};
use triple_buffer::Input;

use super::deck::SamplerFailures;
use crate::{
    EventBatch, EventSink, MusicalEvent, OccurrenceId, ReleaseScope, ScheduledEvent,
    consts::{CYCLE_DESTINATION_EVENTS, CYCLE_DESTINATION_RELEASES, MIDI_MAX},
};

struct Gate {
    id: OccurrenceId,
    voice: VoiceId,
}

pub(super) struct Projection {
    events: Vec<ScheduledEvent>,
    fences: Vec<ReleaseScope>,
    gates: Vec<Gate>,
    commands: Vec<Projected>,
    failures: SamplerFailures,
}

impl EventSink<MusicalEvent> for Projection {
    fn handle_batch(&mut self, batch: EventBatch<'_>) {
        self.release_revisions(batch.releases);
        self.events.extend_from_slice(batch.scheduled);
    }

    fn release_revisions(&mut self, releases: &[ReleaseScope]) {
        self.fences.extend_from_slice(releases);
    }
}

impl Projection {
    pub(super) fn new(voices: usize) -> Self {
        Self {
            events: Vec::with_capacity(CYCLE_DESTINATION_EVENTS),
            fences: Vec::with_capacity(CYCLE_DESTINATION_RELEASES),
            gates: Vec::with_capacity(voices + CYCLE_DESTINATION_EVENTS),
            commands: Vec::with_capacity(voices + 2 * CYCLE_DESTINATION_EVENTS),
            failures: SamplerFailures::default(),
        }
    }

    pub(super) fn reset(&mut self) {
        self.events.clear();
        self.fences.clear();
    }

    pub(super) fn clear_gates(&mut self) {
        self.gates.clear();
    }

    pub(super) fn observe(&mut self, report: RenderReport, publish: &mut Input<SamplerFailures>) {
        if let Some((index, reason)) = report.last_failure().copied() {
            self.failures.count = self
                .failures
                .count
                .saturating_add(u64::from(report.refusals()));
            self.failures.last = Some((self.events[index].id, reason));
            publish.write(self.failures);
        }
    }

    pub(super) fn range(
        &mut self,
        render: &mut SamplerRender,
        output: &OutputContext,
    ) -> &[Projected] {
        self.commands.clear();
        self.gates.retain(|gate| render.is_sounding(gate.voice));
        let frames = output.output_frames();
        let mut group = 0;
        for (index, event) in self.events.iter().enumerate() {
            if !frames.contains(&event.target_frame) || event.epoch != output.session_epoch() {
                continue;
            }
            if !same_group(self.events[group], *event) {
                group = index;
            }
            let MusicalEvent::NoteOn { note, velocity, .. } = event.event else {
                continue;
            };
            let gain = f32::from(velocity) / f32::from(MIDI_MAX);
            let at = offset(event.target_frame, frames.start);
            if let Some(attack) = render.attack(at, group, SlotId(usize::from(note)), gain) {
                self.commands.push(attack);
                if event.is_gated {
                    self.gates.push(Gate {
                        id: event.id,
                        voice: attack.voice(),
                    });
                }
            }
        }
        self.releases(output);
        self.commands.sort_unstable_by_key(Projected::order);
        &self.commands
    }

    fn releases(&mut self, output: &OutputContext) {
        let frames = output.output_frames();
        self.gates.retain(|gate| {
            let fence = self.fences.iter().find(|fence| {
                fence.cycle == gate.id.cycle
                    && fence.revision == gate.id.revision
                    && fence.generation == gate.id.generation
                    && fence.frame < frames.end
            });
            let note = self.events.iter().find(|event| {
                frames.contains(&event.target_frame)
                    && event.epoch == output.session_epoch()
                    && releases(event, gate.id)
            });
            let at = fence
                .map(|scope| scope.frame)
                .into_iter()
                .chain(note.map(|event| event.target_frame))
                .min();
            let Some(frame) = at else { return true };
            self.commands
                .push(Projected::release(offset(frame, frames.start), gate.voice));
            false
        });
    }
}

fn same_group(first: ScheduledEvent, next: ScheduledEvent) -> bool {
    first.target_frame == next.target_frame
        && first.id.cycle == next.id.cycle
        && first.id.revision == next.id.revision
}

fn releases(event: &ScheduledEvent, id: OccurrenceId) -> bool {
    matches!(event.event, MusicalEvent::NoteOff { .. })
        && event.id.cycle == id.cycle
        && event.id.revision == id.revision
        && event.id.generation == id.generation
        && event.pairing.ordinal == id.ordinal
        && event
            .id
            .iteration
            .checked_sub(u64::from(event.pairing.back))
            == Some(id.iteration)
}

fn offset(frame: SessionFrame, start: SessionFrame) -> usize {
    frame
        .frames_since(start)
        .and_then(|frames| usize::try_from(frames).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::{num::NonZeroU32, sync::Arc};

    use kithara_sampler::{BlockRange, Clip, Sampler, SamplerConfig, Start};
    use kithara_signal::{AudioSpec, FrameCount, PlanarBuffer, SessionEpoch};
    use kithara_test_utils::{bufpool::pools, kithara};

    use super::*;
    use crate::{CycleId, CycleRevision, NoteId, Pairing};

    fn event(cycle: u64, ordinal: u16, is_gated: bool) -> ScheduledEvent {
        ScheduledEvent {
            id: OccurrenceId {
                cycle: CycleId::new(cycle),
                revision: CycleRevision::first(),
                iteration: 0,
                ordinal,
                generation: 1,
            },
            epoch: SessionEpoch::new(1),
            target_frame: SessionFrame::new(1),
            dispatch_frame: SessionFrame::new(1),
            pairing: Pairing { ordinal, back: 0 },
            is_gated,
            event: MusicalEvent::NoteOn {
                note: 0,
                velocity: 127,
                id: NoteId::new(ordinal),
            },
        }
    }

    #[kithara::test]
    fn revision_release_preserves_live_one_shot_and_other_cycle_across_ranges() {
        let rate = NonZeroU32::new(48_000).expect("sample rate");
        let mut pcm =
            PlanarBuffer::new(&pools(), AudioSpec::mono(rate), FrameCount::new(32)).expect("PCM");
        pcm.channel_mut(0).expect("mono").fill(0.125);
        let clip = Clip::try_new(Arc::new(pcm)).expect("clip");
        let bank = Sampler::new(
            SamplerConfig::builder()
                .initial_slots(vec![Some(clip.into())])
                .build(),
        )
        .expect("bank");
        let (mut live, mut render) = bank.split_resident().expect("resident");
        live.trigger_next(Start::new(SlotId(0))).expect("live");
        let mut projection = Projection::new(render.voice_capacity());
        let attacks = [event(1, 0, true), event(1, 1, false), event(2, 0, true)];
        let fence = ReleaseScope {
            cycle: attacks[0].id.cycle,
            revision: CycleRevision::first(),
            generation: 1,
            epoch: attacks[0].epoch,
            frame: SessionFrame::new(4),
        };
        projection.handle_batch(EventBatch {
            scheduled: &attacks,
            releases: &[fence],
        });
        let mut samples = Vec::new();
        for (start, part) in [(0, BlockRange::First), (3, BlockRange::Remaining)] {
            let frame = SessionFrame::new(start);
            let output =
                OutputContext::new(frame..SessionFrame::new(start + 3), rate, fence.epoch, None)
                    .expect("span");
            let events = projection.range(&mut render, &output);
            let mut left = [0.0; 3];
            let mut right = left;
            render
                .render_projected(&output, &mut [&mut left, &mut right], events, part)
                .expect("stereo");
            samples.extend(left);
            if start == 0 {
                live.trigger_next(Start::new(SlotId(0)))
                    .expect("next block only");
            }
        }
        assert_eq!(samples, [0.125, 0.5, 0.5, 0.5, 0.375, 0.375]);
        assert_eq!(live.receipts().count(), 1);
    }
}
