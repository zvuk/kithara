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
    deck::EqMode,
    engine::EngineSnapshot,
    gui::{
        retained::Studio,
        test_fixture::{
            Calls, Probe,
            retained::{
                click, laid, press, studio, studio_with_preferences, studio_with_preferences_in,
                studio_with_snapshot,
            },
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

fn nav(bar: &str, section: &str) -> String {
    format!("{bar}/settings/nav/{section}/item")
}

/// The number a plain endpoint answers.
fn plain(ui: &Ui<'_, Studio>, endpoint: &str) -> f64 {
    ui.app().reads(|reads| match reads.get(endpoint) {
        Some(ReadValue::Scalar(value)) => value,
        other => panic!("{endpoint}: {other:?}"),
    })
}

/// The number a keyed settings endpoint answers.
fn scalar(ui: &Ui<'_, Studio>, endpoint: &str, key: &str) -> f64 {
    let id = format!("{endpoint}@key={key}");
    ui.app().reads(|reads| match reads.get(&id) {
        Some(ReadValue::Scalar(value)) => value,
        other => panic!("{id}: {other:?}"),
    })
}

/// Whether a keyed settings endpoint answers true.
fn flag(ui: &Ui<'_, Studio>, endpoint: &str, key: &str) -> bool {
    let id = format!("{endpoint}@key={key}");
    ui.app().reads(|reads| match reads.get(&id) {
        Some(ReadValue::Bool(on)) => on,
        other => panic!("{id}: {other:?}"),
    })
}

/// The words a keyed settings endpoint answers.
fn words(ui: &Ui<'_, Studio>, endpoint: &str, key: &str) -> String {
    let id = format!("{endpoint}@key={key}");
    ui.app().reads(|reads| match reads.get(&id) {
        Some(ReadValue::Text(text)) => text.to_owned(),
        other => panic!("{id}: {other:?}"),
    })
}

/// Each bar opens one window at the first core section, its nav turns the
/// section, a section's write reaches only its plugin, and each closer but a
/// press on the scrim shuts the window.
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
            assert!(laid(ui, &row("alpha")).is_none(), "plugins stand after");
            assert!(laid(ui, &format!("{bar}/settings/detail/audio/heading")).is_some());

            press(ui, &nav(bar, "alpha"));
            assert!(laid(ui, &row("alpha")).is_some());
            assert!(laid(ui, &row("beta")).is_none());
            press(ui, &nav(bar, "beta"));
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

/// Core sections stand first, in the order the window seats them, and the
/// plugins follow under a label; a section with no row is not listed.
#[kithara::test(native)]
fn the_core_sections_stand_ahead_of_the_plugins_under_a_label() {
    let (plugins, _, _) = sections();
    studio(plugins, TALL, |ui| {
        open(ui, "bar");
        let order = [
            "audio",
            "settings-queue",
            "settings-transport",
            "settings-decks",
            "settings-mixer",
            "alpha",
            "beta",
        ];
        let mut previous = f32::MIN;
        for section in order {
            let y = laid(ui, &nav("bar", section))
                .unwrap_or_else(|| panic!("`{section}` is listed"))
                .y;
            assert!(y > previous, "`{section}` stands after the one before it");
            previous = y;
        }
        for absent in [
            "settings-sync",
            "settings-effects",
            "settings-control",
            "settings-diagnostics",
        ] {
            assert!(
                laid(ui, &nav("bar", absent)).is_none(),
                "`{absent}` seats no row"
            );
        }
        let label = laid(ui, "bar/settings/nav/alpha/plugin-label-text")
            .expect("the plugin block is labelled");
        let mixer = laid(ui, &nav("bar", "settings-mixer")).expect("mixer stands");
        let alpha = laid(ui, &nav("bar", "alpha")).expect("alpha stands");
        assert!(
            label.y > mixer.y,
            "the label stands under the core sections"
        );
        assert!(
            label.y < alpha.y,
            "the label stands over the plugin sections"
        );
        assert!(
            laid(ui, "bar/settings/nav/audio/plugin-label-text").is_none(),
            "a core section carries no plugin label"
        );
    });
}

/// A row shows what the app is configured with: the preference, then the
/// lower layers, then what the key's owner applies while no layer names it.
#[kithara::test(native)]
fn a_row_shows_the_value_the_app_is_configured_with() {
    for (preferences, expected) in [
        ("", 100.0),
        (
            "app:\n  analysis_chunk_seconds: 16\nqueue:\n  max_history_size: 250\n",
            250.0,
        ),
    ] {
        studio_with_preferences(
            Vec::new(),
            TALL,
            EngineSnapshot::unpublished(),
            preferences,
            |ui| {
                open(ui, "bar");
                press(ui, &nav("bar", "settings-queue"));
                assert_eq!(
                    scalar(
                        ui,
                        "settings.value.queue.max_history_size",
                        "queue.max_history_size"
                    ),
                    expected
                );
                assert_eq!(
                    words(
                        ui,
                        "settings.text.queue.max_history_size",
                        "queue.max_history_size"
                    ),
                    expected.to_string()
                );
            },
        );
    }
}

/// A value the document refuses leaves the row at its previous value and says
/// why: `app.waveform_fold` is a non-zero number, and a step down from one
/// lands on zero.
#[kithara::test(native)]
fn a_refused_write_restores_the_row_and_says_why() {
    studio(Vec::new(), TALL, |ui| {
        open(ui, "bar");
        press(ui, &nav("bar", "settings-decks"));
        let value =
            laid(ui, "bar/settings/detail/settings-decks/fold/value").expect("the fold row stands");
        assert_eq!(
            scalar(ui, "settings.value.app.waveform_fold", "app.waveform_fold"),
            1.0
        );
        click(
            ui,
            Pt {
                x: value.x + value.w / 2.0,
                y: value.y + value.h / 2.0,
            },
        );
        ui.input(Input::Wheel(Scroll::lines(1.0)));
        assert_eq!(
            scalar(ui, "settings.value.app.waveform_fold", "app.waveform_fold"),
            1.0,
            "the refused write leaves the row where it was"
        );
        assert!(
            !words(ui, "settings.refusal", "app.waveform_fold").is_empty(),
            "the row says why the write was refused"
        );
    });
}

/// A key that takes effect at the next start shows the notice once it is
/// written, and the notice clears with the preference.
#[kithara::test(native)]
fn a_next_start_row_says_when_its_value_waits_for_a_restart() {
    studio(Vec::new(), TALL, |ui| {
        open(ui, "bar");
        press(ui, &nav("bar", "settings-transport"));
        let control = laid(ui, "bar/settings/detail/settings-transport/gapless/control")
            .expect("the gapless row stands");
        assert!(flag(
            ui,
            "settings.restart_pending_hidden",
            "queue.settings.gapless"
        ));
        click(
            ui,
            Pt {
                x: control.x + control.w / 2.0,
                y: control.y + control.h / 2.0,
            },
        );
        assert!(flag(
            ui,
            "settings.value.queue.settings.gapless",
            "queue.settings.gapless"
        ));
        assert!(!flag(
            ui,
            "settings.restart_pending_hidden",
            "queue.settings.gapless"
        ));
        assert!(
            laid(
                ui,
                "bar/settings/detail/settings-transport/gapless/notice-text"
            )
            .is_some(),
            "the row shows the restart notice"
        );
    });
}

/// A key the app changes at run time moves at once and shows no notice.
#[kithara::test(native)]
fn a_now_row_shows_the_value_in_force_and_no_notice() {
    let mut snapshot = EngineSnapshot::unpublished();
    snapshot.eq_mode = EqMode::FourBand;
    studio_with_snapshot(Vec::new(), TALL, snapshot, |ui| {
        open(ui, "bar");
        press(ui, &nav("bar", "settings-mixer"));
        assert_eq!(
            scalar(ui, "settings.value.app.eq_bands", "app.eq_bands"),
            1.0
        );
        assert!(flag(ui, "settings.restart_pending_hidden", "app.eq_bands"));
    });
}

/// RESET clears the preferences of the section the window stands on, leaves
/// every other section alone, and disables itself once nothing is left.
#[kithara::test(native)]
fn reset_clears_one_section_only_and_disables_itself() {
    studio(Vec::new(), TALL, |ui| {
        open(ui, "bar");
        press(ui, &nav("bar", "settings-transport"));
        let gapless = laid(ui, "bar/settings/detail/settings-transport/gapless/control")
            .expect("the gapless row stands");
        click(
            ui,
            Pt {
                x: gapless.x + gapless.w / 2.0,
                y: gapless.y + gapless.h / 2.0,
            },
        );

        press(ui, &nav("bar", "settings-decks"));
        let fold =
            laid(ui, "bar/settings/detail/settings-decks/fold/value").expect("the fold row stands");
        click(
            ui,
            Pt {
                x: fold.x + fold.w / 2.0,
                y: fold.y + fold.h / 2.0,
            },
        );
        ui.input(Input::Wheel(Scroll::lines(-1.0)));
        assert_eq!(
            scalar(ui, "settings.value.app.waveform_fold", "app.waveform_fold"),
            2.0
        );

        press(ui, &nav("bar", "settings-transport"));
        assert_eq!(
            ui.app().reads(|reads| matches!(
                reads.get("settings.reset_enabled"),
                Some(ReadValue::Bool(true))
            )),
            true,
            "RESET is enabled while the section holds a preference"
        );
        press(ui, "bar/settings/reset-label");
        assert!(!flag(
            ui,
            "settings.value.queue.settings.gapless",
            "queue.settings.gapless"
        ));
        assert!(flag(
            ui,
            "settings.restart_pending_hidden",
            "queue.settings.gapless"
        ));
        assert_eq!(
            scalar(ui, "settings.value.app.waveform_fold", "app.waveform_fold"),
            2.0,
            "the other section keeps its preference"
        );
        assert_eq!(
            ui.app().reads(|reads| matches!(
                reads.get("settings.reset_enabled"),
                Some(ReadValue::Bool(false))
            )),
            true,
            "RESET disables itself once the section holds nothing"
        );
    });
}

/// The header and footer stay where they are while both scroll containers hold
/// more than their viewport shows.
#[kithara::test(native)]
fn the_list_and_the_rows_scroll_between_a_fixed_header_and_footer() {
    const PLUGINS: [&str; 12] = [
        "p0", "p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10", "p11",
    ];
    let plugins = PLUGINS
        .iter()
        .map(|id| Probe::section(id, "PLUGIN").0)
        .collect();
    studio(plugins, (1280, 480), |ui| {
        open(ui, "micro-bar");
        let header = laid(ui, "micro-bar/settings/title").expect("the header stands");
        let footer = laid(ui, "micro-bar/settings/done-label").expect("the footer stands");
        let list = laid(ui, "micro-bar/settings/nav/audio/item").expect("the list stands");
        let rows = laid(ui, "micro-bar/settings/detail/audio/heading").expect("the rows stand");
        let last = laid(ui, "micro-bar/settings/nav/p11/item").expect("the last section stands");

        assert!(
            header.y + header.h <= list.y,
            "the list starts under the header"
        );
        assert!(rows.y < footer.y, "the rows end over the footer");
        assert!(
            last.y + last.h > list.y + 280.0,
            "the list holds more sections than its viewport shows"
        );

        ui.frame(Duration::from_millis(16));
        assert_eq!(
            laid(ui, "micro-bar/settings/title")
                .expect("the header stands")
                .y,
            header.y,
            "the header stays where it was"
        );
        assert_eq!(
            laid(ui, "micro-bar/settings/done-label")
                .expect("the footer stands")
                .y,
            footer.y,
            "the footer stays where it was"
        );
    });
}

/// A row says nothing about a restart while it shows the value the app
/// started with, whatever the window wrote on the way there.
#[kithara::test(native)]
fn a_row_that_returns_to_its_startup_value_asks_for_no_restart() {
    studio(Vec::new(), TALL, |ui| {
        open(ui, "bar");
        press(ui, &nav("bar", "settings-queue"));
        let order = laid(ui, "bar/settings/detail/settings-queue/order/control")
            .expect("the playback order row stands");
        let at = |ui: &Ui<'_, Studio>| {
            scalar(
                ui,
                "settings.value.queue.playback_order",
                "queue.playback_order",
            )
        };
        let hidden = |ui: &Ui<'_, Studio>| {
            flag(
                ui,
                "settings.restart_pending_hidden",
                "queue.playback_order",
            )
        };
        assert_eq!(at(ui), 0.0, "the app started in order");
        assert!(hidden(ui), "the startup value waits for nothing");

        let half = order.w / 2.0;
        click(
            ui,
            Pt {
                x: order.x + half * 1.5,
                y: order.y + order.h / 2.0,
            },
        );
        assert_eq!(at(ui), 1.0, "shuffle stands at the second option");
        assert!(!hidden(ui), "a changed value waits for a restart");

        ui.frame(Duration::from_millis(16));
        let order = laid(ui, "bar/settings/detail/settings-queue/order/control")
            .expect("the playback order row stands");
        let half = order.w / 2.0;
        click(
            ui,
            Pt {
                x: order.x + half * 0.5,
                y: order.y + order.h / 2.0,
            },
        );
        assert_eq!(at(ui), 0.0, "the row is back at the startup value");
        assert!(hidden(ui), "the startup value waits for nothing");
    });
}

/// A row whose key the document leaves unset shows the owner's own default,
/// and writing that option back leaves the key unset.
#[kithara::test(native)]
fn the_block_size_row_shows_the_backend_default_and_can_return_to_it() {
    studio(Vec::new(), TALL, |ui| {
        open(ui, "bar");
        let block =
            laid(ui, "bar/settings/detail/audio/block/control").expect("the block size row stands");
        let at = |ui: &Ui<'_, Studio>| {
            scalar(
                ui,
                "settings.value.app.output_block_frames",
                "app.output_block_frames",
            )
        };
        assert_eq!(at(ui), 0.0, "the document names no block size");

        let quarter = block.w / 6.0;
        click(
            ui,
            Pt {
                x: block.x + quarter * 1.5,
                y: block.y + block.h / 2.0,
            },
        );
        assert_eq!(at(ui), 1.0, "an explicit block size stands at its option");

        click(
            ui,
            Pt {
                x: block.x + quarter * 0.5,
                y: block.y + block.h / 2.0,
            },
        );
        assert_eq!(at(ui), 0.0, "the backend default is back");
    });
}

/// A write the preferences owner cannot persist leaves the row at the value it
/// had and says why.
#[kithara::test(native)]
fn a_write_the_owner_cannot_persist_returns_the_row_and_says_why() {
    studio_with_preferences_in(
        Vec::new(),
        TALL,
        EngineSnapshot::unpublished(),
        "",
        false,
        |ui| {
            open(ui, "bar");
            press(ui, &nav("bar", "settings-queue"));
            let order = laid(ui, "bar/settings/detail/settings-queue/order/control")
                .expect("the playback order row stands");
            let half = order.w / 2.0;
            click(
                ui,
                Pt {
                    x: order.x + half * 1.5,
                    y: order.y + order.h / 2.0,
                },
            );
            assert_eq!(
                scalar(
                    ui,
                    "settings.value.queue.playback_order",
                    "queue.playback_order"
                ),
                1.0,
                "the row shows what it wrote"
            );

            ::kithara::platform::thread::sleep(Duration::from_millis(250));
            ui.frame(Duration::from_millis(16));
            assert_eq!(
                scalar(
                    ui,
                    "settings.value.queue.playback_order",
                    "queue.playback_order"
                ),
                0.0,
                "the row is back at the value it had"
            );
            assert!(
                !words(ui, "settings.refusal", "queue.playback_order").is_empty(),
                "the row says why"
            );
        },
    );
}

#[kithara::test(native)]
fn settings_edits_and_reads_the_crossfade_without_waiting_for_the_engine() {
    for (size, bar) in [(TALL, "bar"), ((1280, 480), "micro-bar")] {
        studio(Vec::new(), size, |ui| {
            let path = |id: &str| format!("{bar}/settings/detail/settings-transport/{id}");
            open(ui, bar);
            press(ui, &format!("{bar}/settings/nav/settings-transport/item"));
            let label = laid(ui, &path("crossfade-label")).expect("the row label stands");
            let value = laid(ui, &path("value")).expect("the Scalar stands");
            let unit = laid(ui, &path("crossfade-unit")).expect("the unit stands");
            assert_eq!(unit.h, 26.0);
            assert!(label.x + label.w <= value.x);
            assert!(value.x + value.w <= unit.x);
            assert_eq!(plain(ui, "mix.crossfade_duration_unit_index"), 1.0);
            click(
                ui,
                Pt {
                    x: unit.x + unit.w / 4.0,
                    y: unit.y + unit.h / 2.0,
                },
            );
            assert_eq!(plain(ui, "mix.crossfade_duration_unit_index"), 0.0);
            let before = plain(ui, "mix.crossfade_duration_value");
            click(
                ui,
                Pt {
                    x: value.x + value.w / 2.0,
                    y: value.y + value.h / 2.0,
                },
            );
            ui.input(Input::Wheel(Scroll::lines(-1.0)));
            assert_eq!(plain(ui, "mix.crossfade_duration_value"), before + 1.0);
            for _ in 0..3 {
                ui.frame(Duration::from_millis(16));
                assert_eq!(plain(ui, "mix.crossfade_duration_unit_index"), 0.0);
                assert_eq!(plain(ui, "mix.crossfade_duration_value"), before + 1.0);
            }
            click(
                ui,
                Pt {
                    x: unit.x + unit.w * 0.75,
                    y: unit.y + unit.h / 2.0,
                },
            );
            assert_eq!(plain(ui, "mix.crossfade_duration_unit_index"), 1.0);
            assert_eq!(plain(ui, "mix.crossfade_duration_value"), before + 1.0);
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
            press(ui, &nav("bar", "audio"));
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
