use std::{
    env, fs,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

use ::kithara::{
    analysis::{AnalysisParams, WaveformAnalyzer},
    ui::{
        builtin,
        capture::{Photographer, write_png},
        render::{Clock, Ctx, ReadValue, Reads, Scope, WaveBands, WaveBucket, WaveformView, tree},
        view,
    },
};
use kithara_test_fixtures::{assets, reference};
use kithara_test_utils::{bufpool::pools, kithara};
use num_traits::cast::AsPrimitive;

use super::{
    fixture::{self, Fixture},
    page::{Page, studio},
};
use crate::{
    gui::{
        theme::kithara_theme,
        ui::{self, cache::DeckLayout},
    },
    theme::Palette,
};

struct TrackReads<'a> {
    base: Fixture,
    waveform: WaveformView<'a>,
}

impl Reads for TrackReads<'_> {
    fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let (base, _) = Scope::split(endpoint);
        match base {
            "deck.playback.waveform" => Some(ReadValue::Waveform(self.waveform)),
            "deck.eq.bands" => Some(ReadValue::Scalar(match self.waveform.bands {
                WaveBands::Three => 3.0,
                WaveBands::Four => 4.0,
            })),
            "deck.playback.position_normalized" => Some(ReadValue::Scalar(0.42)),
            "deck.track.title" => Some(ReadValue::Text("Zvuk 160997949 - stereo fixture")),
            "deck.track.source_kind" => Some(ReadValue::Text("Prepared real-track PCM")),
            _ => self.base.get(endpoint),
        }
    }
}

fn real_buckets(dir: &Path) -> Vec<WaveBucket> {
    let asset =
        assets::by_name("library_mp3_zvuk_160997949").expect("enable the library fixture family");
    let source = reference::source(&asset).expect("prepared real-track PCM is available");
    assert_eq!(source.channels, 2, "the capture needs a stereo source");
    let pools = pools();
    let mut analyzer =
        WaveformAnalyzer::new(source.sample_rate, AnalysisParams::default(), &pools).unwrap();
    analyzer
        .push(&pools, &source.samples, usize::from(source.channels), 0)
        .unwrap();
    let frames = u64::try_from(source.samples.len() / usize::from(source.channels)).unwrap();
    let wave = analyzer.snapshot(NonZeroU32::MIN, Some(frames)).unwrap();
    let buckets: Vec<_> = wave
        .quantized_buckets()
        .iter()
        .copied()
        .map(WaveBucket::from)
        .collect();
    let different = buckets
        .iter()
        .filter(|bucket| bucket.left != bucket.right)
        .count();
    assert!(
        different * 2 > buckets.len(),
        "most source columns must distinguish L and R"
    );
    fs::write(dir.join("source.txt"), format!(
        "asset=library_mp3_zvuk_160997949\nrate={}\nchannels={}\nframes={frames}\nbuckets={}\nstereo_columns={different}\n",
        source.sample_rate, source.channels, buckets.len(),
    )).unwrap();
    buckets
}

#[kithara::test(native)]
#[ignore = "run: just test run --lane=ui --run-ignored=only '--narrow=package(=kithara-app) & test(=gui::capture::stereo::capture_real_stereo_deck_in_both_eq_modes)'"]
fn capture_real_stereo_deck_in_both_eq_modes() {
    let dir =
        PathBuf::from(env::var_os("KITHARA_STEREO_CAPTURE").expect("capture output directory"));
    fs::create_dir_all(&dir).expect("create capture output directory");
    let buckets = real_buckets(&dir);
    let compiled = ui::compile_ui(DeckLayout::Single).unwrap();
    let geometry = studio();
    let package = fixture::package().unwrap();
    let mut reads = TrackReads {
        base: Fixture::new(
            Page {
                layout: DeckLayout::Single,
                front: "ov",
            },
            package,
        )
        .unwrap(),
        waveform: WaveformView {
            buckets: &buckets,
            bands: WaveBands::Three,
            revision: 1,
            unready: &[],
            beats: &[],
            cues: &[],
            downbeats: &[],
            bpm: None,
            r#loop: None,
        },
    };
    let mut photographer = Photographer::new().unwrap();
    let theme = kithara_theme(&Palette::default().into());
    for (bands, name) in [
        (WaveBands::Three, "stereo-three.png"),
        (WaveBands::Four, "stereo-four.png"),
    ] {
        reads.waveform.bands = bands;
        let pixels = photographer
            .shoot(
                tree::render(
                    &compiled.root,
                    Ctx::new(
                        &compiled,
                        &reads,
                        &view::EMPTY,
                        builtin::skin().document(),
                        Clock::default(),
                    )
                    .with_viewport(Some(::kithara::ui::geom::Rect {
                        x: 0.0,
                        y: 0.0,
                        w: (f64::from(geometry.width) / geometry.scale).as_(),
                        h: (f64::from(geometry.height) / geometry.scale).as_(),
                    })),
                    builtin::skin(),
                ),
                &theme,
                geometry,
            )
            .unwrap();
        let row = usize::try_from(geometry.width).unwrap() * 4;
        assert_eq!(
            pixels.len(),
            row * usize::try_from(geometry.height).unwrap()
        );
        write_png(
            &dir.join(name),
            geometry.width,
            geometry.height,
            pixels.chunks_exact(row),
        )
        .unwrap();
    }
}
