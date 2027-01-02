#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use std::num::{NonZeroU32, NonZeroUsize};

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use kithara_bufpool::{HasPool, OverallBudget, PoolConfig, PoolKey, PoolRegion, PoolSlot};
use kithara_dsp::{
    append_interleaved_typed,
    curve::CurveShape,
    deinterleave_typed_into_at,
    delay::TypedDelay,
    fade::{self, FadeCurve},
    filter::{
        Biquad, Coefficients, Crossover, FilterError, Hertz, Response, StateVariableFilter, Type,
        TypedFilter,
    },
    interleave_typed_into,
    interp::{
        InterpError, Interpolation, RateRamp, interpolate, interpolate_frame, weighted_frames,
    },
    pcm::{self, BinaryGain, PcmError, Store},
    permute_typed_channels, window,
};
use kithara_sample::{Bounded, I24, IntOffset, RatioBound, Sample, SampleRepr, SampleSlice, U24};
use kithara_signal::{
    AudioSpec, ChannelLayout, FrameCount, Interleaved, InterleavedView, Planar, PlanarBuffer,
};
use kithara_test_utils::{bufpool::pools, kithara};

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

#[kithara::test(native)]
fn one_pole_process_and_reset_never_allocate() {
    let mut filter = kithara_dsp::filter::OnePoleLowPass::<8>::new(0.875).unwrap();
    let mut planes: [Vec<f32>; 8] = std::array::from_fn(|_| vec![0.25; 513]);
    assert_no_alloc(|| {
        for frames in [0, 1, 7, 255, 256, 257, 513] {
            filter.retune(0.4).unwrap();
            filter.process(&mut planes, 0..frames).unwrap();
        }
        filter.reset();
        filter.process(&mut planes, 0..513).unwrap();
    });
    assert!(planes.iter().flatten().all(|sample| sample.is_finite()));
}

const FRAMES: usize = 1024;

#[kithara::test(native)]
fn typed_layout_operations_reuse_preallocated_signal_storage() {
    let spec = AudioSpec::stereo(NonZeroU32::new(48_000).unwrap());
    let input = [0.25; 16];
    let source = InterleavedView::new(&input, spec, FrameCount::new(8)).unwrap();
    let mut planar = PlanarBuffer::new(&pools(), spec, FrameCount::new(8)).unwrap();
    let mut output = [0.0; 16];
    let mut left = [0.0; 8];
    let mut right = [0.0; 8];
    assert_no_alloc(|| {
        planar.clear();
        kithara_dsp::append_interleaved(&mut planar, source).unwrap();
        kithara_dsp::interleave_into(planar.view(), &mut output).unwrap();
        kithara_dsp::deinterleave_channels_into_at(source, &mut [&mut left, &mut right], 0)
            .unwrap();
    });
    assert_eq!(output, input);
    assert_eq!(left, [0.25; 8]);
    assert_eq!(right, [0.25; 8]);
}

const TWO: NonZeroUsize = NonZeroUsize::MIN.saturating_add(1);
const SIX: NonZeroUsize = NonZeroUsize::MIN.saturating_add(5);
const TWELVE: NonZeroUsize = NonZeroUsize::MIN.saturating_add(11);
const CHANNELS_TO_TWELVE: [NonZeroUsize; 4] = [NonZeroUsize::MIN, TWO, SIX, TWELVE];
const PLANE: NonZeroUsize = NonZeroUsize::MIN.saturating_add(FRAMES + 7);
const WINDOW: NonZeroUsize = NonZeroUsize::MIN.saturating_add(299);

#[kithara::test(native)]
fn source_frame_operations_never_allocate() {
    let samples = [0.25; 6 * 33];
    let offsets = std::array::from_fn::<_, 33, _>(|tap| tap * 6);
    let weights = [0.125; 33];
    let mut interpolated = [7.0; 6];
    let mut weighted = [7.0; 6];
    assert_no_alloc(|| {
        for channels in [1, 2, 4, 6] {
            for fraction in [0.0, 0.5, 1.0_f64.next_down()] {
                assert_eq!(
                    interpolate_frame(
                        &samples[..channels],
                        &samples[6..6 + channels],
                        fraction,
                        &mut interpolated
                    ),
                    channels
                );
            }
            weighted_frames(&samples, &offsets, &weights, channels, &mut weighted)
                .expect("resolved taps");
            assert_eq!(
                weighted_frames(&samples, &[usize::MAX], &[1.0], channels, &mut weighted),
                Err(InterpError::InvalidShape)
            );
        }
    });
}

#[kithara::test(native)]
fn layout_and_sanitize_never_allocate() {
    let mut restored = vec![vec![0.25_f32; FRAMES]; SIX.get()];
    let stereo = vec![0.0_f32; TWO.get() * FRAMES];
    let mut six = vec![0.0_f32; SIX.get() * FRAMES];
    assert_no_alloc(|| {
        kithara_dsp::deinterleave_variable(&stereo, NonZeroUsize::MIN, &mut restored, 0..FRAMES);
        kithara_dsp::deinterleave_variable(&stereo, TWO, &mut restored, 0..FRAMES);
        kithara_dsp::deinterleave_variable(&six, SIX, &mut restored, 0..FRAMES);
        kithara_dsp::sanitize(&mut six);
    });
}

#[kithara::test(native)]
fn channel_major_layout_never_allocates_at_any_channel_count() {
    let counts = CHANNELS_TO_TWELVE;
    let mut planes = counts.map(|channels| {
        let spec = AudioSpec::new(
            ChannelLayout::unspecified(u16::try_from(channels.get()).unwrap()),
            NonZeroU32::MIN,
        );
        let mut buffer = PlanarBuffer::new(&pools(), spec, FrameCount::new(PLANE.get())).unwrap();
        buffer.as_samples_mut().fill(0.25);
        buffer
    });
    let mut interleaved = vec![0.0_f32; TWELVE.get() * FRAMES];
    assert_no_alloc(|| {
        for (channels, planar) in counts.into_iter().zip(&mut planes) {
            kithara_dsp::interleave_into(
                planar.view().range(3..3 + FRAMES).unwrap(),
                &mut interleaved,
            )
            .unwrap();
            kithara_dsp::deinterleave_channel_major(
                &interleaved,
                channels,
                planar.as_samples_mut(),
                PLANE,
                3..3 + FRAMES,
            );
        }
    });
}

#[kithara::test(native)]
fn biquad_never_allocates_after_construction() {
    let four = NonZeroUsize::MIN.saturating_add(3);
    let mut filter = Biquad::new(TWO, four).expect("filter builds");
    let mut lookahead = Biquad::new(TWO, four).expect("filter builds");
    let low_pass = Coefficients::from_params(
        Type::LowPass,
        Hertz::from_hz(48_000.0).expect("positive rate"),
        Hertz::from_hz(4_000.0).expect("positive cutoff"),
        std::f64::consts::FRAC_1_SQRT_2,
    )
    .expect("valid low-pass");
    let mut planes = vec![vec![0.25_f32; FRAMES]; TWO.get()];
    let mut window =
        Biquad::new(NonZeroUsize::MIN.saturating_add(7), TWO).expect("eight window lanes");
    let mut window_samples = vec![0.25_f32; FRAMES * 8];
    assert_no_alloc(|| {
        window
            .process_window(&mut window_samples, 0..FRAMES)
            .expect("finite window");
        for section in 0..four.get() {
            filter.retune(section, low_pass).expect("section in range");
            filter
                .retune_plane(1, section, low_pass)
                .expect("plane in range");
            lookahead
                .retune(section, low_pass)
                .expect("section in range");
        }
        filter.settle(&[0.25, 0.25]).expect("one level per channel");
        filter
            .process(&mut planes, 0..FRAMES / 2)
            .expect("shape matches");
        lookahead.copy_state(&filter).expect("same shape");
        filter.reset();
        lookahead
            .process(&mut planes, FRAMES / 2..FRAMES)
            .expect("shape matches");
        for plane in &mut planes {
            plane.fill(0.0);
        }
        filter
            .process(&mut planes, 0..FRAMES)
            .expect("shape matches");
        for plane in &mut planes {
            plane.fill(0.0);
        }
        filter
            .process(&mut planes, 0..FRAMES)
            .expect("silence resets");
    });
}

#[kithara::test(native)]
fn state_variable_filter_construction_and_processing_never_allocate() {
    let mut filter = assert_no_alloc(StateVariableFilter::<2>::new);
    let cutoffs: Vec<_> = (0..FRAMES)
        .map(|frame| 200.0 + 4.0 * f64::from(u16::try_from(frame).expect("frame")))
        .collect();
    let rate = NonZeroU32::new(48_000).expect("nonzero rate");
    let mut planes = vec![vec![0.25_f32; FRAMES]; 2];
    assert_no_alloc(|| {
        filter
            .process(
                &mut planes,
                0..FRAMES,
                &cutoffs,
                rate,
                1.0,
                Response::LowPass,
            )
            .expect("shape matches");
        filter.reset();
        filter
            .process(
                &mut planes,
                0..FRAMES,
                &cutoffs,
                rate,
                1.0,
                Response::HighPass,
            )
            .expect("shape matches");
    });
}

#[kithara::test(native)]
fn crossover_split_reset_and_retune_never_allocate() {
    let rate = Hertz::from_hz(48_000.0).expect("positive rate");
    let retuned_rate = Hertz::from_hz(96_000.0).expect("positive rate");
    let invalid_rate = Hertz::from_dt(f64::INFINITY).expect("zero rate from public Hz constructor");
    let input = [[0.25; 128], [-0.125; 128]];
    let input = input.each_ref().map(<[f32; 128]>::as_slice);
    for frequencies in [
        &[][..],
        &[200.0][..],
        &[
            100.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 6_000.0, 9_000.0, 12_000.0,
        ][..],
    ] {
        let cutoffs: Vec<_> = frequencies
            .iter()
            .map(|&frequency| Hertz::from_hz(frequency).expect("positive cutoff"))
            .collect();
        let mut filter = Crossover::new(TWO, &cutoffs, rate).expect("valid design");
        let mut output = std::array::from_fn::<_, 2, _>(|_| vec![0.0; 128 * (cutoffs.len() + 1)]);
        let mut bands = output.each_mut().map(Vec::as_mut_slice);
        assert_no_alloc(|| {
            assert_eq!(filter.split(&input, &mut bands), 128);
            assert_eq!(
                filter.update_sample_rate(invalid_rate),
                Err(FilterError::Parameters)
            );
            filter.reset();
            filter
                .update_sample_rate(retuned_rate)
                .expect("valid design");
            assert_eq!(filter.split(&input, &mut bands), 128);
        });
    }
}

#[kithara::test(native)]
fn rate_ramp_positions_never_allocate() {
    let hold = RateRamp::hold(1.25);
    let rising = RateRamp::new(1.0, 1.5, NonZeroU32::MIN.saturating_add(23));
    let falling = RateRamp::new(1.5, 1.0, NonZeroU32::MIN.saturating_add(23));
    let mut output = vec![0.0_f32; FRAMES];
    assert_no_alloc(|| {
        assert_eq!(hold.positions(0.0, 8.0, &mut output), 7);
        rising.positions(0.0, f64::INFINITY, &mut output);
        falling.positions(0.0, f64::INFINITY, &mut output);
        assert_eq!(hold.positions(0.0, 0.0, &mut output), 0);
    });
}

#[kithara::test(native)]
fn interpolation_never_allocates() {
    let window = vec![0.25_f32; FRAMES + 4];
    let positions: Vec<f32> = std::iter::successors(Some(1.5_f32), |position| Some(position + 1.0))
        .take(FRAMES - 1)
        .collect();
    let mut output = vec![0.0_f32; FRAMES];
    assert_no_alloc(|| {
        for method in [
            Interpolation::Linear,
            Interpolation::Quadratic,
            Interpolation::Hermite,
            Interpolation::Watte,
        ] {
            assert_eq!(
                interpolate(method, &window, &positions, &mut output),
                Ok(FRAMES - 1)
            );
        }
        assert_eq!(
            interpolate(Interpolation::Linear, &window, &[f32::NAN], &mut output),
            Err(InterpError::OutOfWindow)
        );
    });
}

#[kithara::test(native)]
fn parameter_curves_never_allocate() {
    let shapes = [
        CurveShape::HOLD,
        CurveShape::LINEAR,
        CurveShape::cubic(0.2, 0.6).expect("bounded handles"),
    ];
    let mut positions = vec![0.5_f64; 513];
    assert_no_alloc(|| {
        for shape in shapes {
            for frames in [0, 1, 13, 513] {
                let values = positions.get_mut(..frames).expect("prepared positions");
                shape.process(values, [0.75, 0.25]);
            }
        }
    });
}

#[kithara::test(native)]
fn sum_squares_never_allocates() {
    let samples = vec![0.25_f32; FRAMES];
    assert_no_alloc(|| {
        assert_eq!(
            kithara_dsp::sum_squares(&samples).to_bits(),
            64.0_f32.to_bits()
        );
    });
}

#[kithara::test(native)]
fn elementwise_kernels_and_fade_gains_never_allocate() {
    let input = vec![0.25_f32; FRAMES];
    let mut acc = vec![0.0_f32; FRAMES];
    let mut positions = vec![0.0_f32; FRAMES];
    let mut outgoing = vec![0.0_f32; FRAMES];
    let mut incoming = vec![0.0_f32; FRAMES];
    assert_no_alloc(|| {
        assert_eq!(kithara_dsp::ramp(&mut positions, 0.0, 1.0), FRAMES);
        assert_eq!(kithara_dsp::div(&mut positions, 1_023.0), FRAMES);
        assert_eq!(kithara_dsp::scale_in_place(&mut acc, -0.75), FRAMES);
        assert_eq!(kithara_dsp::affine(&mut acc, 0.5, 0.25), FRAMES);
        assert_eq!(kithara_dsp::sub(&mut acc, &input), FRAMES);
        assert_eq!(kithara_dsp::scale_add(&input, 0.5, &mut acc), FRAMES);
        assert_eq!(kithara_dsp::mul_add(&input, &input, &mut acc), FRAMES);
        assert_eq!(kithara_dsp::add(&input, &mut acc), FRAMES);
        for channels in [NonZeroUsize::MIN, TWO, SIX] {
            assert_eq!(
                kithara_dsp::crossfade_linear(&input, &mut acc, channels, 1, FRAMES),
                FRAMES / channels
            );
        }
        assert_eq!(kithara_dsp::multiply_in_place(&mut acc, &input), FRAMES);
        assert_eq!(kithara_dsp::scale_in_place(&mut acc[..1], -0.75), 1);
        assert_eq!(kithara_dsp::scale_in_place(&mut acc[..3], -0.75), 3);
        assert_eq!(kithara_dsp::multiply_in_place(&mut acc[..1], &input), 1);
        assert_eq!(kithara_dsp::multiply_in_place(&mut acc, &input[..1]), 1);
        for curve in [
            FadeCurve::EqualPower3dB,
            FadeCurve::EqualPower6dB,
            FadeCurve::SquareRoot,
            FadeCurve::Linear,
        ] {
            assert_eq!(
                fade::gains(curve, &positions, &mut outgoing, &mut incoming),
                FRAMES
            );
            for frame in [0, FRAMES / 2, FRAMES - 1] {
                let (a, b) = fade::gains_at(curve, positions[frame]);
                assert_eq!(a.to_bits(), outgoing[frame].to_bits());
                assert_eq!(b.to_bits(), incoming[frame].to_bits());
            }
        }
    });
}

#[kithara::test(native)]
fn downmix_never_allocates_at_any_channel_count() {
    let interleaved = vec![0.25_f32; TWELVE.get() * FRAMES];
    let mut mono = vec![0.0_f32; FRAMES];
    assert_no_alloc(|| {
        for channels in CHANNELS_TO_TWELVE {
            assert_eq!(
                kithara_dsp::downmix(&interleaved, channels, &mut mono),
                FRAMES
            );
        }
    });
}

#[kithara::test(native)]
fn minimum_window_process_set_len_and_reset_never_allocate() {
    let mut window = kithara_dsp::envelope::MinimumWindow::new(WINDOW, &pools())
        .expect("the older targets fit the region");
    let mut targets = [0.0_f32; FRAMES];
    assert_no_alloc(|| {
        for frames in [
            FRAMES,
            0,
            1,
            WINDOW.get() - 2,
            WINDOW.get() - 1,
            WINDOW.get(),
            FRAMES,
        ] {
            let ascending = std::iter::successors(Some(0.0_f32), |value| Some(value + 1.0));
            for (target, value) in targets.iter_mut().zip(ascending) {
                *target = value;
            }
            assert_eq!(window.process(&mut targets[..frames]), frames);
        }
        window.reset();
        window
            .set_len(NonZeroUsize::MIN)
            .expect("one target fits every window");
        assert_eq!(window.process(&mut targets), FRAMES);
        window
            .set_len(WINDOW)
            .expect("the capacity fits its own window");
        assert_eq!(window.process(&mut targets), FRAMES);
    });
}

#[kithara::test(native)]
fn delay_reads_writes_and_reset_never_allocate() {
    let mut line = kithara_dsp::delay::DelayLine::new(TWO, PLANE, &pools()).expect("line fits");
    let integer = line.tap(512.0).expect("tap in range");
    let fractional = line.tap(300.5).expect("tap in range");
    let input = vec![vec![0.25_f32; FRAMES]; TWO.get()];
    let mut output = vec![0.0_f32; 256];
    assert_no_alloc(|| {
        for _ in 0..4 {
            line.write(&input, 0..FRAMES)
                .expect("planes cover the block");
            for channel in 0..TWO.get() {
                line.read(channel, integer, &mut output)
                    .expect("span within delay");
                line.read(channel, fractional, &mut output)
                    .expect("span within delay");
            }
        }
        line.reset();
    });
    assert!(output.iter().all(|sample| *sample == 0.25));
}

#[kithara::test(native)]
fn modulated_delay_and_sine_never_allocate() {
    let mut line = kithara_dsp::delay::DelayLine::new(TWO, PLANE, &pools()).expect("line fits");
    let input = vec![vec![0.25_f32; FRAMES]; TWO.get()];
    line.write(&input, 0..FRAMES)
        .expect("planes cover the block");
    let delays: Vec<f64> = (0..128)
        .map(|i| 128.5 + f64::from(u16::try_from(i).expect("small index")))
        .collect();
    let phases: [f64; 128] =
        std::array::from_fn(|i| f64::from(u16::try_from(i).expect("small index")) * 0.125);
    let mut sines = [0.0_f64; 128];
    let mut output = [0.0_f32; 128];
    assert_no_alloc(|| {
        for size in [0, 1, 17, 128] {
            assert_eq!(
                kithara_dsp::sine_f64(&phases[..size], &mut sines[..size]),
                size
            );
        }
        for len in [0, 1, 15, 16, 17, 128] {
            line.read_modulated(0, &delays[..len], &mut output[..len])
                .expect("delays match");
            line.read_modulated(1, &delays[..len], &mut output[..len])
                .expect("delays match");
        }
        assert_eq!(
            line.read_modulated(0, &[f64::NAN], &mut output[..1]),
            Err(kithara_dsp::delay::DelayError::OutOfRange)
        );
    });
}

#[kithara::test(native)]
fn diffuser_process_and_reset_never_allocate() {
    let line = kithara_dsp::delay::DelayLine::new(TWO, PLANE, &pools()).expect("line fits");
    let mut section = kithara_dsp::delay::DelayDiffuser::<2>::new(line, 0.5).unwrap();
    let mut left = [0.125; FRAMES];
    let mut right = [-0.25; FRAMES];
    assert_no_alloc(|| {
        for range in [0..0, 0..1, 1..513, 513..FRAMES, 0..FRAMES] {
            section
                .process(&mut [&mut left[..], &mut right[..]], range)
                .unwrap();
        }
        section.reset();
        section
            .process(&mut [&mut left[..], &mut right[..]], 0..FRAMES)
            .unwrap();
    });
    assert!(left.iter().chain(&right).all(|sample| sample.is_finite()));
}

#[kithara::test(native)]
fn fir_history_peak_linking_and_envelope_never_allocate() {
    let mut detector = kithara_dsp::filter::Fir::<17, 7, 2, 9>::new([[0.125; 17]; 7]);
    let mut envelope = kithara_dsp::envelope::AttackRelease::new(0.999);
    let mut left = [2.0; 600];
    let mut right = [-2.0; 607];
    let mut peaks = [0.0; 600];
    let mut linked = peaks;
    assert_no_alloc(|| {
        for frames in [600, 1, 0, 7, 255, 256, 257, 1, 0, 600] {
            detector.begin_block(&[&mut left[..frames], &mut right[..frames + 7]], 0.98);
            linked.fill(0.0);
            assert_eq!(
                detector.process(0, &left[..frames], &left[..frames], &mut peaks[..frames]),
                frames
            );
            assert_eq!(
                kithara_dsp::envelope::PeakHold::link(&peaks[..frames], &mut linked[..frames]),
                frames
            );
            assert_eq!(
                detector.process(
                    1,
                    &right[..frames + 7],
                    &right[..frames],
                    &mut peaks[..frames]
                ),
                frames
            );
            assert_eq!(
                kithara_dsp::envelope::PeakHold::link(&peaks[..frames], &mut linked[..frames]),
                frames
            );
            for target in &mut linked[..frames] {
                *target = if *target > 0.98 { 0.98 / *target } else { 1.0 };
            }
            assert_eq!(envelope.process(&mut linked[..frames]), frames);
            kithara_dsp::multiply_in_place(&mut left[..frames], &linked[..frames]);
            kithara_dsp::multiply_in_place(&mut right[..frames], &linked[..frames]);
        }
        detector.reset();
        envelope.reset();
    });
}

#[kithara::test(native)]
fn pcm16_conversions_never_allocate() {
    let bytes = [0x81; 131];
    let mut decoded = [7.0; 67];
    let mut encoded = [123; 67];
    assert_no_alloc(|| {
        for len in 0..=bytes.len() {
            let count = kithara_dsp::pcm16le_to_f32(&bytes[..len], &mut decoded);
            assert_eq!(count, len / 2);
            assert_eq!(
                kithara_dsp::f32_to_pcm16(&decoded[..count], &mut encoded),
                count
            );
        }
    });
    assert_eq!(&decoded[65..], &[7.0; 2]);
    assert_eq!(&encoded[65..], &[123; 2]);
}

#[kithara::test(native)]
fn centred_window_operations_never_allocate() {
    let input: Vec<f32> = (0..300_u16)
        .map(|index| f32::from(index % 251) - 100.0)
        .collect();
    let mut sums = [7.0; 37];
    let mut maxima = [7.0; 37];
    assert_no_alloc(|| {
        for half in [0, 8, 40] {
            for first in [0, 1, 37, 290, 300, usize::MAX] {
                window::centred_sums(&input, half, first, &mut sums);
                window::centred_maxima(&input, half, first, &mut maxima);
            }
        }
    });
}

#[cfg(feature = "spectrum")]
mod spectrum {
    use kithara_dsp::spectrum::{Autocorrelation, Fft, FftLen, ShortTime, prediction_difference};

    use super::{FRAMES, NonZeroUsize, assert_no_alloc, kithara, pools};

    const LAGS: NonZeroUsize = NonZeroUsize::MIN.saturating_add(511);

    #[kithara::test(native)]
    fn spectrum_never_allocates_after_construction() {
        let fft =
            Fft::new(FftLen::new(FRAMES).expect("1024 is an FFT length")).expect("the FFT builds");
        let mut spectrum = fft.spectrum(&pools()).expect("the planes fit the region");
        let frame = vec![0.25_f32; FRAMES];
        let mut restored = vec![0.0_f32; FRAMES];
        assert_no_alloc(|| {
            fft.forward(&frame, &mut spectrum).expect("the frame fits");
            fft.forward(&frame[..FRAMES / 2], &mut spectrum)
                .expect("a short frame fits");
            fft.inverse(&mut spectrum, &mut restored)
                .expect("the frame fits");
        });
    }

    #[kithara::test(native)]
    fn short_time_never_allocates_after_construction() {
        let fft =
            Fft::new(FftLen::new(FRAMES).expect("1024 is an FFT length")).expect("the FFT builds");
        let mut kernel = ShortTime::new(fft, &pools()).expect("the kernel fits the region");
        let input = vec![0.25_f32; FRAMES];
        let mut output = vec![0.0_f32; FRAMES];
        assert_no_alloc(|| {
            kernel
                .process(&input, &mut output, |_| {})
                .expect("equal block lengths");
            kernel
                .process(&input[..FRAMES / 2], &mut output[..FRAMES / 2], |planes| {
                    for sample in planes.into_iter().flatten() {
                        *sample *= 0.5;
                    }
                })
                .expect("equal block lengths");
            kernel
                .process(&input[..1], &mut output[..1], |_| {})
                .expect("equal block lengths");
            kernel.reset();
            kernel
                .process(&input, &mut output, |_| {})
                .expect("equal block lengths");
        });
        assert!(output.iter().all(|sample| sample.is_finite()));
    }

    #[kithara::test(native)]
    fn autocorrelation_never_allocates_after_construction() {
        let mut acf = Autocorrelation::new(LAGS, &pools()).expect("the padding fits the region");
        let frame = vec![0.25_f32; LAGS.get()];
        let mut output = vec![0.0_f32; LAGS.get()];
        assert_no_alloc(|| {
            assert_eq!(acf.process(&frame, &mut output), LAGS.get());
            assert_eq!(acf.process(&frame[..100], &mut output), LAGS.get());
        });
    }

    #[kithara::test(native)]
    fn spectral_prediction_never_allocates() {
        let re = vec![0.25; FRAMES / 2 + 1];
        let im = vec![-0.5; re.len()];
        let mut history: [Vec<f32>; 4] = std::array::from_fn(|_| vec![0.0; re.len()]);
        assert_no_alloc(|| {
            for _ in 0..3 {
                let total =
                    prediction_difference([&re, &im], history.each_mut().map(Vec::as_mut_slice));
                assert!(total.is_finite());
            }
        });
    }
}

#[kithara::test(native)]
fn pcm16_dither_preserves_state_without_allocations() {
    let input = [0.25 / 32768.0; 513];
    let mut output = [123; 516];
    let mut state = kithara_sample::TpdfDither::new(0);
    assert_no_alloc(|| {
        assert_eq!(
            kithara_dsp::f32_to_pcm16_dithered(&input, &mut output, &mut state),
            513
        );
    });
    assert_eq!(&output[..8], &[1, -1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(&output[513..], &[123; 3]);
    assert_eq!(state.state(), 0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(1026));
}

#[cfg(feature = "routes")]
mod pcm16_routes {
    use super::*;

    #[kithara::test(native)]
    fn each_available_pcm16_route_has_no_prepared_allocations() {
        let bytes = [0x81; 131];
        let input = [0.25; 65];
        let mut decoded = [7.0; 67];
        let mut encoded = [123; 67];
        for (_, decode) in kithara_dsp::routes::pcm16le_to_f32::routes() {
            decode(&bytes, &mut decoded);
            assert_no_alloc(|| {
                for len in 0..=bytes.len() {
                    assert_eq!(decode(&bytes[..len], &mut decoded), len / 2);
                }
            });
        }
        for (_, encode) in kithara_dsp::routes::f32_to_pcm16::routes() {
            encode(&input, &mut encoded);
            assert_no_alloc(|| {
                for len in 0..=input.len() {
                    assert_eq!(encode(&input[..len], &mut encoded), len);
                }
            });
        }
        assert_eq!(&decoded[65..], &[7.0; 2]);
        assert_eq!(&encoded[65..], &[123; 2]);
    }

    #[kithara::test(native)]
    fn each_available_typed_pcm_route_never_allocates() {
        use kithara_dsp::pcm::{Route, routes};

        let half = BinaryGain::try_new(1, 1).unwrap();
        let mut f32_buf = [Sample::<f32>::new(0.25).unwrap(); 33];
        let f32_src = f32_buf;
        let mut f64_buf = [Sample::<f64>::new(0.25).unwrap(); 33];
        let f64_src = f64_buf;
        let mut i16_buf = [Sample::<i16>::new(128).unwrap(); 33];
        let mut u16_buf = [Sample::<u16>::new(32_896).unwrap(); 33];
        let mut i24_buf = [Sample::<I24>::new(1_024).unwrap(); 33];
        let mut u24_buf = [Sample::<U24>::new((1 << 23) + 1_024).unwrap(); 33];
        let mut i32_buf = [Sample::<i32>::new(4_096).unwrap(); 33];
        let mut u32_buf = [Sample::<u32>::new(0x8000_1000).unwrap(); 33];
        let mut i64_buf = [Sample::<i64>::new(4_096).unwrap(); 17];
        assert_no_alloc(|| {
            for route in [Route::Scalar, Route::Simd, Route::Default] {
                for res in [
                    routes::scale_in_place(&mut f32_buf, 0.5, Store::Checked, route),
                    routes::add(&f32_src, &mut f32_buf, Store::Checked, route),
                    routes::scale_add(&f32_src, 0.5, &mut f32_buf, Store::Checked, route),
                    routes::scale_in_place(&mut f64_buf, 0.5, Store::Checked, route),
                    routes::add(&f64_src, &mut f64_buf, Store::Checked, route),
                    routes::scale_add(&f64_src, 0.5, &mut f64_buf, Store::Checked, route),
                    routes::scale_in_place(&mut i16_buf, half, Store::Saturating, route),
                    routes::scale_in_place(&mut u16_buf, half, Store::Saturating, route),
                    routes::scale_in_place(&mut i24_buf, half, Store::Saturating, route),
                    routes::scale_in_place(&mut u24_buf, half, Store::Saturating, route),
                    routes::scale_in_place(&mut i32_buf, half, Store::Saturating, route),
                    routes::scale_in_place(&mut u32_buf, half, Store::Saturating, route),
                    routes::scale_in_place(&mut i64_buf, half, Store::Saturating, route),
                ] {
                    if let Err(err) = res {
                        assert_eq!(route, Route::Simd);
                        assert_eq!(err, PcmError::SimdUnavailable);
                    }
                }
            }
        });
    }
}

#[kithara::test(native)]
fn typed_filter_and_delay_commit_retry_and_reset_never_allocate() {
    let channels = NonZeroUsize::new(2).unwrap();
    let block = NonZeroUsize::new(17).unwrap();
    let c = Coefficients {
        b0: 2.0,
        b1: 0.0,
        b2: 0.0,
        a1: -0.5,
        a2: 0.0,
    };
    let mut filter = TypedFilter::<i16>::new(channels, block, c).unwrap();
    let mut delay = TypedDelay::<i16>::new(channels, NonZeroUsize::new(3).unwrap(), block).unwrap();
    let mut planes: [_; 2] = std::array::from_fn(|_| vec![Sample::new(0_i16).unwrap(); 17]);
    assert_no_alloc(|| {
        filter.process(&mut planes, 0..17, Store::Checked).unwrap();
        delay
            .process(&mut planes, 0..17, 1.5, 0.5, Store::Checked)
            .unwrap();
        planes[1][16] = Sample::new(i16::MAX).unwrap();
        assert!(filter.process(&mut planes, 0..17, Store::Checked).is_err());
        planes[1][14] = Sample::new(i16::MAX).unwrap();
        planes[1][15] = Sample::new(i16::MAX).unwrap();
        assert!(
            delay
                .process(&mut planes, 0..17, 1.0, 0.9, Store::Checked)
                .is_err()
        );
        planes[1].fill(Sample::new(0).unwrap());
        filter.process(&mut planes, 0..17, Store::Checked).unwrap();
        delay
            .process(&mut planes, 0..17, 1.5, 0.0, Store::Checked)
            .unwrap();
        filter.reset();
        delay.reset();
    });
}

#[kithara::test(native)]
fn typed_first_order_and_wrapped_fractional_retry_use_prepared_storage() {
    let block = NonZeroUsize::new(33).unwrap();
    let mut low = TypedFilter::<f64>::one_pole(TWO, block, 0.875).unwrap();
    let mut all = TypedFilter::<f64>::all_pass(TWO, block, -0.5).unwrap();
    let mut working = [vec![0.25; 33], vec![-0.5; 33]];
    let mut line = TypedDelay::<i64>::new(TWO, SIX, block).unwrap();
    let zero = Sample::<i64>::silence().unwrap();
    let peak = Sample::<i64>::new(i64::MAX).unwrap();
    let mut planes = [vec![zero; 33], vec![zero; 33]];
    planes[1][30..32].fill(peak);
    assert_no_alloc(|| {
        low.settle_working(&[0.25, -0.5]).unwrap();
        low.process_working(&mut working, 0..33).unwrap();
        all.process_working(&mut working, 0..33).unwrap();
        assert!(
            line.process(&mut planes, 0..33, 1.5, 0.5, Store::Checked)
                .is_err()
        );
        planes[1][31] = zero;
        line.process(&mut planes, 0..33, 1.5, 0.5, Store::Checked)
            .unwrap();
        line.process(&mut planes, 0..33, 6.0, 0.0, Store::Checked)
            .unwrap();
    });
}

struct TypedPools<K: PoolKey>(PoolSlot<K>);

impl<K: PoolKey> HasPool<K> for TypedPools<K> {
    fn __slot(&self) -> &PoolSlot<K> {
        &self.0
    }
}

fn typed_pools<K: PoolKey>() -> PoolRegion<TypedPools<K>> {
    PoolRegion::__build(OverallBudget(64 * 1024), |c| {
        Ok(TypedPools(
            c.slot(PoolConfig::builder().max_buffers(8).build())?,
        ))
    })
    .expect("typed pool")
}

fn check_typed_layout_no_alloc<T: SampleRepr>(raws: [T::Raw; 6])
where
    Sample<T>: Send,
{
    let spec = AudioSpec::new(ChannelLayout::unspecified(3), NonZeroU32::MIN);
    let region = typed_pools();
    let mut planar = Planar::<T>::new(&region, spec, FrameCount::new(4)).expect("prepared planar");
    let samples = raws.map(|raw| Sample::<T>::new(raw).expect("valid fixture sample"));
    let zero = samples[0];
    let slice = SampleSlice::try_from_samples(&samples).expect("validated sample slice");
    let source = Interleaved::new(slice, spec, FrameCount::new(2)).expect("three-channel view");
    let mut out = [zero; 6];
    let mut short_out = [zero; 5];
    let mut planes = [[zero; 4]; 3];
    let mut short_planes = [[zero; 2]; 3];
    assert_no_alloc(|| {
        planar.clear();
        append_interleaved_typed(&mut planar, source).expect("matching channel count");
        interleave_typed_into(planar.view(), &mut out).expect("output fits");
        assert!(interleave_typed_into(planar.view(), &mut short_out).is_err());
        {
            let mut dest = planes.each_mut().map(<[Sample<T>; 4]>::as_mut_slice);
            deinterleave_typed_into_at(source, &mut dest, 1).expect("offset fits");
        }
        {
            let mut short_dest = short_planes.each_mut().map(<[Sample<T>; 2]>::as_mut_slice);
            assert!(deinterleave_typed_into_at(source, &mut short_dest, 1).is_err());
        }
        permute_typed_channels(&mut planar, &[2, 0, 1]).expect("valid channel permutation");
        assert!(permute_typed_channels(&mut planar, &[0, 0, 1]).is_err());
    });
}

#[kithara::test(native)]
fn typed_pcm_layout_operations_never_allocate() {
    check_typed_layout_no_alloc::<f32>([0.25, -0.25, 0.5, -0.5, 0.125, -0.125]);
    check_typed_layout_no_alloc::<f64>([0.25, -0.25, 0.5, -0.5, 0.125, -0.125]);
    check_typed_layout_no_alloc::<i16>([1, 2, 3, 4, 5, 6]);
    check_typed_layout_no_alloc::<u16>([32_768, 32_769, 32_770, 32_771, 32_772, 32_773]);
    check_typed_layout_no_alloc::<I24>([-3, -2, -1, 0, 1, 2]);
    check_typed_layout_no_alloc::<U24>([
        8_388_605, 8_388_606, 8_388_607, 8_388_608, 8_388_609, 8_388_610,
    ]);
    check_typed_layout_no_alloc::<i32>([-3, -2, -1, 0, 1, 2]);
    check_typed_layout_no_alloc::<i64>([-3, -2, -1, 0, 1, 2]);
}

#[kithara::test(native)]
fn typed_pcm_arithmetic_never_allocates() {
    let half = BinaryGain::try_new(1, 1).unwrap();
    let double = BinaryGain::try_new(2, 0).unwrap();
    macro_rules! check_int {
        ($ty:ty, $raw:expr) => {{
            let mut acc = [Sample::<$ty>::new($raw).unwrap(); 33];
            let src = acc;
            let mut mono = [Sample::<$ty>::silence().unwrap(); 16];
            assert_no_alloc(|| {
                pcm::scale_in_place(&mut acc, half, Store::Checked).unwrap();
                pcm::add(&src, &mut acc, Store::Saturating).unwrap();
                pcm::scale_add(&src, half, &mut acc, Store::Saturating).unwrap();
                pcm::downmix(&src, TWO, &mut mono, Store::Checked).unwrap();
            });
        }};
    }
    check_int!(i8, 16);
    check_int!(u8, 144);
    check_int!(i16, 128);
    check_int!(u16, 32_896);
    check_int!(I24, 1_024);
    check_int!(U24, (1 << 23) + 1_024);
    check_int!(i32, 4_096);
    check_int!(u32, 0x8000_1000);
    check_int!(i64, 4_096);
    check_int!(u64, (1 << 63) + 4_096);
    let mut f32_acc = [Sample::<f32>::new(0.25).unwrap(); 33];
    let f32_src = f32_acc;
    let mut f32_mono = [Sample::<f32>::silence().unwrap(); 16];
    let mut f64_acc = [Sample::<f64>::new(0.25).unwrap(); 33];
    let f64_src = f64_acc;
    let mut f64_mono = [Sample::<f64>::silence().unwrap(); 16];
    let mut bounded_i16 = [Sample::<i16, Bounded<IntOffset<100>>>::new(10).unwrap(); 17];
    bounded_i16[16] = Sample::<i16, Bounded<IntOffset<100>>>::new(80).unwrap();
    let mut bounded_f64 = [Sample::<f64, Bounded<RatioBound<1>>>::new(0.25).unwrap(); 17];
    bounded_f64[16] = Sample::<f64, Bounded<RatioBound<1>>>::new(0.75).unwrap();
    assert_no_alloc(|| {
        pcm::scale_in_place(&mut f32_acc, 0.5, Store::Checked).unwrap();
        pcm::add(&f32_src, &mut f32_acc, Store::Checked).unwrap();
        pcm::scale_add(&f32_src, 0.5, &mut f32_acc, Store::Checked).unwrap();
        pcm::downmix(&f32_src, TWO, &mut f32_mono, Store::Checked).unwrap();
        pcm::scale_in_place(&mut f64_acc, 0.5, Store::Checked).unwrap();
        pcm::add(&f64_src, &mut f64_acc, Store::Checked).unwrap();
        pcm::scale_add(&f64_src, 0.5, &mut f64_acc, Store::Checked).unwrap();
        pcm::downmix(&f64_src, TWO, &mut f64_mono, Store::Checked).unwrap();
        assert!(matches!(
            pcm::scale_in_place(&mut bounded_i16, double, Store::Checked),
            Err(PcmError::Sample { index: 16, .. })
        ));
        assert!(matches!(
            pcm::scale_in_place(&mut bounded_f64, 2.0, Store::Checked),
            Err(PcmError::Sample { index: 16, .. })
        ));
    });
}
