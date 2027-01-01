use std::{cell::RefCell, rc::Rc};

use ::kithara::{
    platform::time::Duration,
    ui::{
        app::{App, Ui},
        draw::{Pt, Rect},
        interact::{Input, Key, MOUSE, Modifiers, PointerInput, PointerPhase, Scroll},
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
                click, laid, press, studio, studio_with_preferences_in, studio_with_snapshot,
            },
        },
    },
};

mod consts {
    pub(super) const SHORT: (u32, u32) = (1280, 480);
    pub(super) const TALL: (u32, u32) = (1280, 760);
}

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

fn plain(ui: &Ui<'_, Studio>, endpoint: &str) -> f64 {
    ui.app().reads(|reads| match reads.get(endpoint) {
        Some(ReadValue::Scalar(value)) => value,
        other => panic!("{endpoint}: {other:?}"),
    })
}

fn scalar(ui: &Ui<'_, Studio>, key: &str) -> f64 {
    let id = format!("settings.value.{key}@key={key}");
    plain(ui, &id)
}

fn flag(ui: &Ui<'_, Studio>, endpoint: &str, key: &str) -> bool {
    let id = if key.is_empty() {
        endpoint.to_owned()
    } else {
        format!("{endpoint}@key={key}")
    };
    ui.app().reads(|reads| match reads.get(&id) {
        Some(ReadValue::Bool(on)) => on,
        other => panic!("{id}: {other:?}"),
    })
}

fn pending(ui: &Ui<'_, Studio>, key: &str) -> bool {
    !flag(ui, "settings.restart_pending_hidden", key)
}

fn words(ui: &Ui<'_, Studio>, endpoint: &str, key: &str) -> String {
    let id = format!("{endpoint}@key={key}");
    ui.app().reads(|reads| match reads.get(&id) {
        Some(ReadValue::Text(text)) => text.to_owned(),
        other => panic!("{id}: {other:?}"),
    })
}

fn rect(ui: &mut Ui<'_, Studio>, path: &str) -> Rect {
    laid(ui, path).unwrap_or_else(|| panic!("{path} must be laid out"))
}

fn wheel(ui: &mut Ui<'_, Studio>, viewport: Rect) {
    ui.input(Input::Pointer(PointerInput::new(
        MOUSE,
        None,
        PointerPhase::Move,
        Some(Pt {
            x: viewport.x + 5.0,
            y: viewport.y + 5.0,
        }),
        1,
    )));
    ui.input(Input::Wheel(Scroll::lines(-2.0)));
    ui.frame(Duration::from_millis(16));
}

fn choose(ui: &mut Ui<'_, Studio>, row: Rect, fraction: f32) {
    click(
        ui,
        Pt {
            x: row.x + row.w * fraction,
            y: row.y + row.h / 2.0,
        },
    );
}

#[kithara::test(native, timeout(Long))]
fn each_bar_opens_one_window_that_turns_routes_writes_and_closes() {
    for (size, bar) in [(consts::TALL, "bar"), (consts::SHORT, "micro-bar")] {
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

#[kithara::test(native)]
fn the_core_sections_stand_ahead_of_the_plugins_under_a_label() {
    let (plugins, _, _) = sections();
    studio(plugins, consts::TALL, |ui| {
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
        let label = rect(ui, "bar/settings/nav/alpha/plugin-label-text");
        let mixer = rect(ui, &nav("bar", "settings-mixer"));
        let alpha = rect(ui, &nav("bar", "alpha"));
        assert!(label.y > mixer.y);
        assert!(label.y < alpha.y);
        assert!(laid(ui, "bar/settings/nav/audio/plugin-label-text").is_none());
    });
}

#[kithara::test(native)]
fn preferences_expose_timing_without_duplicating_master_controls() {
    studio(Vec::new(), consts::TALL, |ui| {
        open(ui, "bar");
        assert_eq!(standing(ui), ["bar"]);
        assert!(scalar(ui, "limiter.release_ms") > 0.0);
        assert!(scalar(ui, "limiter.lookahead_ms").is_finite());
        ui.app().reads(|reads| {
            for key in [
                "recording.folder",
                "recording.format",
                "recording.pre_gain",
                "recording.gain",
                "limiter.ceiling",
                "master.limiter.ceiling",
                "broadcast.on",
                "broadcast.on_air",
                "broadcast.lan",
                "broadcast.lan_enabled",
            ] {
                for endpoint in ["value", "text"] {
                    let id = format!("settings.{endpoint}.{key}@key={key}");
                    assert!(reads.get(&id).is_none(), "{id}");
                }
            }
        });
    });
}

#[kithara::test(native)]
fn a_row_shows_the_value_the_app_is_configured_with() {
    for (preferences, expected) in [
        ("", 100.0),
        (
            "app:\n  analysis_chunk_seconds: 16\nqueue:\n  max_history_size: 250\n",
            250.0,
        ),
    ] {
        studio_with_preferences_in(
            Vec::new(),
            consts::TALL,
            EngineSnapshot::unpublished(),
            preferences,
            true,
            |ui| {
                open(ui, "bar");
                press(ui, &nav("bar", "settings-queue"));
                assert_eq!(scalar(ui, "queue.max_history_size"), expected);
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

#[kithara::test(native)]
fn a_refused_write_restores_the_row_and_says_why() {
    studio(Vec::new(), consts::TALL, |ui| {
        open(ui, "bar");
        press(ui, &nav("bar", "settings-decks"));
        assert_eq!(scalar(ui, "app.waveform_fold"), 1.0);
        press(ui, "bar/settings/detail/settings-decks/fold/value");
        ui.input(Input::Wheel(Scroll::lines(1.0)));
        assert_eq!(scalar(ui, "app.waveform_fold"), 1.0);
        assert!(!words(ui, "settings.refusal", "app.waveform_fold").is_empty());
    });
}

fn settings_row(ui: &mut Ui<'_, Studio>, row: &str) -> [Rect; 4] {
    ["label", "reason", "notice-text", "control"]
        .map(|slot| rect(ui, &format!("bar/settings/detail/{row}/{slot}")))
}

#[kithara::test(native)]
fn a_next_start_row_says_when_its_value_waits_for_a_restart() {
    let key = "queue.settings.gapless";
    studio(Vec::new(), consts::TALL, |ui| {
        open(ui, "bar");
        press(ui, &nav("bar", "settings-transport"));
        assert!(!pending(ui, key));
        let row = "settings-transport/gapless";
        let before = settings_row(ui, row);
        let notice = "bar/settings/detail/settings-transport/gapless/notice-text";
        assert_eq!(ui.ink_of(notice).unwrap().a, 0.0);
        press(ui, "bar/settings/detail/settings-transport/gapless/control");
        assert_eq!(before, settings_row(ui, row));
        assert!(flag(ui, "settings.value.queue.settings.gapless", key));
        assert!(pending(ui, key));
        assert!(ui.ink_of(notice).unwrap().a > 0.0);
    });
}

#[kithara::test(native)]
fn a_now_row_shows_the_value_in_force_and_no_notice() {
    let mut snapshot = EngineSnapshot::unpublished();
    snapshot.eq_mode = EqMode::FourBand;
    studio_with_snapshot(Vec::new(), consts::TALL, snapshot, |ui| {
        open(ui, "bar");
        press(ui, &nav("bar", "settings-mixer"));
        assert_eq!(scalar(ui, "app.eq_bands"), 1.0);
        assert!(!pending(ui, "app.eq_bands"));
    });
}

#[kithara::test(native)]
fn reset_clears_one_section_only_and_disables_itself() {
    studio(Vec::new(), consts::TALL, |ui| {
        open(ui, "bar");
        press(ui, &nav("bar", "settings-transport"));
        press(ui, "bar/settings/detail/settings-transport/gapless/control");

        press(ui, &nav("bar", "settings-decks"));
        press(ui, "bar/settings/detail/settings-decks/fold/value");
        ui.input(Input::Wheel(Scroll::lines(-1.0)));
        assert_eq!(scalar(ui, "app.waveform_fold"), 2.0);

        press(ui, &nav("bar", "settings-transport"));
        assert!(flag(ui, "settings.reset_enabled", ""));
        press(ui, "bar/settings/reset-label");
        assert!(!flag(
            ui,
            "settings.value.queue.settings.gapless",
            "queue.settings.gapless"
        ));
        assert!(!pending(ui, "queue.settings.gapless"));
        assert_eq!(scalar(ui, "app.waveform_fold"), 2.0);
        assert!(!flag(ui, "settings.reset_enabled", ""));
    });
}

#[kithara::test(native)]
fn the_list_and_the_rows_scroll_between_a_fixed_header_and_footer() {
    const PLUGINS: [&str; 12] = [
        "p0", "p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10", "p11",
    ];
    let plugins = PLUGINS
        .iter()
        .map(|id| Probe::section(id, "PLUGIN").0)
        .collect();
    studio(plugins, consts::SHORT, |ui| {
        open(ui, "micro-bar");
        let header = rect(ui, "micro-bar/settings/title");
        let footer = rect(ui, "micro-bar/settings/done-label");
        let list = rect(ui, "micro-bar/settings/nav/audio/item");
        let rows = rect(ui, "micro-bar/settings/detail/audio/heading");
        let last = rect(ui, "micro-bar/settings/nav/p11/item");

        assert!(header.y + header.h <= list.y);
        assert!(rows.y < footer.y);
        assert!(last.y + last.h > list.y + 280.0);

        wheel(ui, list);
        let moved = rect(ui, "micro-bar/settings/nav/audio/item");
        let moved_last = rect(ui, "micro-bar/settings/nav/p11/item");
        let offset = list.y - moved.y;
        assert!(offset > 0.0, "wheel advances the scroll offset");
        assert_eq!(last.y - moved_last.y, offset, "same displacement");
        assert_eq!(
            laid(ui, "micro-bar/settings/detail/audio/heading"),
            Some(rows)
        );
        let refresh = rect(ui, "micro-bar/settings/detail/audio/refresh-label");
        wheel(ui, rows);
        let offset = rows.y - rect(ui, "micro-bar/settings/detail/audio/heading").y;
        assert!(offset > 0.0, "detail scroll advances");
        assert_eq!(
            refresh.y - rect(ui, "micro-bar/settings/detail/audio/refresh-label").y,
            offset
        );
        assert_eq!(rect(ui, "micro-bar/settings/nav/audio/item"), moved);
        assert_eq!(rect(ui, "micro-bar/settings/title"), header);
        assert_eq!(rect(ui, "micro-bar/settings/done-label"), footer);
    });
}

#[kithara::test(native)]
fn a_row_that_returns_to_its_startup_value_asks_for_no_restart() {
    let key = "queue.playback_order";
    studio(Vec::new(), consts::TALL, |ui| {
        open(ui, "bar");
        press(ui, &nav("bar", "settings-queue"));
        let before = settings_row(ui, "settings-queue/order");
        let order = before[3];
        assert_eq!(scalar(ui, key), 0.0);
        assert!(!pending(ui, key));

        choose(ui, order, 1.5 / 2.0);
        assert_eq!(scalar(ui, key), 1.0);
        assert!(pending(ui, key));

        ui.frame(Duration::from_millis(16));
        assert_eq!(before, settings_row(ui, "settings-queue/order"));
        choose(ui, order, 0.5 / 2.0);
        assert_eq!(scalar(ui, key), 0.0);
        assert!(!pending(ui, key));
        assert_eq!(before, settings_row(ui, "settings-queue/order"));
    });
}

#[kithara::test(native)]
fn the_block_size_row_shows_the_backend_default_and_can_return_to_it() {
    studio(Vec::new(), consts::TALL, |ui| {
        open(ui, "bar");
        let block = rect(ui, "bar/settings/detail/audio/block/control");
        assert_eq!(scalar(ui, "app.output_block_frames"), 0.0);

        choose(ui, block, 1.5 / 6.0);
        assert_eq!(scalar(ui, "app.output_block_frames"), 1.0);

        choose(ui, block, 0.5 / 6.0);
        assert_eq!(scalar(ui, "app.output_block_frames"), 0.0);
    });
}

#[kithara::test(native)]
fn a_write_the_owner_cannot_persist_returns_the_row_and_says_why() {
    studio_with_preferences_in(
        Vec::new(),
        consts::TALL,
        EngineSnapshot::unpublished(),
        "",
        false,
        |ui| {
            open(ui, "bar");
            press(ui, &nav("bar", "settings-queue"));
            let before = settings_row(ui, "settings-queue/order");
            let order = before[3];

            choose(ui, order, 1.5 / 2.0);
            assert_eq!(scalar(ui, "queue.playback_order"), 1.0);

            ::kithara::platform::thread::sleep(Duration::from_millis(250));
            ui.frame(Duration::from_millis(16));
            assert_eq!(scalar(ui, "queue.playback_order"), 0.0);
            assert!(!words(ui, "settings.refusal", "queue.playback_order").is_empty());
            assert_eq!(before, settings_row(ui, "settings-queue/order"));
        },
    );
}

#[kithara::test(native)]
fn settings_edits_and_reads_the_crossfade_without_waiting_for_the_engine() {
    for (size, bar) in [(consts::TALL, "bar"), (consts::SHORT, "micro-bar")] {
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
    const DIAGNOSTIC_HEIGHT: f32 = 18.0;
    let mut baseline = None;
    for reason in [None, Some("USB DAC disconnected")] {
        let mut snapshot = EngineSnapshot::unpublished();
        snapshot.output_device.reroute_reason = reason.map(str::to_owned);
        studio_with_snapshot(Vec::new(), consts::TALL, snapshot, |ui| {
            open(ui, "bar");
            press(ui, &nav("bar", "audio"));
            assert!(laid(ui, "bar/settings/detail/audio/heading").is_some());
            assert!(laid(ui, "bar/settings/detail/audio/refresh-label").is_some());
            ui.app().reads(|reads| {
                assert_eq!(
                    reads.get("audio.diagnostic"),
                    Some(ReadValue::Text(reason.unwrap_or_default()))
                );
            });
            let boxes = ["diagnostic", "devices", "rate/control", "block/control"]
                .map(|slot| rect(ui, &format!("bar/settings/detail/audio/{slot}")));
            assert_eq!(boxes[0].h, DIAGNOSTIC_HEIGHT);
            if let Some(before) = baseline.replace(boxes) {
                assert_eq!(before, boxes);
            }
        });
    }
}

fn hover(ui: &mut Ui<'_, Studio>, at: Pt) {
    ui.input(Input::Pointer(PointerInput::new(
        MOUSE,
        None,
        PointerPhase::Move,
        Some(at),
        0,
    )));
}

fn assert_inside(inner: Rect, outer: Rect) {
    assert!(inner.x >= outer.x, "{inner:?} left of {outer:?}");
    assert!(
        inner.x + inner.w <= outer.x + outer.w,
        "{inner:?} right of {outer:?}"
    );
    assert!(inner.y >= outer.y, "{inner:?} above {outer:?}");
    assert!(
        inner.y + inner.h <= outer.y + outer.h,
        "{inner:?} below {outer:?}"
    );
}

fn assert_fixed_heights(ui: &mut Ui<'_, Studio>, bar: &str, modal: Rect, nav_item: Rect) {
    let row =
        laid(ui, &format!("{bar}/settings/detail/alpha/row-face")).expect("the section row stands");
    let config =
        laid(ui, &format!("{bar}/settings/config-label")).expect("the footer label stands");
    let done = laid(ui, &format!("{bar}/settings/done-label")).expect("the DONE button stands");

    assert_eq!(row.y - modal.y, 32.0, "header keeps 32 px height");
    assert_eq!(row.h, 36.0, "row keeps 36 px height");
    assert_eq!(nav_item.h, 30.0, "nav item keeps 30 px height");
    assert_eq!(config.h, 34.0, "footer keeps 34 px height");
    assert_eq!(
        (modal.y + modal.h) - config.y,
        34.0,
        "footer stands flush at the bottom of the modal"
    );
    assert_inside(done, modal);
}

#[kithara::test(native)]
fn settings_size_fills_880_by_560_centred_in_a_large_window() {
    let (plugins, _, _) = sections();
    studio(plugins, (1600, 900), |ui| {
        open(ui, "bar");
        let modal = laid(ui, "bar/settings/window").expect("the modal stands");
        assert_eq!(
            modal,
            Rect {
                x: 360.0,
                y: 170.0,
                w: 880.0,
                h: 560.0,
            }
        );
        let nav = laid(ui, "bar/settings/nav/alpha/item").expect("the full nav list stands");
        assert_eq!(nav.w, 198.0);
        assert!(laid(ui, "bar/settings/nav-icon/alpha/item").is_none());
        press(ui, "bar/settings/nav/alpha/item");
        assert_fixed_heights(ui, "bar", modal, nav);
    });
}

#[kithara::test(native)]
fn settings_size_fits_short_window_with_margin_and_keeps_fixed_heights() {
    let (plugins, _, _) = sections();
    studio(plugins, (1000, 480), |ui| {
        open(ui, "micro-bar");
        let modal = laid(ui, "micro-bar/settings/window").expect("the modal stands");
        assert_eq!(
            modal,
            Rect {
                x: 60.0,
                y: 24.0,
                w: 880.0,
                h: 432.0,
            }
        );
        let nav = laid(ui, "micro-bar/settings/nav/alpha/item").expect("the full nav list stands");
        assert_eq!(nav.w, 198.0);
        press(ui, "micro-bar/settings/nav/alpha/item");
        assert_fixed_heights(ui, "micro-bar", modal, nav);
    });
}

#[kithara::test(native)]
fn settings_size_shows_icon_rail_under_640_and_resizes_in_one_frame() {
    let (plugins, _, _) = sections();
    studio(plugins, (1600, 900), |ui| {
        open(ui, "bar");
        let wide = laid(ui, "bar/settings/window").expect("the modal stands wide");
        assert_eq!((wide.w, wide.h), (880.0, 560.0));
        assert!(laid(ui, "bar/settings/nav/alpha/item").is_some());
        assert!(laid(ui, "bar/settings/nav-icon/alpha/item").is_none());

        ui.resize((600, 560), 1.0);
        let narrow = laid(ui, "bar/settings/window").expect("the modal resizes in the same frame");
        assert_eq!(
            narrow,
            Rect {
                x: 24.0,
                y: 24.0,
                w: 552.0,
                h: 512.0,
            }
        );
        assert!(laid(ui, "bar/settings/nav/alpha/item").is_none());
        let icon = laid(ui, "bar/settings/nav-icon/alpha/item").expect("the icon rail stands");
        assert_eq!(icon.w, 40.0);
        assert_eq!(
            ui.hint_of("bar/settings/nav-icon/alpha/item").as_deref(),
            Some("ALPHA"),
            "narrow icon nav exposes section name as hint"
        );
        assert_eq!(
            ui.hint_of("bar/settings/nav-icon/beta/item").as_deref(),
            Some("BETA"),
            "narrow icon nav exposes every section name as hint"
        );
        assert!(ui.hovered_hint().is_none(), "no hint before pointer hover");
        hover(
            ui,
            Pt {
                x: icon.x + icon.w / 2.0,
                y: icon.y + icon.h / 2.0,
            },
        );
        let (hint_text, pill) = ui
            .hovered_hint()
            .expect("hovering narrow icon nav shows visible hint pill");
        assert_eq!(hint_text, "ALPHA");
        assert!(pill.w > 0.0 && pill.h > 0.0);
        assert!(
            pill.x >= icon.x + icon.w,
            "hint stands beside the icon rail"
        );
        hover(ui, Pt { x: 2.0, y: 2.0 });
        assert!(ui.hovered_hint().is_none(), "leaving icon clears hint");
        press(ui, "bar/settings/nav-icon/alpha/item");
        assert_fixed_heights(ui, "bar", narrow, icon);

        press(ui, "bar/settings/nav-icon/beta/item");
        assert!(laid(ui, "bar/settings/detail/alpha/row-face").is_none());
        let beta_row =
            laid(ui, "bar/settings/detail/beta/row-face").expect("beta row is reachable");
        assert_eq!(beta_row.h, 36.0);
    });
}

#[kithara::test(native)]
fn settings_size_fits_micro_minimum_with_done_visible() {
    let (plugins, _, _) = sections();
    studio(plugins, (408, 368), |ui| {
        open(ui, "micro-bar");
        let modal = laid(ui, "micro-bar/settings/window").expect("the modal stands at minimum");
        assert_eq!(
            modal,
            Rect {
                x: 24.0,
                y: 24.0,
                w: 360.0,
                h: 320.0,
            }
        );
        assert!(laid(ui, "micro-bar/settings/nav/alpha/item").is_none());
        let icon =
            laid(ui, "micro-bar/settings/nav-icon/alpha/item").expect("the icon rail stands");
        assert_eq!(icon.w, 40.0);
        assert_eq!(
            ui.hint_of("micro-bar/settings/nav-icon/alpha/item")
                .as_deref(),
            Some("ALPHA")
        );
        press(ui, "micro-bar/settings/nav-icon/alpha/item");
        assert_fixed_heights(ui, "micro-bar", modal, icon);

        press(ui, "micro-bar/settings/done-label");
        assert!(standing(ui).is_empty(), "DONE closes the modal at minimum");
    });
}
