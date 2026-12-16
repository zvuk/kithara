//! Offscreen scroll measurements for the hero waveform across both backends
//! and standard / high-density scale factors.

use std::cell::Cell;

use iced::Theme;
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use kithara_ui::{
    app::{App, Config, Ui},
    builtin,
    capture::{Geometry, Offscreen, Photographer},
    compile::{CompiledUi, compile},
    ids::SourceUri,
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::{
        Clock, Ctx, DEFAULT_ZOOM, ReadValue, Reads, Skin, UiEvent, WaveBands, WaveBucket,
        WaveformView, Zoom, tree,
    },
    shaping::FontPolicy,
    source::UiConfig,
    view,
};
use num_traits::cast::AsPrimitive;
use vello::peniko::color::palette::css::BLACK;

#[path = "retina.rs"]
mod retina;
#[path = "stereo.rs"]
mod stereo;

const WIDTH: u32 = 320;
const HEIGHT: u32 = 160;
const ZOOM: f32 = 0.12;
const BUCKET_COUNT: usize = 4_000;
const FRAMES: usize = 60;
const SHIFT_BOUND_PX: f64 = 0.25;
const BRIGHTNESS_BOUND_RATIO: f64 = 0.02;

/// Logical vertical slice strictly below the hero overlay (52 px) and above
/// the bottom inset (2 px) and playhead marker (3 px).
const WAVE_ROW_START: usize = 56;
const WAVE_ROW_END: usize = 152;

/// Logical horizontal slice strictly to the right of the centre playhead
/// (x = 160, marker half-width 4) and clear of the right edge.
const ROI_X_START: usize = 176;
const ROI_X_END: usize = 304;

#[derive(Clone, Copy, Debug)]
enum HostBackend {
    Iced,
    Vello,
}

struct ScrollApp {
    skin: Skin,
    bands: Cell<WaveBands>,
    buckets: Vec<WaveBucket>,
    beats: Vec<f32>,
    downbeats: Vec<f32>,
    cues: Vec<f32>,
    loop_region: Option<[f32; 2]>,
    position: Cell<f64>,
    zoom: f64,
}

impl ScrollApp {
    fn new(
        buckets: Vec<WaveBucket>,
        beats: Vec<f32>,
        downbeats: Vec<f32>,
        cues: Vec<f32>,
        loop_region: Option<[f32; 2]>,
    ) -> Self {
        let origin = SourceUri("scroll-test.kskin.ron".to_owned());
        let skin = Skin::resolve_with_font_policy(
            builtin::skin_doc().clone(),
            builtin::text_doc(),
            &origin,
            &builtin::resolver(),
            FontPolicy::Embedded,
        )
        .unwrap_or_else(|error| panic!("scroll test skin must resolve: {error}"));
        Self {
            skin,
            bands: Cell::new(WaveBands::Three),
            buckets,
            beats,
            downbeats,
            cues,
            loop_region,
            position: Cell::new(0.48),
            zoom: f64::from(ZOOM),
        }
    }

    fn with_zoom(mut self, zoom: f32) -> Self {
        self.zoom = f64::from(zoom);
        self
    }
}

impl Reads for ScrollApp {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let endpoint = endpoint.split_once('@').map_or(endpoint, |(id, _)| id);
        match endpoint {
            "deck.playback.waveform" => Some(ReadValue::Waveform(WaveformView {
                bands: self.bands.get(),
                buckets: &self.buckets,
                revision: 1,
                beats: &self.beats,
                downbeats: &self.downbeats,
                unready: &[],
                bpm: Some(120.0),
                r#loop: self.loop_region,
                cues: &self.cues,
            })),
            "deck.playback.position_normalized" => Some(ReadValue::Scalar(self.position.get())),
            "deck.waveform.zoom" | "deck.view.zoom" => Some(ReadValue::Scalar(self.zoom)),
            "deck.track.title" => Some(ReadValue::Text("Scroll Fixture")),
            "deck.track.source_kind" => Some(ReadValue::Text("file")),
            _ => None,
        }
    }
}

impl App for ScrollApp {
    fn document(&self) -> &str {
        "layout.ron"
    }

    fn reads<R>(&self, with: impl FnOnce(&dyn Reads) -> R) -> R {
        with(self)
    }

    fn skin(&self) -> &Skin {
        &self.skin
    }

    fn update(&mut self, _: UiEvent) {}
}

struct ScrollFixture {
    resolver: kithara_ui::source::MemResolver,
    endpoints: MapEndpoints,
}

impl ScrollFixture {
    fn new() -> Self {
        let mut resolver = builtin::resolver();
        resolver.insert(
            "layout.ron",
            r#"(schema: "kithara.layout", version: 1, id: "scroll",
                root: Module(instance: "deck", source: "module.ron"))"#,
        );
        resolver.insert(
            "module.ron",
            &format!(
                r#"(schema: "kithara.module", version: 1, id: "scroll", chrome: Plain,
                    root: Row(size: (w: Fixed({WIDTH}.0), h: Fixed({HEIGHT}.0)), gap: 0.0, pad: 0.0, children: [
                        Wave(
                            id: "wave",
                            style: Hero,
                            read: Model(id: "deck.playback.waveform"),
                            zoom: Some(Model(id: "deck.waveform.zoom")),
                            size: Some((w: Fixed({WIDTH}.0), h: Fixed({HEIGHT}.0))),
                        ),
                    ]))"#
            ),
        );
        let mut endpoints = MapEndpoints::default();
        endpoints.insert(
            EndpointCategory::Model,
            "deck.playback.waveform",
            EndpointDesc::new(ValueKind::Waveform),
        );
        endpoints.insert(
            EndpointCategory::Model,
            "deck.playback.position_normalized",
            EndpointDesc::new(ValueKind::Scalar),
        );
        endpoints.insert(
            EndpointCategory::Model,
            "deck.waveform.zoom",
            EndpointDesc::new(ValueKind::Scalar),
        );
        endpoints.insert(
            EndpointCategory::Model,
            "deck.track.title",
            EndpointDesc::new(ValueKind::Text),
        );
        endpoints.insert(
            EndpointCategory::Model,
            "deck.track.source_kind",
            EndpointDesc::new(ValueKind::Text),
        );
        Self {
            resolver,
            endpoints,
        }
    }
}

struct ScrollHarness<'fixture> {
    backend: HostBackend,
    scale: u32,
    ui: Ui<'fixture, ScrollApp>,
    compiled: CompiledUi,
    vello: Option<Offscreen>,
    iced: Option<Photographer>,
    scratch: Vec<u8>,
}

impl<'fixture> ScrollHarness<'fixture> {
    fn new(
        fixture: &'fixture ScrollFixture,
        backend: HostBackend,
        scale: u32,
        app: ScrollApp,
    ) -> Self {
        let compiled = compile(
            "layout.ron",
            &fixture.resolver,
            &fixture.endpoints,
            app.skin().document(),
            builtin::text_doc(),
            &UiConfig::default(),
            &view::EMPTY,
        )
        .unwrap_or_else(|error| panic!("scroll fixture must compile: {error}"));
        let phys_w = WIDTH * scale;
        let phys_h = HEIGHT * scale;
        let ui = Ui::new(
            app,
            Config::builder()
                .endpoints(&fixture.endpoints)
                .resolver(&fixture.resolver)
                .text(builtin::text_doc())
                .build(),
            (phys_w, phys_h),
            f64::from(scale),
        )
        .unwrap_or_else(|error| panic!("retained UI must initialize: {error}"));

        let (vello, iced) = match backend {
            HostBackend::Vello => (
                Some(
                    Offscreen::new(phys_w, phys_h)
                        .unwrap_or_else(|error| panic!("vello offscreen must init: {error}")),
                ),
                None,
            ),
            HostBackend::Iced => (
                None,
                Some(
                    Photographer::new()
                        .unwrap_or_else(|error| panic!("iced photographer must init: {error}")),
                ),
            ),
        };
        Self {
            backend,
            scale,
            ui,
            compiled,
            vello,
            iced,
            scratch: Vec::new(),
        }
    }

    fn phys_width(&self) -> usize {
        usize::try_from(WIDTH * self.scale).expect("surface width fits usize")
    }

    fn render_at(&mut self, position: f64) -> Vec<u8> {
        self.ui.app().position.set(position);
        match self.backend {
            HostBackend::Vello => {
                self.ui.frame(Duration::from_millis(16));
                let frame = self
                    .ui
                    .render()
                    .unwrap_or_else(|error| panic!("vello frame render failed: {error}"));
                self.ui.complete_frame();
                let offscreen = self.vello.as_mut().expect("vello backend present");
                offscreen
                    .rasterise(&frame, f64::from(self.scale), BLACK, &mut self.scratch)
                    .unwrap_or_else(|error| panic!("vello rasterise failed: {error}"));
                self.scratch.clone()
            }
            HostBackend::Iced => {
                let element = tree::render(
                    &self.compiled.root,
                    Ctx::new(
                        &self.compiled,
                        self.ui.app(),
                        &view::EMPTY,
                        self.ui.app().skin().document(),
                        Clock::default(),
                    )
                    .with_viewport(Some(kithara_ui::geom::Rect {
                        x: 0.0,
                        y: 0.0,
                        w: WIDTH.as_(),
                        h: HEIGHT.as_(),
                    })),
                    self.ui.app().skin(),
                );
                let photo = self.iced.as_mut().expect("iced backend present");
                photo
                    .shoot(
                        element,
                        &Theme::Dark,
                        Geometry {
                            width: WIDTH * self.scale,
                            height: HEIGHT * self.scale,
                            scale: f64::from(self.scale),
                        },
                    )
                    .unwrap_or_else(|error| panic!("iced screenshot failed: {error}"))
            }
        }
    }
}

/// Varied deterministic bar heights so neighbouring bars have distinct vertical
/// profiles, preventing periodic aliasing when measuring shifts >= half a pitch.
fn varied_buckets() -> Vec<WaveBucket> {
    (0..BUCKET_COUNT)
        .map(|index| {
            let bar = index / 6;
            let t = AsPrimitive::<f32>::as_(bar);
            let env = (t * 0.73).sin().mul_add(0.35, 0.65)
                + (t * 1.91).cos().mul_add(0.2, 0.0)
                + (t * 0.29).sin().mul_add(0.15, 0.0);
            let low = env.clamp(0.30, 1.0);
            let side = [
                low,
                (low * 0.65).clamp(0.15, 0.95),
                (low * 0.65).clamp(0.15, 0.95),
                (low * 0.35).clamp(0.10, 0.85),
            ]
            .map(|value| (value * 255.0).round().as_());
            WaveBucket {
                left: side,
                right: side,
            }
        })
        .collect()
}

fn even_full_buckets() -> Vec<WaveBucket> {
    vec![
        WaveBucket {
            left: [255, 166, 166, 89],
            right: [255, 166, 166, 89]
        };
        BUCKET_COUNT
    ]
}

fn short_uniform_buckets() -> Vec<WaveBucket> {
    vec![
        WaveBucket {
            left: [102, 64, 64, 38],
            right: [102, 64, 64, 38]
        };
        BUCKET_COUNT
    ]
}

fn luma(pixel: &[u8]) -> f64 {
    0.2126 * f64::from(pixel[0]) + 0.7152 * f64::from(pixel[1]) + 0.0722 * f64::from(pixel[2])
}

/// Average luminance per physical column across `[row_start, row_end)` logical rows.
fn column_profile(
    rgba: &[u8],
    phys_w: usize,
    scale: usize,
    row_start: usize,
    row_end: usize,
) -> Vec<f64> {
    let y0 = row_start * scale;
    let y1 = row_end * scale;
    let rows = AsPrimitive::<f64>::as_(y1 - y0);
    (0..phys_w)
        .map(|x| {
            let mut sum = 0.0;
            for y in y0..y1 {
                let at = (y * phys_w + x) * 4;
                sum += luma(&rgba[at..at + 4]);
            }
            sum / rows
        })
        .collect()
}

/// Estimates how many device pixels `next` shifted left relative to `prev`
/// inside `[x0, x1)` device columns (`next[x] ~= prev[x + shift]`).
///
/// Uses normalized cross-correlation for the integer coarse shift and a
/// Hann-windowed DFT phase slope across the bar-comb frequency band for the
/// sub-pixel residual.
fn estimate_left_shift(prev: &[f64], next: &[f64], x0: usize, x1: usize, expected: f64) -> f64 {
    let m = x1 - x0;
    let mf: f64 = m.as_();
    let corr_int = |shift: isize| -> f64 {
        let mut ma = 0.0;
        let mut mb = 0.0;
        for i in 0..m {
            let ax = usize::try_from(isize::try_from(x0 + i).unwrap() + shift).unwrap();
            ma += prev[ax];
            mb += next[x0 + i];
        }
        ma /= mf;
        mb /= mf;
        let mut num = 0.0;
        let mut da = 0.0;
        let mut db = 0.0;
        for i in 0..m {
            let ax = usize::try_from(isize::try_from(x0 + i).unwrap() + shift).unwrap();
            let a = prev[ax] - ma;
            let b = next[x0 + i] - mb;
            num += a * b;
            da += a * a;
            db += b * b;
        }
        let denom = (da * db).sqrt();
        if denom > 0.0 { num / denom } else { 0.0 }
    };

    let center: isize = expected.round().as_();
    let mut best_k = center;
    let mut best_c = f64::NEG_INFINITY;
    for k in (center - 4)..=(center + 4) {
        let c = corr_int(k);
        if c > best_c {
            best_c = c;
            best_k = k;
        }
    }

    let mut wa = Vec::with_capacity(m);
    let mut wb = Vec::with_capacity(m);
    let mut ma = 0.0;
    let mut mb = 0.0;
    for i in 0..m {
        let ax = usize::try_from(isize::try_from(x0 + i).unwrap() + best_k).unwrap();
        wa.push(prev[ax]);
        wb.push(next[x0 + i]);
        ma += prev[ax];
        mb += next[x0 + i];
    }
    ma /= mf;
    mb /= mf;
    for i in 0..m {
        let if64: f64 = i.as_();
        let win = 0.5 * (1.0 - (2.0 * std::f64::consts::PI * if64 / (mf - 1.0)).cos());
        wa[i] = (wa[i] - ma) * win;
        wb[i] = (wb[i] - mb) * win;
    }

    let max_freq = (m / 3).max(1);
    let mut num = 0.0;
    let mut den = 0.0;
    for freq in 1..=max_freq {
        let omega = 2.0 * std::f64::consts::PI * AsPrimitive::<f64>::as_(freq) / mf;
        let mut ar = 0.0;
        let mut ai = 0.0;
        let mut br = 0.0;
        let mut bi = 0.0;
        for i in 0..m {
            let angle = omega * AsPrimitive::<f64>::as_(i);
            let (sin, cos) = angle.sin_cos();
            ar += wa[i] * cos;
            ai -= wa[i] * sin;
            br += wb[i] * cos;
            bi -= wb[i] * sin;
        }
        let cr = ar * br + ai * bi;
        let ci = ar * bi - ai * br;
        let mag2 = cr * cr + ci * ci;
        if mag2 > 1e-12 {
            let phase = ci.atan2(cr);
            let weight = mag2.sqrt();
            num += weight * omega * phase;
            den += weight * omega * omega;
        }
    }
    let delta = if den > 0.0 { num / den } else { 0.0 };
    AsPrimitive::<f64>::as_(best_k) + delta
}

fn roi_slice_equal(prev: &[u8], next: &[u8], phys_w: usize, scale: usize) -> bool {
    let x0 = ROI_X_START * scale;
    let x1 = ROI_X_END * scale;
    let y0 = WAVE_ROW_START * scale;
    let y1 = WAVE_ROW_END * scale;
    for y in y0..y1 {
        let row_start = (y * phys_w + x0) * 4;
        let row_end = (y * phys_w + x1) * 4;
        if prev[row_start..row_end] != next[row_start..row_end] {
            return false;
        }
    }
    true
}

fn norm_per_device_pixel(scale: u32) -> f64 {
    f64::from(ZOOM) / (f64::from(WIDTH) * f64::from(scale))
}

fn assert_steady_travel(backend: HostBackend, scale: u32, device_px_per_frame: f64) {
    let fixture = ScrollFixture::new();
    let mut harness = ScrollHarness::new(
        &fixture,
        backend,
        scale,
        ScrollApp::new(varied_buckets(), Vec::new(), Vec::new(), Vec::new(), None),
    );
    let phys_w = harness.phys_width();
    let scale_usize = usize::try_from(scale).expect("scale fits usize");
    let step_norm = device_px_per_frame * norm_per_device_pixel(scale);
    let start_pos = 0.48;

    let mut frames = Vec::with_capacity(FRAMES);
    let mut profiles = Vec::with_capacity(FRAMES);
    for frame_idx in 0..FRAMES {
        let pos = start_pos + AsPrimitive::<f64>::as_(frame_idx) * step_norm;
        let rgba = harness.render_at(pos);
        let profile = column_profile(&rgba, phys_w, scale_usize, WAVE_ROW_START, WAVE_ROW_END);
        frames.push(rgba);
        profiles.push(profile);
    }

    let x0 = ROI_X_START * scale_usize;
    let x1 = ROI_X_END * scale_usize;
    let mut shifts = Vec::with_capacity(FRAMES - 1);
    let mut repeated_pairs = 0usize;
    let mut max_err = 0.0_f64;
    let mut worst_frame = 0usize;
    for t in 0..(FRAMES - 1) {
        if roi_slice_equal(&frames[t], &frames[t + 1], phys_w, scale_usize) {
            repeated_pairs += 1;
        }
        let shift =
            estimate_left_shift(&profiles[t], &profiles[t + 1], x0, x1, device_px_per_frame);
        let err = (shift - device_px_per_frame).abs();
        if err > max_err {
            max_err = err;
            worst_frame = t;
        }
        shifts.push(shift);
    }
    let min_shift = shifts.iter().copied().fold(f64::INFINITY, f64::min);
    let max_shift = shifts.iter().copied().fold(f64::NEG_INFINITY, f64::max);

    assert!(
        repeated_pairs == 0 && max_err <= SHIFT_BOUND_PX,
        "{backend:?}@{scale}x travel={device_px_per_frame:.3} px/frame: \
         repeated_pairs={repeated_pairs}/{}, max_err={max_err:.4} px (bound {SHIFT_BOUND_PX}) \
         at frame {worst_frame}, shift range=[{min_shift:.4}, {max_shift:.4}]",
        FRAMES - 1,
    );
}

#[kithara::test]
#[case::vello_1x(HostBackend::Vello, 1)]
#[case::vello_2x(HostBackend::Vello, 2)]
#[case::iced_1x(HostBackend::Iced, 1)]
#[case::iced_2x(HostBackend::Iced, 2)]
fn scrolling_wave_slow_travel_moves_by_position_change(
    #[case] backend: HostBackend,
    #[case] scale: u32,
) {
    assert_steady_travel(backend, scale, 1.0 / 3.0);
}

#[kithara::test]
#[case::vello_1x(HostBackend::Vello, 1)]
#[case::vello_2x(HostBackend::Vello, 2)]
#[case::iced_1x(HostBackend::Iced, 1)]
#[case::iced_2x(HostBackend::Iced, 2)]
fn scrolling_wave_fast_travel_moves_by_position_change(
    #[case] backend: HostBackend,
    #[case] scale: u32,
) {
    assert_steady_travel(backend, scale, 2.5);
}

#[kithara::test]
#[case::vello_1x(HostBackend::Vello, 1)]
#[case::vello_2x(HostBackend::Vello, 2)]
#[case::iced_1x(HostBackend::Iced, 1)]
#[case::iced_2x(HostBackend::Iced, 2)]
fn scrolling_wave_even_bars_keep_steady_brightness_and_visible_gap(
    #[case] backend: HostBackend,
    #[case] scale: u32,
) {
    let fixture = ScrollFixture::new();
    let mut harness = ScrollHarness::new(
        &fixture,
        backend,
        scale,
        ScrollApp::new(
            even_full_buckets(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        ),
    );
    let phys_w = harness.phys_width();
    let scale_usize = usize::try_from(scale).expect("scale fits usize");
    let pitch_px = 4 * scale_usize;
    let steps = 24usize;
    let step_px = AsPrimitive::<f64>::as_(pitch_px) / AsPrimitive::<f64>::as_(steps);
    let step_norm = step_px * norm_per_device_pixel(scale);
    let start_pos = 0.48;

    // Width is an exact multiple of pitch_px so the same number of bars and
    // gaps stay inside the ROI in every frame.
    let x0 = ROI_X_START * scale_usize;
    let x1 = ROI_X_END * scale_usize;
    assert_eq!((x1 - x0) % pitch_px, 0);

    let mut means = Vec::with_capacity(steps);
    let mut worst_gap_contrast = f64::INFINITY;
    let mut worst_gap_frame = 0usize;
    for frame_idx in 0..steps {
        let pos = start_pos + AsPrimitive::<f64>::as_(frame_idx) * step_norm;
        let rgba = harness.render_at(pos);
        let profile = column_profile(&rgba, phys_w, scale_usize, WAVE_ROW_START, WAVE_ROW_END);
        let roi = &profile[x0..x1];
        let mean = roi.iter().sum::<f64>() / AsPrimitive::<f64>::as_(roi.len());
        means.push(mean);

        for chunk in roi.chunks_exact(pitch_px) {
            let min_col = chunk.iter().copied().fold(f64::INFINITY, f64::min);
            let max_col = chunk.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let contrast = max_col - min_col;
            if contrast < worst_gap_contrast {
                worst_gap_contrast = contrast;
                worst_gap_frame = frame_idx;
            }
        }
    }

    let min_mean = means.iter().copied().fold(f64::INFINITY, f64::min);
    let max_mean = means.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let avg_mean = means.iter().sum::<f64>() / AsPrimitive::<f64>::as_(means.len());
    let variation = if avg_mean > 0.0 {
        (max_mean - min_mean) / avg_mean
    } else {
        1.0
    };

    assert!(
        variation <= BRIGHTNESS_BOUND_RATIO,
        "{backend:?}@{scale}x even-bars brightness variation={:.4}% (bound {:.1}%), \
         min={min_mean:.2}, max={max_mean:.2}, avg={avg_mean:.2}",
        variation * 100.0,
        BRIGHTNESS_BOUND_RATIO * 100.0,
    );
    assert!(
        worst_gap_contrast > 1.0,
        "{backend:?}@{scale}x gap lost contrast in frame {worst_gap_frame}: \
         min(bar - gap)={worst_gap_contrast:.2}",
    );
}

#[kithara::test]
#[case::vello_1x(HostBackend::Vello, 1)]
#[case::vello_2x(HostBackend::Vello, 2)]
#[case::iced_1x(HostBackend::Iced, 1)]
#[case::iced_2x(HostBackend::Iced, 2)]
fn paused_wave_still_picture_keeps_crisp_edges_and_dark_gaps(
    #[case] backend: HostBackend,
    #[case] scale: u32,
) {
    let fixture = ScrollFixture::new();
    let mut harness = ScrollHarness::new(
        &fixture,
        backend,
        scale,
        ScrollApp::new(
            even_full_buckets(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        ),
    );
    let phys_w = harness.phys_width();
    let scale_usize = usize::try_from(scale).expect("scale fits usize");
    let pitch_px = 4 * scale_usize;
    let bar_px = 3 * scale_usize;

    // With WIDTH = 320, ZOOM = 0.12, step = 4.0: norm_width = 0.0015.
    // At position = 0.48, window.start = 0.42 = 280 * 0.0015, so every bar
    // starts on an exact multiple of pitch_px device pixels.
    let rgba = harness.render_at(0.48);

    let mid_y = 80 * scale_usize;
    let x0 = ROI_X_START * scale_usize;
    let x1 = ROI_X_END * scale_usize;

    // Sample the rendered dark (gap) and bright (bar) endpoints from the ROI
    // itself so backend colour-space handling does not confound edge crispness,
    // then verify every column is purely bar or purely gap (zero blended edge
    // columns) with exact bar_px / gap_px run lengths per pitch.
    let cols: Vec<[u8; 3]> = (x0..x1)
        .map(|x| {
            let at = (mid_y * phys_w + x) * 4;
            [rgba[at], rgba[at + 1], rgba[at + 2]]
        })
        .collect();
    let darkest = cols
        .iter()
        .copied()
        .min_by(|a, b| luma(a).total_cmp(&luma(b)))
        .expect("ROI is non-empty");
    let brightest = cols
        .iter()
        .copied()
        .max_by(|a, b| luma(a).total_cmp(&luma(b)))
        .expect("ROI is non-empty");
    assert!(
        luma(&brightest) - luma(&darkest) > 30.0,
        "{backend:?}@{scale}x still picture has no bar/gap contrast: \
         darkest={darkest:?}, brightest={brightest:?}",
    );

    let max_diff = |a: [u8; 3], b: [u8; 3]| -> u8 {
        a.into_iter()
            .zip(b)
            .map(|(x, y)| x.abs_diff(y))
            .max()
            .unwrap_or(0)
    };
    let mut blended_cols = 0usize;
    let mut bad_pitches = 0usize;
    for chunk in cols.chunks_exact(pitch_px) {
        let mut bars = 0usize;
        let mut gaps = 0usize;
        for &px in chunk {
            if max_diff(px, brightest) <= 2 {
                bars += 1;
            } else if max_diff(px, darkest) <= 2 {
                gaps += 1;
            } else {
                blended_cols += 1;
            }
        }
        if bars != bar_px || gaps != pitch_px - bar_px {
            bad_pitches += 1;
        }
    }

    assert!(
        blended_cols == 0 && bad_pitches == 0,
        "{backend:?}@{scale}x still picture had blended_cols={blended_cols}, \
         bad_pitches={bad_pitches} (brightest={brightest:?}, darkest={darkest:?})",
    );
}

/// Finds the sub-pixel centre of a bright vertical mark in `profile` near
/// `approx_x`, using a background-subtracted brightness centroid in a small
/// window around the expected position.
fn mark_centroid(profile: &[f64], approx_x: f64, radius: usize) -> f64 {
    let center: usize = approx_x.round().max(0.0).as_();
    let lo = center.saturating_sub(radius);
    let hi = (center + radius + 1).min(profile.len());
    let bg = profile[lo].min(profile[hi - 1]);
    let mut num = 0.0;
    let mut den = 0.0;
    for (x, &val) in profile.iter().enumerate().take(hi).skip(lo) {
        let excess = (val - bg).max(0.0);
        num += AsPrimitive::<f64>::as_(x) * excess;
        den += excess;
    }
    assert!(den > 0.5, "mark missing near x={approx_x:.2} (bg={bg:.2})");
    num / den
}

/// Finds the sub-pixel centre of a dark gap between bars in `profile` near
/// `approx_x`, using a bar-top-subtracted darkness centroid over one pitch.
fn gap_centroid(profile: &[f64], approx_x: f64, radius: usize) -> f64 {
    let center: usize = approx_x.round().max(0.0).as_();
    let lo = center.saturating_sub(radius);
    let hi = (center + radius + 1).min(profile.len());
    let bar_top = profile[lo..hi]
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    let mut num = 0.0;
    let mut den = 0.0;
    for (x, &val) in profile.iter().enumerate().take(hi).skip(lo) {
        let deficit = (bar_top - val).max(0.0);
        num += AsPrimitive::<f64>::as_(x) * deficit;
        den += deficit;
    }
    assert!(
        den > 0.5,
        "bar gap missing near x={approx_x:.2} in [{lo}..{hi}) (bar_top={bar_top:.2})"
    );
    num / den
}

#[kithara::test]
#[case::vello_1x(HostBackend::Vello, 1)]
#[case::vello_2x(HostBackend::Vello, 2)]
#[case::iced_1x(HostBackend::Iced, 1)]
#[case::iced_2x(HostBackend::Iced, 2)]
fn scrolling_wave_marks_keep_distance_to_their_bars(
    #[case] backend: HostBackend,
    #[case] scale: u32,
) {
    /// Logical vertical slice inside short (0.4-height) bars, centred on y = 80.
    const BAR_CORE_ROW_START: usize = 68;
    const BAR_CORE_ROW_END: usize = 92;
    /// Logical vertical slice below short (0.4-height, bottom y = 112) bars where
    /// only vertical marks (beat, cue, loop edges) appear over the background.
    const MARK_ONLY_ROW_START: usize = 120;
    const MARK_ONLY_ROW_END: usize = 148;

    // At position = 0.48, window = 0.42..0.54, norm_width = 0.0015.
    // Bar 340 starts at norm = 0.510 -> x_logical = (0.51 - 0.42) / 0.12 * 320 = 240.
    // Bar 348 starts at norm = 0.522 -> x_logical = 272.
    // Bar 356 starts at norm = 0.534 -> x_logical = 304 (loop start at bar 332 = 208).
    let norm_width = ZOOM * 4.0 / AsPrimitive::<f32>::as_(WIDTH);
    let beat_bar = 340_u32;
    let cue_bar = 348_u32;
    let loop_bar = 332_u32;
    let beat_norm = AsPrimitive::<f32>::as_(beat_bar) * norm_width;
    let cue_norm = AsPrimitive::<f32>::as_(cue_bar) * norm_width;
    let loop_start = AsPrimitive::<f32>::as_(loop_bar) * norm_width;
    let loop_end = 0.90;

    let fixture = ScrollFixture::new();
    let mut harness = ScrollHarness::new(
        &fixture,
        backend,
        scale,
        ScrollApp::new(
            short_uniform_buckets(),
            vec![beat_norm],
            Vec::new(),
            vec![cue_norm],
            Some([loop_start, loop_end]),
        ),
    );
    let phys_w = harness.phys_width();
    let scale_usize = usize::try_from(scale).expect("scale fits usize");
    let scale_f = f64::from(scale);
    let device_px_per_frame = 1.0 / 3.0;
    let step_norm = device_px_per_frame * norm_per_device_pixel(scale);
    let start_pos = 0.48;

    let marks: [(&str, f64); 3] = [
        ("beat", f64::from(beat_norm)),
        ("cue", f64::from(cue_norm)),
        ("loop_edge", f64::from(loop_start)),
    ];

    // Reference unmarked gap immediately before the bar two pitches right of
    // each mark so the mark itself does not paint over the reference gap.
    let ref_offset_px = 7.5 * scale_f;
    let gap_radius = if scale == 1 { 2 } else { 3 };

    let mut initial_deltas: [Option<f64>; 3] = [None; 3];
    let mut max_drift = [0.0_f64; 3];
    let mut worst_frame = [0usize; 3];

    for frame_idx in 0..FRAMES {
        let pos = start_pos + AsPrimitive::<f64>::as_(frame_idx) * step_norm;
        let rgba = harness.render_at(pos);
        let mark_profile = column_profile(
            &rgba,
            phys_w,
            scale_usize,
            MARK_ONLY_ROW_START,
            MARK_ONLY_ROW_END,
        );
        let bar_profile = column_profile(
            &rgba,
            phys_w,
            scale_usize,
            BAR_CORE_ROW_START,
            BAR_CORE_ROW_END,
        );
        let win_start = pos - f64::from(ZOOM) / 2.0;

        for (idx, &(_, norm)) in marks.iter().enumerate() {
            let expected_x = (norm - win_start) / f64::from(ZOOM) * f64::from(WIDTH) * scale_f;
            let mark_x = mark_centroid(&mark_profile, expected_x, 3 * scale_usize);
            let bar_x = gap_centroid(&bar_profile, expected_x + ref_offset_px, gap_radius);
            let delta = mark_x - (bar_x - ref_offset_px);
            let base = *initial_deltas[idx].get_or_insert(delta);
            let drift = (delta - base).abs();
            if drift > max_drift[idx] {
                max_drift[idx] = drift;
                worst_frame[idx] = frame_idx;
            }
        }
    }

    for (idx, &(name, _)) in marks.iter().enumerate() {
        assert!(
            max_drift[idx] <= SHIFT_BOUND_PX,
            "{backend:?}@{scale}x mark `{name}` drifted by {:.4} device px from its bar \
             (bound {SHIFT_BOUND_PX}) at frame {}",
            max_drift[idx],
            worst_frame[idx],
        );
    }
}

fn srgb_to_linear(channel: u8) -> f64 {
    let s = f64::from(channel) / 255.0;
    if s <= 0.040_45 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(linear: f64) -> f64 {
    let c = linear.clamp(0.0, 1.0);
    let s = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    s * 255.0
}

fn shifted_pixel_error(
    reference: &[u8],
    frame: &[u8],
    phys_w: usize,
    x: usize,
    y: usize,
    total_dx: f64,
) -> f64 {
    let sx = AsPrimitive::<f64>::as_(x) + total_dx;
    let x0: usize = sx.floor().as_();
    let x1 = x0 + 1;
    let frac = sx - sx.floor();
    let a_at = (y * phys_w + x0) * 4;
    let b_at = (y * phys_w + x1) * 4;
    let f_at = (y * phys_w + x) * 4;

    let mut max_srgb_err = 0.0_f64;
    let mut max_lin_err = 0.0_f64;
    for ch in 0..3 {
        let a = f64::from(reference[a_at + ch]);
        let b = f64::from(reference[b_at + ch]);
        let actual = f64::from(frame[f_at + ch]);

        let pred_srgb = a + (b - a) * frac;
        max_srgb_err = max_srgb_err.max((actual - pred_srgb).abs());

        let la = srgb_to_linear(reference[a_at + ch]);
        let lb = srgb_to_linear(reference[b_at + ch]);
        let pred_lin = linear_to_srgb(la + (lb - la) * frac);
        max_lin_err = max_lin_err.max((actual - pred_lin).abs());
    }
    max_srgb_err.min(max_lin_err)
}

#[kithara::test]
#[case::vello_1x_default(HostBackend::Vello, 1, DEFAULT_ZOOM)]
#[case::vello_2x_default(HostBackend::Vello, 2, DEFAULT_ZOOM)]
#[case::iced_1x_default(HostBackend::Iced, 1, DEFAULT_ZOOM)]
#[case::iced_2x_default(HostBackend::Iced, 2, DEFAULT_ZOOM)]
#[case::vello_1x_closest(HostBackend::Vello, 1, f32::from(Zoom::MIN))]
#[case::vello_2x_closest(HostBackend::Vello, 2, f32::from(Zoom::MIN))]
#[case::iced_1x_closest(HostBackend::Iced, 1, f32::from(Zoom::MIN))]
#[case::iced_2x_closest(HostBackend::Iced, 2, f32::from(Zoom::MIN))]
fn playing_deck_60_frames_produce_no_stray_pixels_at_default_and_closest_zoom(
    #[case] backend: HostBackend,
    #[case] scale: u32,
    #[case] zoom: f32,
) {
    const STRAY_CHANNEL_BOUND: f64 = 12.0;
    const TRACK_SECS: f64 = 180.0;
    const FPS: f64 = 60.0;

    let fixture = ScrollFixture::new();
    let mut harness = ScrollHarness::new(
        &fixture,
        backend,
        scale,
        ScrollApp::new(varied_buckets(), Vec::new(), Vec::new(), Vec::new(), None).with_zoom(zoom),
    );
    let phys_w = harness.phys_width();
    let scale_usize = usize::try_from(scale).expect("scale fits usize");
    let scale_f = f64::from(scale);
    let step_norm = 1.0 / (TRACK_SECS * FPS);
    let dx_per_frame = step_norm / f64::from(zoom) * f64::from(WIDTH) * scale_f;
    let start_pos = 0.48;

    let mut frames = Vec::with_capacity(FRAMES);
    let mut profiles = Vec::with_capacity(FRAMES);
    for frame_idx in 0..FRAMES {
        let pos = start_pos + AsPrimitive::<f64>::as_(frame_idx) * step_norm;
        let rgba = harness.render_at(pos);
        let profile = column_profile(&rgba, phys_w, scale_usize, WAVE_ROW_START, WAVE_ROW_END);
        frames.push(rgba);
        profiles.push(profile);
    }

    let x0 = ROI_X_START * scale_usize;
    let x1 = ROI_X_END * scale_usize;
    let y0 = WAVE_ROW_START * scale_usize;
    let y1 = WAVE_ROW_END * scale_usize;

    let mut repeated_pairs = 0usize;
    let mut max_shift_err = 0.0_f64;
    let mut stray_pixels = 0usize;
    let mut worst_pixel_err = 0.0_f64;
    let mut worst_pixel_at = (0usize, 0usize, 0usize);

    let reference = &frames[0];
    for frame_idx in 1..FRAMES {
        if roi_slice_equal(
            &frames[frame_idx - 1],
            &frames[frame_idx],
            phys_w,
            scale_usize,
        ) {
            repeated_pairs += 1;
        }
        let shift = estimate_left_shift(
            &profiles[frame_idx - 1],
            &profiles[frame_idx],
            x0,
            x1,
            dx_per_frame,
        );
        max_shift_err = max_shift_err.max((shift - dx_per_frame).abs());

        let total_dx = AsPrimitive::<f64>::as_(frame_idx) * dx_per_frame;
        let max_x = x1.saturating_sub(AsPrimitive::<usize>::as_(total_dx.ceil()) + 1);
        assert!(
            max_x > x0,
            "{backend:?}@{scale}x zoom={zoom}: ROI too narrow for total_dx={total_dx:.2}"
        );
        let frame = &frames[frame_idx];
        for y in y0..y1 {
            for x in x0..max_x {
                let err = shifted_pixel_error(reference, frame, phys_w, x, y, total_dx);
                if err > worst_pixel_err {
                    worst_pixel_err = err;
                    worst_pixel_at = (frame_idx, x, y);
                }
                if err > STRAY_CHANNEL_BOUND {
                    stray_pixels += 1;
                }
            }
        }
    }

    assert!(
        repeated_pairs == 0 && max_shift_err <= SHIFT_BOUND_PX && stray_pixels == 0,
        "{backend:?}@{scale}x zoom={zoom} (dx={dx_per_frame:.4} px/frame): \
         repeated_pairs={repeated_pairs}/{}, max_shift_err={max_shift_err:.4} px, \
         stray_pixels={stray_pixels}, worst_err={worst_pixel_err:.2} at (frame={}, x={}, y={})",
        FRAMES - 1,
        worst_pixel_at.0,
        worst_pixel_at.1,
        worst_pixel_at.2,
    );
}
