use kithara::{
    output::{RenderSink, RenderSinkError},
    platform::{CancelScope, CancelToken, time::Duration},
};
use kithara_test_fixtures::signal::rate_response::{CHANNELS, TARGET_WINDOW_FRAMES};
use kithara_test_utils::{test::usdt, wait_until_blocking};

use crate::{
    config::FfiPlayerConfig,
    item::AudioPlayerItem,
    player::AudioPlayer,
    types::{FfiItemConfig, FfiTransition},
};

const CALLBACK_FRAMES: usize = 128;

#[derive(Default)]
struct Capture {
    frames: u64,
    samples: Vec<f32>,
}

impl Capture {
    fn pull(&mut self, cancel: &CancelToken) {
        let end = self.frames + u64::try_from(CALLBACK_FRAMES).expect("callback fits u64");
        crate::mock::render_into(self.frames..end, cancel, self).expect("FFI output renders");
        self.frames = end;
    }
}

impl RenderSink for Capture {
    fn write(&mut self, samples: &[f32]) -> Result<(), RenderSinkError> {
        self.samples.extend_from_slice(samples);
        Ok(())
    }
}

#[cfg(not(all(feature = "apple", target_vendor = "apple")))]
mod portable {
    use kithara::platform::{thread, time::Instant};
    use kithara_test_utils::test::usdt::ProbeEvent;

    use super::*;

    fn producer_is_backpressured(events: &[ProbeEvent], fresh_from: usize) -> bool {
        let Some(producer) = events.iter().find(|event| event.probe == "chunk_admitted") else {
            return false;
        };
        if events
            .iter()
            .any(|event| event.probe == "chunk_admitted" && event.thread != producer.thread)
        {
            return false;
        }
        let mut reports = events
            .iter()
            .enumerate()
            .rev()
            .filter(|(index, event)| {
                *index >= fresh_from
                    && event.thread == producer.thread
                    && matches!(
                        event.probe,
                        "chunk_admitted" | "rate_smoothed" | "scheduler_pass"
                    )
            })
            .map(|(_, event)| event);
        [reports.next(), reports.next()].into_iter().all(|report| {
            report.is_some_and(|event| {
                event.probe == "scheduler_pass"
                    && event.field("active") == Some(1)
                    && event.field("progress") == Some(0)
                    && event.field("waiting") == Some(0)
                    && event.field("backpressured") == Some(1)
                    && event
                        .field("first_backpressured")
                        .is_some_and(|task| task > 0)
            })
        })
    }

    #[kithara::test]
    fn producer_census_rejects_stale_foreign_and_resumed_passes() {
        fn admitted() {
            tracing::trace!(target: "kithara_test_probe", probe = "chunk_admitted");
        }

        fn pass(progress: u64) {
            tracing::trace!(
                target: "kithara_test_probe",
                probe = "scheduler_pass",
                active = 1_u64,
                progress = progress,
                waiting = 0_u64,
                backpressured = 1_u64,
                first_backpressured = 1_u64,
            );
        }

        let trace = usdt::scope();
        assert!(!producer_is_backpressured(&trace.events(), 0));
        admitted();
        pass(0);
        assert!(!producer_is_backpressured(&trace.events(), 0));
        pass(0);
        assert!(producer_is_backpressured(&trace.events(), 0));
        let fresh_from = trace.events().len();
        assert!(!producer_is_backpressured(&trace.events(), fresh_from));
        pass(0);
        assert!(!producer_is_backpressured(&trace.events(), fresh_from));
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        thread::spawn(move || {
            tracing::dispatcher::with_default(&dispatch, || pass(0));
        })
        .join()
        .expect("foreign scheduler exits");
        assert!(!producer_is_backpressured(&trace.events(), fresh_from));
        pass(1);
        assert!(!producer_is_backpressured(&trace.events(), fresh_from));
        pass(0);
        assert!(!producer_is_backpressured(&trace.events(), fresh_from));
        pass(0);
        assert!(producer_is_backpressured(&trace.events(), fresh_from));
        admitted();
        assert!(!producer_is_backpressured(&trace.events(), fresh_from));
        pass(0);
        assert!(!producer_is_backpressured(&trace.events(), fresh_from));
        pass(0);
        assert!(producer_is_backpressured(&trace.events(), fresh_from));
        tracing::trace!(target: "kithara_test_probe", probe = "rate_smoothed");
        assert!(!producer_is_backpressured(&trace.events(), fresh_from));
        pass(0);
        assert!(!producer_is_backpressured(&trace.events(), fresh_from));
        pass(0);
        assert!(producer_is_backpressured(&trace.events(), fresh_from));
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        thread::spawn(move || {
            tracing::dispatcher::with_default(&dispatch, admitted);
        })
        .join()
        .expect("foreign producer exits");
        assert!(!producer_is_backpressured(&trace.events(), fresh_from));
        drop(trace);
    }

    fn assert_rate_response(command: u64, backlog: u64, new_start: u64, onset: u64) {
        const IN_FLIGHT_QUANTUM_FRAMES: u64 = 512;

        let budget = u64::from(kithara_test_fixtures::signal::rate_response::SAMPLE_RATE / 100);
        let max_new_start = backlog + IN_FLIGHT_QUANTUM_FRAMES;
        let max_onset = max_new_start + budget;
        assert!(
            new_start.saturating_sub(command) <= max_new_start
                && onset.saturating_sub(command) <= max_onset,
            "public rate response exceeded pre-command rendered backlog + 1 quantum (+ 10 ms onset): command={command}, backlog={backlog}, new_start={new_start}, onset={onset}"
        );
    }

    #[kithara::test]
    #[case::revision_50_ms(50, true)]
    #[case::revision_100_ms(100, true)]
    #[case::onset_50_ms(50, false)]
    #[case::onset_100_ms(100, false)]
    #[should_panic(expected = "exceeded pre-command rendered backlog")]
    fn delayed_revision_cannot_increase_response_budget(
        #[case] delay_ms: u64,
        #[case] delay_revision: bool,
    ) {
        let delay =
            u64::from(kithara_test_fixtures::signal::rate_response::SAMPLE_RATE) * delay_ms / 1_000;
        // The reported transport boundary was 6272, with command=256 and apply=1024.
        // Freeze the independently rendered frontier at 6272, then delay only output.
        let new_start = if delay_revision { 6272 + delay } else { 6272 };
        let onset = if delay_revision { 6272 } else { 6272 + delay };
        assert_rate_response(256, 6272 - 256, new_start, onset);
    }

    #[kithara::test]
    fn pre_rendered_pcm_does_not_spend_rate_response_budget() {
        assert_rate_response(256, 6272 - 256, 6272, 6272);
    }

    #[kithara::test]
    fn in_flight_render_quantum_fits_rate_response_budget() {
        assert_rate_response(256, 5504, 6272, 6253);
    }

    #[kithara::test(timeout(Heavy))]
    #[case::faster(1.0, 1, 2.0, 2, false)]
    #[case::slower(2.0, 2, 0.5, 0, false)]
    #[case::latest(1.0, 1, 2.0, 2, true)]
    fn public_playing_rate_reaches_presented_pcm_without_pause(
        #[case] initial_rate: f32,
        #[case] initial_tone: usize,
        #[case] target_rate: f32,
        #[case] target_tone: usize,
        #[case] burst: bool,
    ) {
        use kithara_test_fixtures::{
            assets::signal_mp3_sine880_30s,
            signal::rate_response::{
                SAMPLE_RATE, first_target_onset, tone_is_dominant, unrendered_frames,
            },
        };

        crate::mock::offline();
        // Include preload and the producer's pending packet, before either can render.
        let trace = usdt::scope();
        let player = AudioPlayer::new(FfiPlayerConfig {
            playing_rate: initial_rate,
            ..FfiPlayerConfig::for_test()
        })
        .expect("create the public FFI player");
        let source = signal_mp3_sine880_30s().path().expect("registered MP3");
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(
            source.to_str().expect("UTF-8 fixture path"),
        ));
        player.append(item.clone()).expect("append the public item");
        player
            .select(&item, FfiTransition::Cut)
            .expect("select the public item");
        player.play();
        let cancel = CancelScope::new(None);
        let mut capture = Capture::default();
        let setup_deadline = Instant::now() + Duration::from_secs(10);
        wait_until_blocking(
            Duration::from_secs(10),
            "initial presented FFI tone",
            || {
                capture.pull(&cancel.token());
                let window = TARGET_WINDOW_FRAMES * usize::from(CHANNELS);
                !trace.events_of("pcm_consumed").is_empty()
                    && capture.samples.len() >= window
                    && tone_is_dominant(
                        &capture.samples[capture.samples.len() - window..],
                        initial_tone,
                    )
            },
        )
        .expect("precondition: the original rate is audible before the command");
        let fresh_from = trace.events().len();
        let mut census = Vec::new();
        wait_until_blocking(
            setup_deadline.saturating_duration_since(Instant::now()),
            "the single playback producer reaches backpressure before the command",
            || {
                let events = trace.events();
                if !producer_is_backpressured(&events, fresh_from) {
                    return false;
                }
                census = events;
                true
            },
        )
        .expect("precondition: producer lead is full before the backlog census");
        let command_frame = capture.samples.len() / usize::from(CHANNELS);
        let before_source_end = f64::from(
            u32::try_from(
                trace
                    .events_of("pcm_consumed")
                    .iter()
                    .filter_map(|event| event.field("source_end"))
                    .max()
                    .expect("pre-command consumed PCM carries source_end"),
            )
            .expect("source_end fits u32"),
        ) / f64::from(SAMPLE_RATE);
        let before_time = player.current_time();
        assert!(
            (before_time - before_source_end).abs() <= 0.15,
            "initial public current_time must track 1x source clock: current_time={before_time:.3}, source_end={before_source_end:.3}"
        );
        let before = player.current_time();
        // Warp reports physical output frames when rendering finishes, before the
        // DecoderNode pending packet, forward ring and reader-held packet drain.
        // Subtract only actually presented PCM (startup silence is not rendered PCM).
        // Freeze this census BEFORE sending any rate command: a late revision must
        // never earn a larger budget by rendering more old-rate PCM after the request,
        // and assert_rate_response separately budgets at most one in-flight render
        // quantum already past service_commands on the worker thread.
        let rendered: u64 = census
            .iter()
            .filter(|event| event.probe == "rate_smoothed")
            .map(|event| event.field("frames").expect("rendered frame count"))
            .sum();
        let presented: u64 = census
            .iter()
            .filter(|event| event.probe == "pcm_consumed")
            .map(|event| {
                event.field("output_end").expect("presented end")
                    - event.field("output_start").expect("presented start")
            })
            .sum();
        let backlog = rendered
            .checked_sub(presented)
            .expect("presented PCM cannot exceed physical rendered PCM");
        if burst {
            for rate in [4.0, 0.5] {
                player.set_playing_rate(rate).expect("accept a public rate");
            }
        }
        player
            .set_playing_rate(target_rate)
            .expect("accept the final public rate");
        let requested = trace
            .events_of("rate_requested")
            .last()
            .copied()
            .expect("the public setter reaches the renderer command path");
        assert_eq!(
            requested.field("target_rate_bits"),
            Some(u64::from(target_rate.to_bits()))
        );
        let revision = requested
            .field("request_revision")
            .expect("request revision");
        for _ in 0..256 {
            capture.pull(&cancel.token());
        }
        assert!(
            trace
                .events_of("rate_applied")
                .iter()
                .any(|event| event.field("request_revision") == Some(revision)),
            "the final revision is applied during continuous output"
        );
        let consumed = trace.events_of("pcm_consumed");
        let new_start = consumed
            .iter()
            .find(|event| event.field("render_revision") == Some(revision))
            .and_then(|event| event.field("output_start"))
            .expect("the final rate revision reaches presented PCM without pause/play");
        let onset = first_target_onset(&capture.samples, command_frame, target_tone)
            .expect("the public setter changes the actual tone");
        let command_frame_u64 = u64::try_from(command_frame).expect("command frame fits u64");
        let onset_frame = u64::try_from(command_frame + onset).expect("onset fits u64");
        assert_rate_response(command_frame_u64, backlog, new_start, onset_frame);
        let spans = consumed
            .iter()
            .filter_map(|event| Some((event.field("output_start")?, event.field("output_end")?)))
            .collect::<Vec<_>>();
        assert_eq!(
            unrendered_frames(
                &spans,
                command_frame_u64,
                onset_frame + u64::try_from(TARGET_WINDOW_FRAMES).expect("window fits u64")
            ),
            0,
            "response observation cannot cross zero-filled output"
        );
        assert!(
            consumed
                .iter()
                .filter(|event| event
                    .field("output_start")
                    .is_some_and(|start| start >= new_start))
                .all(|event| event.field("render_revision") == Some(revision)),
            "older completions cannot replace the latest rate"
        );
        let tail = &capture.samples
            [capture.samples.len() - TARGET_WINDOW_FRAMES * usize::from(CHANNELS)..];
        assert!(
            tone_is_dominant(tail, target_tone),
            "the latest rate remains audible"
        );
        let expected_source_end = f64::from(
            u32::try_from(
                consumed
                    .iter()
                    .filter_map(|event| event.field("source_end"))
                    .max()
                    .expect("consumed PCM carries source_end"),
            )
            .expect("source_end fits u32"),
        ) / f64::from(SAMPLE_RATE);
        let after = player.current_time();
        assert!(
            (after - expected_source_end).abs() <= 0.15,
            "public current_time must track source advancement: before={before:.3}, after={after:.3}, source_end={expected_source_end:.3}, target_rate={target_rate}"
        );
        assert!(
            after > before,
            "source time advances while playing: before={before:.3}, after={after:.3}"
        );
        drop(trace);
        drop(player);
    }
}

#[cfg(all(feature = "apple", target_vendor = "apple"))]
mod apple {
    use super::*;

    fn pulse_onsets(samples: &[f32], sample_rate: u32) -> Vec<usize> {
        let mut found = Vec::new();
        let refractory = usize::try_from(sample_rate / 8).expect("pulse refractory fits usize");
        for (index, block) in samples
            .chunks_exact(TARGET_WINDOW_FRAMES * usize::from(CHANNELS))
            .enumerate()
        {
            let frame = index * TARGET_WINDOW_FRAMES;
            if kithara_test_fixtures::signal::rate_response::signal_rms(block) >= 0.06
                && found.last().is_none_or(|last| frame - last >= refractory)
            {
                found.push(frame);
            }
        }
        found
    }

    #[kithara::test(timeout(Heavy))]
    #[case::stereo44k1_faster(44_100, false, 2.0, false)]
    #[case::stereo44k1_slower(44_100, false, 0.5, false)]
    #[case::stereo44k1_latest(44_100, false, 2.0, true)]
    #[case::mono44k1_faster(44_100, true, 2.0, false)]
    #[case::mono44k1_slower_latest(44_100, true, 0.5, true)]
    #[case::stereo48k_faster_latest(48_000, false, 2.0, true)]
    #[case::stereo48k_slower(48_000, false, 0.5, false)]
    #[case::mono48k_faster(48_000, true, 2.0, false)]
    #[case::mono48k_slower_latest(48_000, true, 0.5, true)]
    fn public_playing_rate_changes_tempo_with_apple_keylock(
        #[case] sample_rate: u32,
        #[case] mono: bool,
        #[case] target_rate: f32,
        #[case] burst: bool,
    ) {
        use kithara_test_fixtures::assets::{
            rhythm_wav_deck_b_120bpm_44k1, rhythm_wav_deck_b_120bpm_48k,
            rhythm_wav_mono_120bpm_44k1, rhythm_wav_mono_120bpm_48k,
        };
        let source = match (sample_rate, mono) {
            (44_100, false) => rhythm_wav_deck_b_120bpm_44k1(),
            (44_100, true) => rhythm_wav_mono_120bpm_44k1(),
            (48_000, false) => rhythm_wav_deck_b_120bpm_48k(),
            (48_000, true) => rhythm_wav_mono_120bpm_48k(),
            _ => panic!("unsupported fixture case"),
        }
        .path()
        .expect("registered rhythmic source");
        use kithara::{host::HostSettings, warp::StretchKind};
        use kithara_test_fixtures::signal::{
            deinterleave_left, goertzel_magnitude, rate_response::unrendered_frames,
        };

        assert_eq!(
            kithara::warp::WarpConfig::builder().build().backend(),
            StretchKind::Signalsmith
        );
        crate::mock::offline_with_settings(
            HostSettings::builder()
                .sample_rate(std::num::NonZeroU32::new(sample_rate).expect("sample rate"))
                .build(),
        );
        let player =
            AudioPlayer::new(FfiPlayerConfig::for_test()).expect("public Apple FFI player");
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(
            source.to_str().expect("UTF-8 fixture path"),
        ));
        player.append(item.clone()).expect("append the public item");
        player
            .select(&item, FfiTransition::Cut)
            .expect("select the public item");
        player.play();
        let cancel = CancelScope::new(None);
        let trace = usdt::scope();
        let mut capture = Capture::default();
        let frames_per_poll = usize::try_from(
            u128::from(sample_rate) * kithara_test_utils::wait::POLL_TICK.as_millis() / 1_000,
        )
        .expect("poll frames fit usize");
        let callbacks_per_poll = frames_per_poll.div_ceil(CALLBACK_FRAMES);
        wait_until_blocking(
            Duration::from_secs(10),
            "initial rhythmic FFI output",
            || {
                for _ in 0..callbacks_per_poll {
                    capture.pull(&cancel.token());
                }
                pulse_onsets(&capture.samples, sample_rate).len() >= 3
            },
        )
        .unwrap_or_else(|error| {
            panic!(
                "precondition: {error}; frames={}, onsets={:?}, status={:?}",
                capture.frames,
                pulse_onsets(&capture.samples, sample_rate),
                player.snapshot()
            )
        });
        let original = pulse_onsets(&capture.samples, sample_rate);
        let response_budget = usize::try_from(sample_rate / 100).expect("10 ms frame budget");
        let beat_frames = usize::try_from(sample_rate / 2).expect("120 BPM period");
        for pair in original.windows(2) {
            assert!(pair[1].abs_diff(pair[0] + beat_frames) <= response_budget);
        }
        let command_frame = capture.samples.len() / usize::from(CHANNELS);
        let before_source_end = f64::from(
            u32::try_from(
                trace
                    .events_of("pcm_consumed")
                    .iter()
                    .filter_map(|event| event.field("source_end"))
                    .max()
                    .expect("pre-command consumed PCM carries source_end"),
            )
            .expect("source_end fits u32"),
        ) / f64::from(sample_rate);
        let before_time = player.current_time();
        assert!(
            (before_time - before_source_end).abs() <= 0.15,
            "initial public current_time must track 1x source clock: current_time={before_time:.3}, source_end={before_source_end:.3}"
        );
        if burst {
            for rate in [1.5, 0.75] {
                player.set_playing_rate(rate).expect("accept a public rate");
            }
        }
        player
            .set_playing_rate(target_rate)
            .expect("accept the final public rate");
        let presented_end = trace
            .events_of("pcm_consumed")
            .iter()
            .filter_map(|event| event.field("output_end"))
            .max()
            .expect("pre-command presented PCM carries output_end");
        let requested = trace
            .events_of("rate_requested")
            .last()
            .copied()
            .expect("public rate request");
        assert_eq!(
            requested.field("target_rate_bits"),
            Some(u64::from(target_rate.to_bits()))
        );
        let revision = requested
            .field("request_revision")
            .expect("request revision");
        wait_until_blocking(
            Duration::from_secs(10),
            "Apple rate revision reaches PCM",
            || {
                for _ in 0..callbacks_per_poll {
                    capture.pull(&cancel.token());
                }
                trace
                    .events_of("pcm_consumed")
                    .iter()
                    .any(|event| event.field("render_revision") == Some(revision))
            },
        )
        .expect("the final Apple rate reaches PCM without pause/play");
        let consumed = trace.events_of("pcm_consumed");
        let first = consumed
            .iter()
            .find(|event| event.field("render_revision") == Some(revision))
            .expect("the final Apple rate reaches PCM without pause/play");
        let new_start = usize::try_from(first.field("output_start").expect("presented start"))
            .expect("frame fits");
        let backlog = usize::try_from(presented_end)
            .expect("presented end fits usize")
            .saturating_sub(command_frame);
        let max_command_response = backlog + response_budget;
        assert!(
            new_start <= command_frame + max_command_response,
            "Apple rate revision took too long to reach PCM: command_frame={command_frame}, new_start={new_start}, backlog={backlog}, budget={max_command_response}"
        );
        let period = if target_rate < 1.0 {
            beat_frames * 2
        } else {
            beat_frames / 2
        };
        let end = new_start + period * 4;
        wait_until_blocking(
            Duration::from_secs(10),
            "Apple keylock post-change beats",
            || {
                for _ in 0..callbacks_per_poll {
                    capture.pull(&cancel.token());
                }
                capture.samples.len() / usize::from(CHANNELS) >= end
            },
        )
        .expect("post-change rhythmic FFI output renders");
        let consumed = trace.events_of("pcm_consumed");
        let spans = consumed
            .iter()
            .filter_map(|event| Some((event.field("output_start")?, event.field("output_end")?)))
            .collect::<Vec<_>>();
        assert_eq!(
            unrendered_frames(
                &spans,
                u64::try_from(command_frame).expect("command frame fits"),
                u64::try_from(end).expect("end fits")
            ),
            0,
            "tempo observation cannot cross zero-filled output"
        );
        let onsets = pulse_onsets(&capture.samples, sample_rate);
        let settled = onsets
            .iter()
            .copied()
            .filter(|frame| *frame >= new_start + response_budget)
            .collect::<Vec<_>>();
        assert!(
            settled.len() >= 3,
            "the new rate must render physical beats: {settled:?}"
        );
        let first_physical = settled[0];
        assert!(
            first_physical <= new_start + period + response_budget,
            "PCM beat must change timely after the revision starts: new_start={new_start}, first_onset={first_physical}, period={period}"
        );
        for pair in settled.windows(2) {
            assert!(
                pair[1].abs_diff(pair[0] + period) <= response_budget,
                "public rate {target_rate}: PCM beat interval {} differs from {period}; revision={revision}, new_start={new_start}, onsets={settled:?}",
                pair[1] - pair[0]
            );
        }
        let mut matched = 0;
        for marker in (beat_frames
            ..usize::try_from(sample_rate).expect("sample rate fits usize") * 12)
            .step_by(beat_frames)
        {
            let marker = u64::try_from(marker).expect("marker fits");
            let span = consumed.iter().find(|event| {
                event.field("render_revision") == Some(revision)
                    && event
                        .field("source_start")
                        .is_some_and(|start| start <= marker)
                    && event.field("source_end").is_some_and(|end| marker < end)
            });
            let Some(span) = span else { continue };
            let (source_start, source_end) = (
                span.field("source_start").expect("source start"),
                span.field("source_end").expect("source end"),
            );
            let (output_start, output_end) = (
                span.field("output_start").expect("output start"),
                span.field("output_end").expect("output end"),
            );
            let expected = output_start
                + (marker - source_start) * (output_end - output_start)
                    / (source_end - source_start);
            let expected = usize::try_from(expected).expect("expected frame fits");
            if expected < new_start + response_budget || expected + TARGET_WINDOW_FRAMES >= end {
                continue;
            }
            assert!(
                settled
                    .iter()
                    .any(|actual| actual.abs_diff(expected) <= response_budget),
                "physical beat must follow the new source clock: expected={expected}, onsets={settled:?}, revision={revision}"
            );
            matched += 1;
        }
        assert!(
            matched >= 3,
            "presented source spans identify at least three beats"
        );
        let samples = deinterleave_left(
            &capture.samples[(new_start + response_budget) * usize::from(CHANNELS)
                ..end * usize::from(CHANNELS)],
            usize::from(CHANNELS),
        );
        let held = goertzel_magnitude(&samples, 880.0, sample_rate);
        let shifted = goertzel_magnitude(&samples, 880.0 * f64::from(target_rate), sample_rate);
        assert!(
            held > shifted * 8.0,
            "Apple keylock must preserve pitch: held={held}, repitch={shifted}"
        );
        let after_source_end = f64::from(
            u32::try_from(
                consumed
                    .iter()
                    .filter_map(|event| event.field("source_end"))
                    .max()
                    .expect("post-change consumed PCM carries source_end"),
            )
            .expect("source_end fits u32"),
        ) / f64::from(sample_rate);
        let after_time = player.current_time();
        assert!(
            (after_time - after_source_end).abs() <= 0.15,
            "public current_time must track source clock at rate {target_rate}: current_time={after_time:.3}, source_end={after_source_end:.3}"
        );
        let source_delta = after_source_end - before_source_end;
        let time_delta = after_time - before_time;
        assert!(
            (time_delta - source_delta).abs() <= 0.2,
            "public current_time delta must match source advancement at rate {target_rate}: time_delta={time_delta:.3}, source_delta={source_delta:.3}"
        );
        assert!(
            consumed
                .iter()
                .filter(|event| event
                    .field("output_start")
                    .is_some_and(|start| start >= u64::try_from(new_start).expect("start fits")))
                .all(|event| event.field("render_revision") == Some(revision)),
            "older completions cannot replace the latest rate"
        );
        drop(trace);
        drop(player);
    }
}
