use kithara_test_utils::kithara;

use super::phase::{Attack, Deck, Percussion, PhaseReport, Verdict, measure_phase};

struct Control {
    rate: u32,
    beats: Vec<i64>,
    pcm: Vec<[f32; 2]>,
    attacks: Vec<Attack>,
    profile: Percussion,
}

impl Control {
    fn new(rate: u32, profile: Percussion, count: usize) -> Self {
        let period = i64::from(rate) / 2;
        let beats: Vec<_> = (0..=count).map(|i| i as i64 * period).collect();
        let attacks = beats[..count]
            .iter()
            .skip(1)
            .step_by(2)
            .map(|&host| Attack {
                host,
                consumed: Some(host),
                source: host as u64,
            })
            .collect();
        Self {
            rate,
            beats,
            pcm: vec![[0.0; 2]; count * period as usize],
            attacks,
            profile,
        }
    }

    fn check(&self, other: &Self) -> PhaseReport {
        measure_phase(
            self.rate,
            0..self.pcm.len() as i64,
            &self.beats,
            &[self, other].map(|c| Deck {
                profile: c.profile,
                pcm: &c.pcm,
                attacks: &c.attacks,
            }),
        )
    }

    fn hats(&mut self) {
        for beat in self.beats.clone() {
            self.strike(beat as usize + self.rate as usize / 4, 16_000.0, 0.9);
        }
    }

    fn percussion(&mut self, at: usize) {
        match self.profile {
            Percussion::Kick => self.strike(at, 75.0, 0.3),
            Percussion::Backbeat => {
                for hz in [780.0, 1510.0, 2190.0, 3010.0] {
                    self.strike(at, hz, 0.12);
                }
            }
        }
    }

    fn render(&mut self, delay: usize) {
        for attack in self.attacks.clone() {
            let at = attack.consumed.expect("control position") as usize + delay;
            self.percussion(at);
        }
    }

    fn sine_kick(&mut self, start: usize, gain: f32) {
        let rate = self.rate;
        for (i, frame) in self.pcm[start..start + rate as usize / 25]
            .iter_mut()
            .enumerate()
        {
            let time = i as f32 / rate as f32;
            *frame = [gain * (time * 75.0 * std::f32::consts::TAU).sin() * (-90.0 * time).exp(); 2];
        }
    }

    fn strike(&mut self, start: usize, frequency: f32, gain: f32) {
        let rate = self.rate as f32;
        for (i, frame) in self
            .pcm
            .iter_mut()
            .skip(start)
            .take(self.rate as usize / 25)
            .enumerate()
        {
            let time = i as f32 / rate;
            let sample =
                gain * (time * frequency * std::f32::consts::TAU).cos() * (-90.0 * time).exp();
            for channel in frame {
                *channel += sample;
            }
        }
    }
}

#[kithara::test(native)]
#[case::cd_rate(44_100)]
#[case::render_rate(48_000)]
fn real_music_phase_shift_against_host(#[case] rate: u32) {
    for profile in [Percussion::Kick, Percussion::Backbeat] {
        let mut reference = Control::new(rate, profile, 16);
        reference.render(0);
        reference.hats();
        let aligned = reference.check(&reference);
        assert!(aligned.complete, "{aligned:?}");
        for delay in [rate / 50, rate / 4, rate / 2, rate] {
            let mut twin = Control::new(rate, profile, 16);
            twin.render(delay as usize);
            let report = reference.check(&twin);
            assert!(!report.complete, "{report:?}");
            if delay == rate / 50 {
                let window = &report.windows[0];
                assert_eq!(window.verdict, Verdict::Failed, "{report:?}");
                assert_eq!(window.sides[1].offsets.len(), 8);
                for &offset in &window.sides[1].offsets {
                    assert!(offset.abs_diff(i64::from(delay)) <= u64::from(rate) / 500);
                }
                assert!(
                    window
                        .mutual_p95
                        .is_some_and(|p| p > u64::from(rate) * 15 / 1000)
                );
            }
        }
    }
}

#[kithara::test(native)]
#[case::kick(Percussion::Kick)]
#[case::backbeat(Percussion::Backbeat)]
fn real_music_phase_ambiguous_material(#[case] profile: Percussion) {
    let mut reference = Control::new(48_000, profile, 16);
    reference.render(0);
    let mut twin = Control::new(48_000, profile, 16);
    assert!(!reference.check(&twin).complete);
    twin.hats();
    assert!(!reference.check(&twin).complete);
    twin.render(0);
    for frame in &mut twin.pcm {
        frame[1] = -frame[0];
    }
    assert!(!reference.check(&twin).complete);
    for (period, count) in [(24_000, 15), (96_000, 4)] {
        let mut octave = Control::new(48_000, profile, 16);
        for at in (24_000..octave.pcm.len()).step_by(period) {
            octave.percussion(at);
        }
        let report = reference.check(&octave);
        assert_eq!(report.windows[0].sides[1].candidates.len(), count);
        assert!(!report.complete);
    }
    let mut sparse = Control::new(48_000, profile, 16);
    sparse.attacks.truncate(3);
    sparse.render(0);
    assert!(matches!(
        reference.check(&sparse).windows[0].verdict,
        Verdict::Indeterminate(_)
    ));
    reference.beats.truncate(16);
    assert!(!reference.check(&reference).complete);
}

#[kithara::test(native)]
fn real_music_phase_local_backbeat_drift() {
    let mut reference = Control::new(48_000, Percussion::Backbeat, 48);
    reference.render(0);
    let mut twin = Control::new(48_000, Percussion::Backbeat, 48);
    for a in &mut twin.attacks[8..16] {
        a.consumed = Some(a.host + 576);
    }
    twin.render(0);
    let report = reference.check(&twin);
    assert_eq!(report.windows.len(), 33);
    assert_eq!(report.windows[0].verdict, Verdict::Passed);
    assert_eq!(report.windows[16].verdict, Verdict::Failed);
    assert_eq!(report.windows[32].verdict, Verdict::Passed);
    assert_eq!(
        report.windows[report.worst.expect("qualified windows")].verdict,
        Verdict::Failed
    );
    assert!(!report.complete);
}

#[kithara::test(native)]
fn real_music_phase_marker_one_frame() {
    let beats = [12000, 36000, 60000, 84000];
    let failures = |shift: usize| {
        let mut pcm = vec![0.0; 96000];
        for beat in beats {
            pcm[beat + shift] = 1.0;
        }
        super::host_beat_alignment_failures("score", &pcm, 1, 48000, &beats)
    };
    assert!(failures(0).is_empty());
    assert!(!failures(1).is_empty());
}

#[kithara::test(native)]
fn real_music_phase_preserves_frame_bounds_and_conflicts() {
    for delay in [360, 361] {
        let mut twin = Control::new(48000, Percussion::Kick, 16);
        twin.render(delay);
        let report = twin.check(&twin);
        assert_eq!(report.windows[0].sides[1].offsets, vec![delay as i64; 8]);
        assert_eq!(report.complete, delay == 360);
    }
    let mut reference = Control::new(48000, Percussion::Kick, 16);
    reference.render(0);
    let mut conflict = Control::new(48000, Percussion::Kick, 16);
    conflict.render(0);
    conflict.render(960);
    assert!(!reference.check(&conflict).complete);
}

#[kithara::test(native)]
fn real_music_phase_retains_missing_evidence() {
    let mut track = Control::new(48000, Percussion::Kick, 32);
    track.render(0);
    track.beats.truncate(17);
    let report = track.check(&track);
    assert!(!report.complete);
    assert_eq!(report.windows[1].frames, 384000..768000);
    assert!(matches!(
        report.windows[1].verdict,
        Verdict::Indeterminate(_)
    ));
    track.attacks[0].consumed = None;
    assert!(matches!(
        track.check(&track).windows[0].verdict,
        Verdict::Indeterminate(_)
    ));
}

#[kithara::test(native)]
fn real_music_phase_ignores_isolated_prefire() {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut late = Control::new(48_000, Percussion::Kick, 16);
    late.render(361);
    for a in &late.attacks {
        late.pcm[a.host as usize + 335] = [0.03; 2];
    }
    let report = reference.check(&late);
    assert_eq!(report.windows[0].sides[1].offsets, vec![361; 8]);
    assert_eq!(report.windows[0].verdict, Verdict::Failed);
}

#[kithara::test(native)]
fn real_music_phase_early_attack_belongs_to_annotated_window() {
    let mut reference = Control::new(48_000, Percussion::Kick, 32);
    reference.render(0);
    let mut early = Control::new(48_000, Percussion::Kick, 32);
    early.render(0);
    early.pcm.rotate_left(96);
    let report = reference.check(&early);
    assert_eq!(report.windows.len(), 17);
    for window in report.windows {
        assert_eq!(window.sides[1].offsets, vec![-96; 8]);
        assert_eq!(window.verdict, Verdict::Passed);
    }
}

#[kithara::test(native)]
fn real_music_phase_kick_cannot_supply_backbeat() {
    for rate in [48_000, 44_100] {
        let mut reference = Control::new(rate, Percussion::Backbeat, 16);
        reference.render(0);
        let mut kick = Control::new(rate, Percussion::Kick, 16);
        kick.render(0);
        kick.profile = Percussion::Backbeat;
        let report = reference.check(&kick);
        assert!(report.windows[0].sides[1].candidates.is_empty());
        assert!(!report.complete);
    }
}

#[kithara::test(native)]
fn real_music_phase_discrimination_requires_measured_delay() {
    let mut reference = Control::new(48_000, Percussion::Kick, 32);
    reference.render(0);
    let aligned = reference.check(&reference);
    let mut twin = Control::new(48_000, Percussion::Kick, 32);
    assert!(!aligned.discriminates_20ms(&reference.check(&twin)));
    twin.render(480);
    assert!(!aligned.discriminates_20ms(&reference.check(&twin)));
    twin.pcm.rotate_right(480);
    assert!(aligned.discriminates_20ms(&reference.check(&twin)));
    twin.pcm[384_000..].fill([0.0; 2]);
    assert!(!aligned.discriminates_20ms(&reference.check(&twin)));
}

#[kithara::test(native)]
#[case::cd_rate(44_100)]
#[case::render_rate(48_000)]
fn real_music_phase_late_kick_with_quiet_lead_in(#[case] rate: u32) {
    let mut reference = Control::new(rate, Percussion::Kick, 16);
    reference.render(0);
    let late = (rate * 15 / 2000 + 1) as usize;
    for (width, gain) in [
        (3, 0.16),
        (12, 0.23),
        (24, 0.25),
        (3, 0.03),
        (12, 0.03),
        (24, 0.03),
    ] {
        let mut twin = Control::new(rate, Percussion::Kick, 16);
        twin.render(late);
        for attack in &twin.attacks {
            let start = attack.host as usize + late - 28;
            twin.pcm[start..start + width].fill([gain; 2]);
        }
        let report = reference.check(&twin);
        assert_eq!(report.windows[0].sides[1].offsets, vec![late as i64; 8]);
        assert_eq!(report.windows[0].verdict, Verdict::Failed);
        twin.pcm.rotate_right(rate as usize / 50);
        assert!(!report.discriminates_20ms(&reference.check(&twin)));
    }
}

#[kithara::test(native)]
fn real_music_phase_hat_and_kick_lack_snare_body() {
    for rate in [48_000, 44_100] {
        let mut reference = Control::new(rate, Percussion::Backbeat, 16);
        reference.render(0);
        for gain in [0.03, 0.1, 0.3] {
            let mut twin = Control::new(rate, Percussion::Kick, 16);
            twin.render(0);
            for attack in twin.attacks.clone() {
                twin.strike(attack.host as usize, 16_000.0, gain);
            }
            twin.profile = Percussion::Backbeat;
            assert!(!reference.check(&twin).complete);
        }
    }
}

#[kithara::test(native)]
fn real_music_phase_unequal_inverted_channels_are_ambiguous() {
    for profile in [Percussion::Kick, Percussion::Backbeat] {
        let mut reference = Control::new(48_000, profile, 16);
        reference.render(0);
        let mut twin = Control::new(48_000, profile, 16);
        twin.render(0);
        for [left, right] in &mut twin.pcm {
            *left *= 3.0;
            *right = -*right;
        }
        assert!(!reference.check(&twin).complete);
        for frame in &mut twin.pcm {
            frame[1] = -frame[1];
        }
        assert!(reference.check(&twin).complete);
    }
}

#[kithara::test(native)]
fn real_music_phase_filter_decay_is_not_percussion() {
    for profile in [Percussion::Kick, Percussion::Backbeat] {
        let mut reference = Control::new(48_000, profile, 16);
        reference.render(0);
        let mut clicks = Control::new(48_000, profile, 16);
        for attack in &clicks.attacks {
            let at = attack.host as usize;
            clicks.pcm[at..at + 24].fill([0.3; 2]);
        }
        assert!(!reference.check(&clicks).complete, "{profile:?}");
    }
}

#[kithara::test(native)]
fn real_music_phase_aligned_hit_cannot_hide_inversion() {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    for offset in [-3999, -960, 960, 3999] {
        let mut twin = Control::new(48_000, Percussion::Kick, 16);
        for attack in &mut twin.attacks {
            attack.consumed = Some(attack.host + offset);
        }
        twin.render(0);
        for (frame, aligned) in twin.pcm.iter_mut().zip(&reference.pcm) {
            *frame = [aligned[0] + frame[0], aligned[1] - frame[1]];
        }
        assert!(!reference.check(&twin).complete, "{offset}");
    }
}

#[kithara::test(native)]
fn real_music_phase_partial_final_beat_requires_evidence() {
    let mut track = Control::new(48_000, Percussion::Kick, 17);
    track.pcm.truncate(396_000);
    track.render(0);
    let host = track.beats[16];
    track.attacks.push(Attack {
        host,
        source: host as u64,
        consumed: Some(host),
    });
    assert!(!track.check(&track).complete);
    track.strike(host as usize + 361, 75.0, 0.3);
    let late = track.check(&track);
    assert!(!late.complete);
    assert_eq!(late.windows[1].frames, 12_000..396_000);
    assert_eq!(late.windows[1].sides[0].offsets.last(), Some(&361));
    track.pcm[host as usize..].fill([0.0; 2]);
    track.strike(host as usize, 75.0, 0.3);
    assert!(track.check(&track).complete);
}

#[kithara::test(native)]
fn real_music_phase_hat_burst_cannot_timestamp_kick() {
    for rate in [48_000, 44_100] {
        let limit = (rate * 15 / 2000) as usize;
        for delay in [limit + 1, limit] {
            let mut reference = Control::new(rate, Percussion::Kick, 16);
            reference.render(delay);
            let mut twin = Control::new(rate, Percussion::Kick, 16);
            twin.render(delay);
            for attack in &twin.attacks {
                let at = attack.host as usize + rate as usize * 7 / 1000;
                for (i, frame) in twin.pcm[at..at + 6].iter_mut().enumerate() {
                    *frame = [0.32
                        * (std::f32::consts::TAU * 16_000.0 * i as f32 / rate as f32).cos();
                        2];
                }
            }
            let report = reference.check(&twin);
            assert_eq!(report.windows[0].sides[1].offsets, vec![delay as i64; 8]);
            assert_eq!(report.complete, delay == limit);
        }
    }
}

#[kithara::test(native)]
fn real_music_phase_hat_cannot_mask_inverted_kick() {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut twin = Control::new(48_000, Percussion::Kick, 16);
    twin.render(0);
    twin.pcm.rotate_left(960);
    for [left, right] in &mut twin.pcm {
        *right = -*left;
    }
    for attack in twin.attacks.clone() {
        twin.strike(attack.host as usize - 960, 16_000.0, 0.9);
    }
    twin.render(0);
    let report = reference.check(&twin);
    assert!(!report.complete);
    assert!(!report.windows[0].sides[1].inverted.is_empty());
}

#[kithara::test(native)]
fn real_music_phase_partial_prefix_retains_competing_attack() {
    let mut track = Control::new(48_000, Percussion::Kick, 17);
    track.render(0);
    let measure = |c: &Control| {
        measure_phase(
            48_000,
            12_000..408_000,
            &c.beats,
            &[0, 1].map(|_| Deck {
                profile: c.profile,
                pcm: &c.pcm[12_000..],
                attacks: &c.attacks,
            }),
        )
    };
    let clean = measure(&track);
    assert!(clean.complete);
    track.strike(18_000, 75.0, 0.3);
    let conflict = measure(&track);
    assert!(!conflict.complete);
    assert_eq!(clean.windows[0].frames, 12_000..396_000);
    assert_eq!(clean.windows[1].frames, 24_000..408_000);
    assert!(conflict.windows[0].sides[0].candidates.contains(&18_000));
}

#[kithara::test(native)]
fn real_music_phase_equal_counts_require_unique_matches() {
    let mut track = Control::new(48_000, Percussion::Kick, 16);
    track.render(0);
    track.pcm[24_000..26_000].fill([0.0; 2]);
    track.strike(36_000, 75.0, 0.3);
    let report = track.check(&track);
    let side = &report.windows[0].sides[0];
    assert_eq!(side.candidates.len(), side.annotations.len());
    assert!(!report.complete);
}

#[kithara::test(native)]
fn real_music_phase_sub_noise_rise_cannot_backdate_attack() {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    for width in [32, 64] {
        let mut late = Control::new(48_000, Percussion::Kick, 16);
        late.render(384);
        for attack in &late.attacks {
            let at = attack.host as usize + 384;
            late.pcm[at - width..at].fill([1e-6; 2]);
        }
        let report = reference.check(&late);
        assert_eq!(report.windows[0].sides[1].offsets, vec![384; 8]);
        assert_eq!(report.windows[0].verdict, Verdict::Failed);
        late.pcm.rotate_right(960);
        assert!(!report.discriminates_20ms(&reference.check(&late)));
    }
}

#[kithara::test(native)]
fn real_music_phase_truncated_extra_kick_is_indeterminate() {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    for remaining in [240, 48, 24] {
        let mut twin = Control::new(48_000, Percussion::Kick, 16);
        twin.render(0);
        let at = twin.pcm.len() - remaining;
        twin.strike(at, 75.0, 0.3);
        let report = reference.check(&twin);
        let window = &report.windows[0];
        assert!(!report.complete);
        assert!(matches!(window.verdict, Verdict::Indeterminate(_)));
        assert_eq!(window.sides[1].candidates.last(), Some(&(at as i64)));
    }
}

#[kithara::test(native)]
fn real_music_phase_hat_cannot_hide_double_tempo() {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut twin = Control::new(48_000, Percussion::Kick, 16);
    twin.render(0);
    for at in (48_000..twin.pcm.len()).step_by(48_000) {
        twin.strike(at, 75.0, 0.3);
        twin.strike(at, 16_000.0, 0.7);
    }
    let report = reference.check(&twin);
    assert!(!report.complete);
    assert_eq!(report.windows[0].sides[1].candidates.len(), 15);
    let mut aligned = Control::new(48_000, Percussion::Kick, 16);
    aligned.render(0);
    for attack in aligned.attacks.clone() {
        aligned.strike(attack.host as usize, 16_000.0, 0.7);
    }
    let observed = reference.check(&aligned);
    assert!(observed.complete);
    aligned.pcm.rotate_right(960);
    assert!(observed.discriminates_20ms(&reference.check(&aligned)));
}

#[kithara::test(native)]
fn real_music_phase_burst_cannot_claim_late_backbeat() {
    let mut reference = Control::new(48_000, Percussion::Backbeat, 16);
    reference.render(0);
    let mut twin = Control::new(48_000, Percussion::Backbeat, 16);
    for attack in &twin.attacks {
        let start = attack.host as usize;
        twin.pcm[start + 352..start + 355].copy_from_slice(&[[0.45; 2], [0.45; 2], [-0.9; 2]]);
        for (i, frame) in twin.pcm[start + 496..start + 688].iter_mut().enumerate() {
            let phase = std::f32::consts::TAU * i as f32 / 48.0;
            *frame = [0.04 * (phase.cos() + (3.0 * phase).cos()); 2];
        }
    }
    let report = reference.check(&twin);
    assert!(!report.complete);
    assert_eq!(report.windows[0].verdict, Verdict::Failed);
    assert!(
        report.windows[0].sides[1]
            .offsets
            .iter()
            .all(|&x| x.abs_diff(496) <= 48)
    );
}

#[kithara::test(native)]
#[case::isolated(336, 3)]
#[case::boundary(360, 4)]
fn real_music_phase_short_burst_cannot_claim_sustained_kick(
    #[case] offset: usize,
    #[case] width: usize,
) {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut late = Control::new(48_000, Percussion::Kick, 16);
    late.render(376);
    for attack in &late.attacks {
        let at = attack.host as usize + offset;
        late.pcm[at..at + width].fill([0.6; 2]);
    }
    let report = reference.check(&late);
    assert_eq!(report.windows[0].sides[1].offsets, vec![376; 8]);
    assert_eq!(report.windows[0].verdict, Verdict::Failed);
    late.pcm.rotate_right(960);
    let shifted = reference.check(&late);
    assert_eq!(shifted.windows[0].sides[1].offsets, vec![1336; 8]);
    assert!(!report.discriminates_20ms(&shifted));
}

#[kithara::test(native)]
fn real_music_phase_rejected_pulse_cannot_suppress_double_tempo() {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut twin = Control::new(48_000, Percussion::Kick, 16);
    twin.render(0);
    for at in (48_000..twin.pcm.len()).step_by(48_000) {
        twin.pcm[at - 144..at - 120].fill([0.6; 2]);
        twin.strike(at, 75.0, 0.3);
    }
    let report = reference.check(&twin);
    assert!(!report.complete);
    assert_eq!(report.windows[0].sides[1].candidates.len(), 15);
}

#[kithara::test(native)]
fn real_music_phase_silence_rearms_quieter_attack() {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut conflict = Control::new(48_000, Percussion::Kick, 16);
    for attack in conflict.attacks.clone() {
        let at = attack.host as usize;
        conflict.strike(at, 75.0, 0.9);
        conflict.pcm[at + 480..at + 1920].fill([0.0; 2]);
    }
    for attack in &mut conflict.attacks {
        attack.consumed = Some(attack.host + 960);
    }
    conflict.render(0);
    let report = reference.check(&conflict);
    assert!(!report.complete);
    let side = &report.windows[0].sides[1];
    assert_eq!(side.candidates.len(), 16);
    assert!(side.offsets.is_empty());
    conflict.pcm.rotate_right(960);
    assert!(!report.discriminates_20ms(&reference.check(&conflict)));
}

#[kithara::test(native)]
#[case::render_rate(48_000)]
#[case::cd_rate(44_100)]
fn real_music_phase_sine_kicks_cannot_hide_double_tempo(#[case] rate: u32) {
    let mut reference = Control::new(rate, Percussion::Kick, 16);
    reference.render(0);
    let mut twin = Control::new(rate, Percussion::Kick, 16);
    twin.render(0);
    let period = rate as usize;
    for at in (period..twin.pcm.len()).step_by(period) {
        twin.sine_kick(at, 0.25);
    }
    let report = reference.check(&twin);
    assert!(!report.complete);
    let candidates = &report.windows[0].sides[1].candidates;
    assert_eq!(candidates.len(), 15);
    for (i, &at) in candidates.iter().skip(1).step_by(2).enumerate() {
        assert!(
            at.abs_diff(((i + 1) * period) as i64) <= u64::from(rate) / 1000,
            "{at}"
        );
    }
    twin.pcm.rotate_right(period / 50);
    assert!(!report.discriminates_20ms(&reference.check(&twin)));
}

#[kithara::test(native)]
#[case::exact(0, 0.0)]
#[case::staggered(6, 0.0)]
#[case::quiet(6, 0.001)]
fn real_music_phase_quiet_gap_across_blocks(#[case] stride: usize, #[case] background: f32) {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut twin = Control::new(48_000, Percussion::Kick, 16);
    for (i, attack) in twin.attacks.clone().iter().enumerate() {
        let start = attack.host as usize + 288 + i * stride;
        twin.strike(start, 75.0, 0.9);
        twin.pcm[start + 156..start + 1920].fill([background; 2]);
        twin.attacks[i].consumed = Some((start + 228) as i64);
    }
    twin.render(0);
    let report = reference.check(&twin);
    let side = &report.windows[0].sides[1];
    assert_eq!(side.candidates.len(), 16);
    assert!(side.offsets.is_empty());
    assert!(!report.complete);
    twin.pcm.rotate_right(960);
    assert!(!report.discriminates_20ms(&reference.check(&twin)));
}

const CARRIERS: [f32; 8] = [
    500.0, 1000.0, 1733.0, 2000.0, 4000.0, 8000.0, 16000.0, 750.0,
];

#[kithara::test(native)]
#[case::balanced([1000.0; 8], 0.12)]
#[case::dominant([1000.0; 8], 0.8)]
#[case::midband([2000.0; 8], 0.8)]
#[case::sweep(CARRIERS, 0.8)]
fn real_music_phase_mixed_carrier_double_tempo(#[case] carriers: [f32; 8], #[case] gain: f32) {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut twin = Control::new(48_000, Percussion::Kick, 16);
    twin.render(0);
    for (at, hz) in (48_000..twin.pcm.len()).step_by(48_000).zip(carriers) {
        twin.strike(at, 75.0, 0.1);
        twin.strike(at, hz, gain);
    }
    let report = reference.check(&twin);
    assert!(!report.complete);
    assert_eq!(report.windows[0].sides[1].candidates.len(), 15);
}

#[kithara::test(native)]
#[case::quiet(0.02)]
#[case::inverted(-0.2)]
#[case::faint(0.0002)]
fn real_music_phase_early_sine_gain(#[case] gain: f32) {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut early = Control::new(48_000, Percussion::Kick, 16);
    for attack in early.attacks.clone() {
        early.sine_kick(attack.host as usize - 408, gain);
    }
    let report = reference.check(&early);
    assert_eq!(report.windows[0].verdict, Verdict::Failed);
    assert_eq!(report.windows[0].sides[1].offsets, vec![-408; 8]);
    early.pcm.rotate_right(960);
    let shifted = reference.check(&early);
    assert_eq!(shifted.windows[0].sides[1].offsets, vec![552; 8]);
    assert!(!report.discriminates_20ms(&shifted));
}

#[kithara::test(native)]
#[case::phase_0(0)]
#[case::phase_1(1)]
#[case::phase_2(2)]
#[case::phase_3(3)]
#[case::phase_4(4)]
#[case::phase_5(5)]
fn real_music_phase_raw_silence_rearms(#[case] phase: usize) {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut twin = Control::new(48_000, Percussion::Kick, 16);
    for (i, attack) in twin.attacks.clone().iter().enumerate() {
        let start = attack.host as usize + 288 + phase + 6 * i;
        twin.strike(start, 75.0, 0.9);
        twin.pcm[start + 156..start + 1920].fill([0.0; 2]);
        twin.attacks[i].consumed = Some((start + 204) as i64);
    }
    twin.render(0);
    for background in [0.0, 0.001] {
        for attack in &twin.attacks {
            let at = attack.consumed.expect("second attack") as usize;
            twin.pcm[at - 48..at].fill([background; 2]);
        }
        let report = reference.check(&twin);
        assert!(!report.complete);
        assert_eq!(report.windows[0].sides[1].candidates.len(), 16);
        assert!(report.windows[0].sides[1].offsets.is_empty());
    }
}

#[kithara::test(native)]
#[case::low(0.005)]
#[case::medium(0.02)]
#[case::high(0.05)]
fn real_music_phase_quiet_pedestal_between_kicks(#[case] level: f32) {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut twin = Control::new(48_000, Percussion::Kick, 16);
    for (i, attack) in twin.attacks.clone().iter().enumerate() {
        let first = attack.host as usize + 300;
        let second = first + 192;
        twin.percussion(first);
        twin.pcm[first + 144..second].fill([level; 2]);
        twin.pcm[second..first + 1920].fill([0.0; 2]);
        twin.percussion(second);
        twin.pcm[second + 144..second + 1920].fill([0.0; 2]);
        twin.attacks[i].consumed = Some(second as i64);
    }
    let report = reference.check(&twin);
    assert!(!report.complete);
    assert_eq!(report.windows[0].sides[1].candidates.len(), 16);
    assert!(report.windows[0].sides[1].offsets.is_empty());
}

#[kithara::test(native)]
#[case::hat([16000.0; 8])]
#[case::midband([2000.0; 8])]
#[case::sweep(CARRIERS)]
fn real_music_phase_contiguous_hat_cannot_timestamp_late_kick(#[case] carriers: [f32; 8]) {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut twin = Control::new(48_000, Percussion::Kick, 16);
    for (attack, hz) in twin.attacks.clone().iter().zip(carriers) {
        let at = attack.host as usize + 384;
        twin.strike(at - 36, hz, 0.32);
        twin.pcm[at..at + 1920].fill([0.0; 2]);
        twin.percussion(at);
        twin.pcm[at + 288..at + 1920].fill([0.0; 2]);
    }
    let report = reference.check(&twin);
    assert_eq!(report.windows[0].sides[1].offsets, vec![384; 8]);
    assert_eq!(report.windows[0].verdict, Verdict::Failed);
    twin.pcm.rotate_right(960);
    let shifted = reference.check(&twin);
    assert_eq!(shifted.windows[0].sides[1].offsets, vec![1344; 8]);
    assert!(!report.discriminates_20ms(&shifted));
}

#[kithara::test(native)]
fn real_music_phase_carrier_alone_cannot_supply_kicks() {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut twin = Control::new(48_000, Percussion::Kick, 16);
    for (attack, hz) in twin.attacks.clone().iter().zip(CARRIERS) {
        let at = attack.host as usize;
        twin.strike(at, hz, 0.32);
        twin.pcm[at + 288..at + 1920].fill([0.0; 2]);
    }
    assert!(
        reference.check(&twin).windows[0].sides[1]
            .candidates
            .is_empty()
    );
}

#[kithara::test(native)]
fn real_music_phase_kick_during_carrier() {
    let mut reference = Control::new(48_000, Percussion::Kick, 16);
    reference.render(0);
    let mut twin = Control::new(48_000, Percussion::Kick, 16);
    for (attack, hz) in twin.attacks.clone().iter().zip(CARRIERS) {
        let at = attack.host as usize;
        twin.strike(at + 348, hz, 0.32);
        twin.percussion(at + 384);
    }
    let report = reference.check(&twin);
    assert_eq!(report.windows[0].sides[1].offsets, vec![384; 8]);
    assert_eq!(report.windows[0].verdict, Verdict::Failed);
}
