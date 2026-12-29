use std::num::NonZeroU32;

use kithara::signal::FrameCount;
use kithara_test_utils::pcm_oracle::{ContinuityOracle, OracleProfile};
use num_traits::AsPrimitive;

pub(super) type Frame = [f32; 2];

pub(super) const RAMP_SECONDS: f32 = 0.004;
pub(super) const OLD: Frame = [0.5, 0.0];
pub(super) const ENTRIES: [Frame; 3] = [[0.125, 0.5], [-0.5, 0.25], [-0.25, -0.5]];
pub(super) const HEADS: [Frame; 3] = [[0.25, 0.5], [0.5, -0.375], [0.375, 0.125]];
const EXACT: f32 = 1e-4;
const EDGE: usize = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Fault {
    Short,
    Early,
    Ramp,
    Entry,
    Late,
    Residue,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Cut {
    fade: usize,
    pub(super) entry: usize,
}

#[derive(Clone, Copy)]
pub(super) struct Law {
    rate: u32,
    pub(super) ramp: usize,
    pub(super) limit: usize,
    pub(super) context: usize,
}

fn number(frames: usize) -> f32 {
    frames.as_()
}

fn level(frame: Frame, marker: Frame) -> f32 {
    let power = marker[0] * marker[0] + marker[1] * marker[1];
    (frame[0] * marker[0] + frame[1] * marker[1]) / power
}

fn fits(frame: Frame, marker: Frame, gain: f32, tolerance: f32) -> bool {
    (0..2).all(|side| (frame[side] - gain * marker[side]).abs() <= tolerance)
}

fn pure(frame: Frame, marker: Frame) -> bool {
    fits(frame, marker, level(frame, marker), EXACT)
}

fn silent(frame: Frame) -> bool {
    fits(frame, OLD, 0.0, EXACT)
}

fn require(holds: bool, fault: Fault) -> Result<(), Fault> {
    holds.then_some(()).ok_or(fault)
}

fn onset(frames: &[Frame], marker: Frame, end: usize) -> Result<usize, Fault> {
    let window = frames.get(end..=end + EDGE).ok_or(Fault::Short)?;
    let offset = window.iter().position(|&f| !silent(f));
    let offset = offset.ok_or(Fault::Entry)?;
    let gain = level(window[offset], marker);
    let known = gain > 0.0 && fits(window[offset], marker, gain, EXACT);
    require(known, Fault::Entry)?;
    Ok(end + offset - 1)
}

impl Law {
    pub(super) fn new(rate: u32) -> Self {
        let hz = NonZeroU32::new(rate).expect("nonzero rate");
        let frames = |seconds| FrameCount::for_seconds(seconds, hz).get();
        Self {
            rate,
            ramp: frames(RAMP_SECONDS),
            limit: frames(0.020),
            context: frames(0.040),
        }
    }

    fn slack(self) -> f32 {
        1.0 / number(self.ramp)
    }

    fn holds(self, frame: Frame, marker: Frame, since: usize) -> bool {
        let gain = (number(since) / number(self.ramp - 1)).min(1.0);
        let tolerance = if since < self.ramp + EDGE {
            self.slack()
        } else {
            EXACT
        };
        fits(frame, marker, gain, tolerance) && pure(frame, marker)
    }

    fn fade_start(self, frames: &[Frame], marker: Frame, entry: usize, from: usize) -> usize {
        let mut previous = level(frames[from - 1], marker);
        for (index, &frame) in frames.iter().enumerate().skip(from) {
            let gain = level(frame, marker);
            if gain < previous - EXACT || !self.holds(frame, marker, index - entry) {
                return index;
            }
            previous = gain;
        }
        frames.len()
    }

    fn check(self, pcm: &[f32], posted: usize, entries: &[Frame]) -> Result<Vec<Cut>, Fault> {
        let frames = pcm.as_chunks::<2>().0;
        require(
            posted >= self.context && frames.len() > posted,
            Fault::Short,
        )?;
        let steady = frames[..posted].iter().all(|&f| fits(f, OLD, 1.0, EXACT));
        require(steady, Fault::Early)?;
        let (mut marker, mut entry, mut origin) = (OLD, 0, posted);
        let mut cuts = Vec::new();
        for step in 0..entries.len().max(1) {
            let fade = self.fade_start(frames, marker, entry, origin.max(entry + 1));
            let end = fade + self.ramp;
            require(end < frames.len(), Fault::Short)?;
            require(
                frames[fade..end].iter().all(|&f| pure(f, marker)),
                Fault::Residue,
            )?;
            let top = level(frames[fade - 1], marker);
            let linear = frames[fade..end].iter().enumerate().all(|(k, &f)| {
                let gain = top * (1.0 - number(k + 1) / number(self.ramp));
                fits(f, marker, gain, self.slack())
            });
            require(linear, Fault::Ramp)?;
            entry = end;
            if let Some(&next) = entries.get(step) {
                marker = next;
                entry = onset(frames, next, end)?;
            }
            require(entry - posted <= self.limit, Fault::Late)?;
            cuts.push(Cut { fade, entry });
            origin = entry;
        }
        let tail = entry + self.ramp + self.context;
        require(frames.len() >= tail, Fault::Short)?;
        let clean = frames.iter().enumerate().skip(entry).all(|(index, &f)| {
            if entries.is_empty() {
                silent(f)
            } else {
                self.holds(f, marker, index - entry)
            }
        });
        require(clean, Fault::Residue)?;
        Ok(cuts)
    }

    pub(super) fn accept(self, pcm: &[f32], entries: &[Frame]) -> Vec<Cut> {
        let cuts = self
            .check(pcm, self.context, entries)
            .unwrap_or_else(|fault| panic!("material cut rejected: {fault:?}"));
        ContinuityOracle::check(OracleProfile::StrictUnit, pcm, 2, self.rate)
            .assert_clean("material cut");
        cuts
    }

    pub(super) fn reject_mutations(self, pcm: &[f32], cuts: &[Cut]) {
        let frames = pcm.as_chunks::<2>().0;
        let verdict = |mutated: &[Frame], order: &[Frame]| {
            let result = self.check(mutated.as_flattened(), self.context, order);
            result.err()
        };
        let (first, last) = (cuts[0], cuts[cuts.len() - 1]);

        let mut instant = frames.to_vec();
        instant[first.fade..first.fade + self.ramp].fill(OLD);
        assert_eq!(verdict(&instant, &ENTRIES), Some(Fault::Residue));
        let mut bent = frames.to_vec();
        let at = first.fade + self.ramp / 2;
        bent[at] = bent[at].map(|sample| sample * 0.5);
        assert_eq!(verdict(&bent, &ENTRIES), Some(Fault::Ramp));
        let samples = instant.as_flattened();
        let report = ContinuityOracle::check(OracleProfile::StrictUnit, samples, 2, self.rate);
        assert!(!report.artifacts.is_empty(), "the oracle misses a hard cut");

        let mut stale = frames.to_vec();
        stale[last.entry + self.ramp + self.context / 2][0] += 0.02 * OLD[0];
        assert_eq!(verdict(&stale, &ENTRIES), Some(Fault::Residue));

        let mut leak = frames.to_vec();
        for (index, cut) in cuts.iter().enumerate() {
            let limit = cut.entry + self.ramp;
            let stop = cuts
                .get(index + 1)
                .map_or(limit, |next| next.fade.min(limit));
            let span = stop - cut.entry;
            assert!(span > EDGE, "incoming ramp {index} ends at its onset");
            let at = cut.entry + (span / 2).max(EDGE);
            leak[at][0] += 0.006 * OLD[0];
            assert_eq!(verdict(&leak, &ENTRIES), Some(Fault::Residue));
            leak[at] = frames[at];
        }

        for cut in &cuts[1..] {
            let at = cut.fade + self.ramp / 2;
            leak[at][0] += 0.006 * OLD[0];
            assert_eq!(verdict(&leak, &ENTRIES), Some(Fault::Residue));
            leak[at] = frames[at];
        }

        let swapped = [ENTRIES[1], ENTRIES[0], ENTRIES[2]];
        assert_eq!(verdict(frames, &swapped), Some(Fault::Entry));
        let head = [HEADS[0], ENTRIES[1], ENTRIES[2]];
        assert_eq!(verdict(frames, &head), Some(Fault::Entry));

        let mut held = frames[..first.fade].to_vec();
        held.resize(first.fade + self.limit, OLD);
        held.extend_from_slice(&frames[first.fade..]);
        assert_eq!(verdict(&held, &ENTRIES), Some(Fault::Late));
    }
}

#[kithara::test]
#[case::cd(44_100)]
#[case::studio(48_000)]
fn waveform_checks_reject_damaged_reference_cuts(#[case] rate: u32) {
    let law = Law::new(rate);
    let mut frames = vec![OLD; law.context + 11];
    let mut marker = OLD;
    let mut top = 1.0;
    for (index, next) in ENTRIES.into_iter().enumerate() {
        for k in 1..=law.ramp {
            let gain = top * (1.0 - number(k) / number(law.ramp));
            frames.push(marker.map(|sample| sample * gain));
        }
        let audible = if index + 1 == ENTRIES.len() {
            law.ramp + 7
        } else {
            law.ramp / 4
        };
        for k in 0..audible {
            let gain = (number(k) / number(law.ramp - 1)).min(1.0);
            frames.push(next.map(|sample| sample * gain));
        }
        top = (number(audible - 1) / number(law.ramp - 1)).min(1.0);
        marker = next;
    }
    frames.resize(frames.len() + law.context, marker);
    let cuts = law.accept(frames.as_flattened(), &ENTRIES);
    law.reject_mutations(frames.as_flattened(), &cuts);
}
