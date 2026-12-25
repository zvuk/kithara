#![cfg(not(target_arch = "wasm32"))]

use std::io::Cursor;

use kithara_analysis::{AnalysisFile, AnalysisFingerprint, BeatGridModel};
use kithara_decode::{DecoderConfig, DecoderFactory};
use kithara_resampler::NoResamplerBackend;
use kithara_test_fixtures::assets::{self, by_name};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};
use num_traits::ToPrimitive;

mod consts {
    pub(super) const ANALYSIS_FINGERPRINT: &str = "rhythm-fixture:v1";
    /// The reference track sync is heard on: a steady 4/4 at 128 BPM.
    pub(super) const TUNNEL: &str = "library_mp3_zvuk_27390231";
    /// How far one beat interval's tempo can stray from the track's tempo.
    /// A deck synced to the grid plays at the ratio of the two, so this is
    /// the pitch wobble a listener would hear.
    pub(super) const TEMPO_TOLERANCE: f64 = 1e-3;
    /// How far a beat can sit from the one tempo line through all of them.
    pub(super) const LINE_TOLERANCE_SECONDS: f64 = 0.005;
}

fn analysis_of(track: &str) -> Option<AnalysisFile> {
    let track_asset = by_name(track).unwrap_or_else(|| panic!("`{track}` is not registered"));
    if let Some(reason) = track_asset.entry().unavailable {
        assert!(!reason.is_empty(), "`{track}` has an empty failure");
        return None;
    }
    let name = format!("analysis_{track}");
    let asset = by_name(&name).unwrap_or_else(|| panic!("`{name}` is not registered"));
    if let Some(reason) = asset.entry().unavailable {
        assert!(!reason.is_empty(), "`{name}` has an empty failure");
        return None;
    }
    Some(
        AnalysisFile::parse(
            asset.bytes(),
            &AnalysisFingerprint::builder()
                .beat(consts::ANALYSIS_FINGERPRINT)
                .build(),
        )
        .unwrap_or_else(|error| panic!("decode `{name}`: {error}")),
    )
}

/// A grid read against another rate than the track's puts every beat at the
/// wrong second.
#[kithara::test(native, timeout(Long), flash(false))]
fn every_library_track_is_analysed_at_the_rate_it_decodes_at() {
    let tracks = assets::MANIFEST.iter().filter(|entry| {
        entry.name.starts_with("library_") && entry.content_type.starts_with("audio/")
    });
    for entry in tracks {
        if let Some(reason) = entry.unavailable {
            assert!(!reason.is_empty(), "`{}` has an empty failure", entry.name);
            continue;
        }
        let analysis = analysis_of(entry.name).unwrap_or_else(|| {
            panic!(
                "`analysis_{}` is unavailable while `{}` is hydrated",
                entry.name, entry.name
            )
        });
        let track = by_name(entry.name).unwrap_or_else(|| panic!("`{}` is registered", entry.name));
        let hint = entry.path.rsplit('.').next();
        let config = DecoderConfig::<NoResamplerBackend, TestPools>::builder()
            .pools(pools())
            .build();
        let decoder =
            DecoderFactory::create_with_probe(Cursor::new(track.bytes().to_vec()), hint, config)
                .unwrap_or_else(|error| panic!("open `{}`: {error}", entry.name));

        assert_eq!(
            analysis.latest().analysis().source_sample_rate(),
            decoder.spec().sample_rate,
            "`{}`",
            entry.name
        );
    }
}

#[kithara::test(native)]
fn a_steady_four_four_track_states_every_beat_and_its_bars() {
    let Some(file) = analysis_of(consts::TUNNEL) else {
        return;
    };
    let analysis = file.latest().analysis();
    let artifact = analysis
        .beat()
        .expect("the reference track has beats")
        .artifact();
    let origin_secs = analysis
        .media_origin()
        .expect("the reference track states a media origin")
        .as_secs_f64();
    let rate = f64::from(analysis.source_sample_rate().get());
    let measured_times: Vec<f64> = artifact
        .beats()
        .iter()
        .zip(artifact.beat_confidence())
        .filter_map(|(&frame, &confidence)| {
            confidence?;
            let at = frame.to_f64().expect("frame fits f64") / rate - origin_secs;
            (at >= -1e-6).then_some(at)
        })
        .collect();
    assert!(!measured_times.is_empty());

    let grid = BeatGridModel::try_from(analysis).expect("the reference track states a grid");
    let beats = &grid.as_raw().beats;
    let half_beat = 30.0 / grid.as_raw().bpm;
    let first = measured_times[0] - half_beat;
    let last = *measured_times.last().expect("last measured beat") + half_beat;
    let in_measured_span = beats
        .iter()
        .filter(|beat| (first..=last).contains(&beat.at))
        .count();

    assert_eq!(
        in_measured_span,
        measured_times.len(),
        "no heard beat is lost to the grid"
    );
    assert!(
        beats
            .windows(2)
            .all(|pair| pair[1].ordinal == pair[0].ordinal + 1),
        "grid ordinals stay contiguous"
    );
    assert!(
        beats.len() - measured_times.len() <= 64,
        "extrapolation stays bounded at both edges"
    );
    assert_eq!(
        grid.as_raw().meter.map(|meter| meter.beats_per_bar.get()),
        Some(4)
    );
}

/// A track played at one tempo states that tempo on every beat.
/// Each beat interval runs at the track's tempo, and every beat sits
/// on one line. A grid that wanders instead makes a synced deck change
/// speed, and pitch, while the music does not.
#[kithara::test(native)]
#[case::remote_techno_160997949_1("library_mp3_zvuk_160997949", None)]
#[case::app_playlist_151585912("library_mp3_zvuk_151585912", None)]
#[case::app_playlist_125475417("library_mp3_zvuk_125475417", None)]
#[case::app_playlist_138535169("library_mp3_zvuk_138535169", Some(140.0))]
#[case::app_playlist_130432502("library_mp3_zvuk_130432502", None)]
#[case::app_playlist_132017169("library_mp3_zvuk_132017169", None)]
#[case::tunnel("library_mp3_zvuk_27390231", None)]
#[case::zvuk_176114086("library_flac_zvuk_176114086", None)]
#[case::zvuk_176114086_48k("library_flac_48k_zvuk_176114086", None)]
#[case::zvuk_158047584("library_flac_zvuk_158047584", None)]
#[case::zvuk_158047584_48k("library_flac_48k_zvuk_158047584", None)]
#[case::zvuk_48087747("library_flac_zvuk_48087747", None)]
#[case::zvuk_48087747_48k("library_flac_48k_zvuk_48087747", None)]
#[case::zvuk_113675858("library_flac_zvuk_113675858", None)]
#[case::zvuk_113675858_48k("library_flac_48k_zvuk_113675858", None)]
#[case::zvuk_122881119("library_flac_zvuk_122881119", None)]
#[case::zvuk_122881119_48k("library_flac_48k_zvuk_122881119", None)]
fn a_one_tempo_track_holds_its_tempo_on_every_beat(
    #[case] track: &str,
    #[case] expected_bpm: Option<f64>,
) {
    let Some(analysis) = analysis_of(track) else {
        return;
    };
    let grid = BeatGridModel::try_from(analysis.latest().analysis())
        .unwrap_or_else(|error| panic!("`{track}` states no grid: {error:?}"));
    if let Some(expected) = expected_bpm {
        assert!(
            (grid.as_raw().bpm / expected - 1.0).abs() <= consts::TEMPO_TOLERANCE,
            "`{track}` must state the author's {expected} BPM, got {}",
            grid.as_raw().bpm
        );
    }
    let beats = &grid.as_raw().beats;
    assert!(beats.len() > 2, "`{track}` states {} beats", beats.len());

    let count = f64::from(u32::try_from(beats.len()).expect("beat count fits u32"));
    let mean_ordinal = beats
        .iter()
        .map(|beat| beat.ordinal.to_f64().expect("fixture ordinal fits f64"))
        .sum::<f64>()
        / count;
    let mean_at = beats.iter().map(|beat| beat.at).sum::<f64>() / count;
    let (covariance, variance) = beats.iter().fold((0.0, 0.0), |(cov, var), beat| {
        let ordinal = beat.ordinal.to_f64().expect("fixture ordinal fits f64") - mean_ordinal;
        (cov + ordinal * (beat.at - mean_at), var + ordinal * ordinal)
    });
    let period = covariance / variance;
    let tempo = 60.0 / period;

    let strays: Vec<String> = beats
        .windows(2)
        .filter_map(|pair| {
            let local = 60.0
                * (pair[1].ordinal - pair[0].ordinal)
                    .to_f64()
                    .expect("fixture interval fits f64")
                / (pair[1].at - pair[0].at);
            ((local / tempo - 1.0).abs() > consts::TEMPO_TOLERANCE)
                .then(|| format!("{:.3}s {local:.2}", pair[0].at))
        })
        .collect();
    let off_line = beats
        .iter()
        .map(|beat| {
            (beat.at
                - mean_at
                - (beat.ordinal.to_f64().expect("fixture ordinal fits f64") - mean_ordinal)
                    * period)
                .abs()
        })
        .fold(0.0, f64::max);

    assert!(
        strays.is_empty() && off_line <= consts::LINE_TOLERANCE_SECONDS,
        "`{track}` at {tempo:.3} BPM over {} beats: {} intervals stray past {}, \
         farthest beat {off_line:.4}s off the tempo line; first strays (at, BPM): {:?}",
        beats.len(),
        strays.len(),
        consts::TEMPO_TOLERANCE,
        &strays[..strays.len().min(12)],
    );
}
