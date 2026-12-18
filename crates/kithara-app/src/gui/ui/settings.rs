use std::{cell::RefCell, rc::Rc};

use ::kithara::{
    platform::time::Duration,
    ui::{
        app::{App, Ui},
        draw::Pt,
        interact::{Input, Key, Modifiers, Scroll},
        render::ReadValue,
    },
};
use kithara_app_library::Registration;
use kithara_test_utils::kithara;

use crate::{
    engine::EngineSnapshot,
    gui::{
        retained::Studio,
        test_fixture::{
            Calls, Probe,
            retained::{click, laid, press, studio, studio_with_snapshot},
        },
    },
};

const TALL: (u32, u32) = (1280, 760);

type Told = Rc<RefCell<Calls>>;

fn sections() -> (Vec<Registration>, Told, Told) {
    let (alpha, alpha_calls) = Probe::section("alpha", "ALPHA");
    let (beta, beta_calls) = Probe::section("beta", "BETA");
    (vec![alpha, beta], alpha_calls, beta_calls)
}

fn escape(ui: &mut Ui<'_, Studio>) {
    ui.input(Input::KeyPressed {
        key: Key::Escape,
        modifiers: Modifiers::default(),
        text: None,
    });
    ui.input(Input::KeyReleased {
        key: Key::Escape,
        modifiers: Modifiers::default(),
    });
}

fn open(ui: &mut Ui<'_, Studio>, bar: &str) {
    press(ui, &format!("{bar}/settings-open"));
}

fn standing(ui: &mut Ui<'_, Studio>) -> Vec<&'static str> {
    const BARS: [&str; 2] = ["bar", "micro-bar"];

    BARS.into_iter()
        .filter(|bar| laid(ui, &format!("{bar}/settings/close-icon")).is_some())
        .collect()
}

/// Each bar opens one window at the first section, its nav turns the
/// section, a section's write reaches only its plugin, and each closer
/// but a press on the scrim shuts the window.
#[kithara::test(native, timeout(Long))]
fn each_bar_opens_one_window_that_turns_routes_writes_and_closes() {
    const SHORT: (u32, u32) = (1280, 480);
    for (size, bar) in [(TALL, "bar"), (SHORT, "micro-bar")] {
        let (plugins, alpha, beta) = sections();
        studio(plugins, size, |ui| {
            let row = |id: &str| format!("{bar}/settings/detail/{id}/row-face");
            assert!(standing(ui).is_empty(), "{bar}: the window starts shut");
            open(ui, bar);
            assert_eq!(standing(ui), [bar], "{bar}: one window opens");
            assert!(laid(ui, &row("alpha")).is_some());
            assert!(laid(ui, &row("beta")).is_none());

            press(ui, &format!("{bar}/settings/nav/beta/item"));
            assert!(laid(ui, &row("alpha")).is_none());
            press(ui, &row("beta"));
            assert_eq!(beta.borrow().written, ["toggle"]);
            assert!(alpha.borrow().written.is_empty(), "alpha hears nothing");

            for closer in ["close", "done", "escape", "scrim"] {
                if standing(ui).is_empty() {
                    open(ui, bar);
                }
                match closer {
                    "escape" => escape(ui),
                    "scrim" => click(ui, Pt { x: 4.0, y: 4.0 }),
                    "close" => press(ui, &format!("{bar}/settings/close-icon")),
                    _ => press(ui, &format!("{bar}/settings/{closer}-label")),
                }
                let left: &[&str] = if closer == "scrim" { &[bar] } else { &[] };
                assert_eq!(standing(ui), left, "{bar}: after `{closer}`");
            }
        });
    }
}

#[kithara::test(native)]
fn the_built_in_playback_section_stands_when_no_source_fills_the_settings() {
    studio(Vec::new(), TALL, |ui| {
        open(ui, "bar");
        assert!(
            laid(ui, "bar/settings/detail/settings-playback/crossfade-label").is_some(),
            "the built-in playback section remains first"
        );
        assert!(
            laid(ui, "bar/settings/detail/settings-playback/crossfade-unit").is_some(),
            "the crossfade row draws its unit control"
        );
    });
}

#[kithara::test(native)]
fn settings_edits_and_reads_the_crossfade_without_waiting_for_the_engine() {
    for (size, bar) in [(TALL, "bar"), ((1280, 480), "micro-bar")] {
        studio(Vec::new(), size, |ui| {
            let path = |id: &str| format!("{bar}/settings/detail/settings-playback/{id}");
            let scalar = |ui: &Ui<'_, Studio>, endpoint: &str| {
                ui.app().reads(|reads| match reads.get(endpoint) {
                    Some(ReadValue::Scalar(value)) => value,
                    other => panic!("{endpoint}: {other:?}"),
                })
            };
            open(ui, bar);
            let label = laid(ui, &path("crossfade-label")).expect("the row label stands");
            let value = laid(ui, &path("value")).expect("the Scalar stands");
            let unit = laid(ui, &path("crossfade-unit")).expect("the unit stands");
            assert_eq!(unit.h, 26.0);
            assert!(label.x + label.w <= value.x);
            assert!(value.x + value.w <= unit.x);
            assert_eq!(scalar(ui, "mix.crossfade_duration_unit_index"), 1.0);
            click(
                ui,
                Pt {
                    x: unit.x + unit.w / 4.0,
                    y: unit.y + unit.h / 2.0,
                },
            );
            assert_eq!(scalar(ui, "mix.crossfade_duration_unit_index"), 0.0);
            let before = scalar(ui, "mix.crossfade_duration_value");
            click(
                ui,
                Pt {
                    x: value.x + value.w / 2.0,
                    y: value.y + value.h / 2.0,
                },
            );
            ui.input(Input::Wheel(Scroll::lines(-1.0)));
            assert_eq!(scalar(ui, "mix.crossfade_duration_value"), before + 1.0);
            for _ in 0..3 {
                ui.frame(Duration::from_millis(16));
                assert_eq!(scalar(ui, "mix.crossfade_duration_unit_index"), 0.0);
                assert_eq!(scalar(ui, "mix.crossfade_duration_value"), before + 1.0);
            }
            click(
                ui,
                Pt {
                    x: unit.x + unit.w * 0.75,
                    y: unit.y + unit.h / 2.0,
                },
            );
            assert_eq!(scalar(ui, "mix.crossfade_duration_unit_index"), 1.0);
            assert_eq!(scalar(ui, "mix.crossfade_duration_value"), before + 1.0);
            escape(ui);
            assert!(standing(ui).is_empty());
        });
    }
}

#[kithara::test(native)]
fn built_in_audio_section_shows_output_refresh_and_diagnostic() {
    for reason in [None, Some("USB DAC disconnected")] {
        let mut snapshot = EngineSnapshot::unpublished();
        snapshot.output_device.reroute_reason = reason.map(str::to_owned);
        studio_with_snapshot(Vec::new(), TALL, snapshot, |ui| {
            open(ui, "bar");
            press(ui, "bar/settings/nav/audio/item");
            assert!(laid(ui, "bar/settings/detail/audio/heading").is_some());
            assert!(laid(ui, "bar/settings/detail/audio/refresh-label").is_some());
            assert!(laid(ui, "bar/settings/detail/audio/devices").is_some());
            ui.app().reads(|reads| {
                assert_eq!(
                    reads.get("audio.diagnostic"),
                    Some(ReadValue::Text(reason.unwrap_or_default()))
                );
            });
            assert_eq!(
                laid(ui, "bar/settings/detail/audio/diagnostic").is_some(),
                reason.is_some()
            );
        });
    }
}
