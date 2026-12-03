use kithara_test_utils::kithara;

#[path = "page_perf/pages.rs"]
mod pages;
#[path = "page_perf/reading.rs"]
mod reading;
use kithara_ui_gallery::{demo, fixture, sections};
use pages::{Fixture, Program, consts};

fn use_program(program: Program) {
    match program {
        Program::Buckets(counts) => {
            let _ = counts;
        }
        Program::Wheels(counts) | Program::Drag(counts) => {
            let _ = counts;
        }
        Program::Idle | Program::Tick => {}
    }
}

#[kithara::test]
fn measured_pages_are_gallery_pages_or_harness_owned() {
    let _ = consts::IMMEDIATE_FORMAT;
    let fixture = Fixture::default();
    let _ = fixture.config();
    let tabs = sections::pages();
    let demos = sections::modules();
    let unmeasured: Vec<_> = tabs
        .iter()
        .chain(demos)
        .copied()
        .filter(|tab| {
            !consts::PAGES
                .iter()
                .any(|page| page.own.is_none() && page.tab == *tab)
        })
        .collect();
    println!("unmeasured gallery pages: {unmeasured:?}");
    for page in consts::PAGES {
        let _ = fixture.compiled(page);
        use_program(page.program);
        let _ = (page.frames, page.moving, page.pointer_at, page.fenced);
        assert!(
            page.own.is_some() || tabs.contains(&page.tab),
            "page is not a gallery page or harness-owned: {}",
            page.name
        );
    }
}

mod reading_tests {
    use kithara_test_utils::kithara;
    use kithara_ui::render::{ReadValue, WaveBands, WaveBucket, WaveformView};

    use super::reading::Reading;

    fn waveform(buckets: &[WaveBucket], revision: u64) -> WaveformView<'_> {
        WaveformView {
            buckets,
            revision,
            bands: WaveBands::Four,
            beats: &[],
            cues: &[],
            downbeats: &[],
            unready: &[],
            bpm: None,
            r#loop: None,
        }
    }

    #[kithara::test]
    fn growing_revision_with_frozen_buckets_is_not_bucket_motion() {
        let buckets = [WaveBucket {
            left: [8, 16, 24, 32],
            right: [40, 48, 56, 64],
        }];
        let before_view = waveform(&buckets, 1);
        let after_view = WaveformView {
            revision: 2,
            ..before_view
        };
        assert_eq!(before_view.buckets, after_view.buckets);
        assert!(after_view.revision > before_view.revision);
        let before = Reading::of(ReadValue::Waveform(before_view)).expect("waveform reading");
        let after = Reading::of(ReadValue::Waveform(after_view)).expect("waveform reading");
        assert_ne!(before, after);
        assert!(!before.buckets_moved(after));
    }

    #[kithara::test]
    fn either_channel_can_supply_bucket_motion() {
        let bucket = WaveBucket {
            left: [8, 16, 24, 32],
            right: [40, 48, 56, 64],
        };
        let before =
            Reading::of(ReadValue::Waveform(waveform(&[bucket], 1))).expect("waveform reading");
        for changed in [
            WaveBucket {
                left: [9, 16, 24, 32],
                ..bucket
            },
            WaveBucket {
                right: [41, 48, 56, 64],
                ..bucket
            },
        ] {
            let after = Reading::of(ReadValue::Waveform(waveform(&[changed], 2)))
                .expect("waveform reading");
            assert!(before.buckets_moved(after));
        }
    }
}
