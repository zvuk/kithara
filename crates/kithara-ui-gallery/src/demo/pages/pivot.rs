use kithara_ui::render::{
    PortalMapView, PortalTarget, ReadValue, ScalarRange, Scope, TableRow, TableValue, WriteValue,
};
use num_traits::cast::AsPrimitive;

use crate::demo::data::CATALOG;

mod consts {
    pub(super) const LEAP: [(u16, u16); 9] = [
        (5, 7),
        (7, 9),
        (8, 11),
        (9, 11),
        (10, 13),
        (11, 13),
        (11, 14),
        (11, 15),
        (11, 16),
    ];
    pub(super) const RANGE_GAP: f32 = 8.0;
    pub(super) const RANGE_HIGH: f32 = 200.0;
    pub(super) const RANGE_LOW: f32 = 60.0;
    pub(super) const STEP: [(u16, u16); 9] = [
        (3, 4),
        (4, 5),
        (5, 6),
        (6, 7),
        (7, 8),
        (8, 9),
        (9, 10),
        (10, 11),
        (11, 12),
    ];
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Family {
    #[default]
    Step,
    Leap,
}

struct Portal {
    bpm_label: String,
    loop_label: String,
    pulse_label: String,
    ratio: String,
    stretch_label: String,
    bpm: f32,
    duration: f32,
    pulse: f32,
    loop_master: u16,
    loop_target: u16,
}

#[derive(Default)]
struct SelectedView {
    duration: String,
    hint: String,
    loop_a: String,
    loop_b: String,
    master: String,
    none: String,
    pulse: String,
    ratio: String,
    target: String,
}

pub(crate) struct PivotState {
    family: Family,
    selected: Option<usize>,
    selected_view: SelectedView,
    master_label: String,
    max_label: String,
    min_label: String,
    portals: Vec<Portal>,
    targets: Vec<PortalTarget>,
    master: f32,
    max: f32,
    min: f32,
    multiplier: usize,
}

impl Default for PivotState {
    fn default() -> Self {
        let mut state = Self {
            portals: Vec::new(),
            targets: Vec::new(),
            selected: None,
            selected_view: SelectedView::default(),
            family: Family::Step,
            min: 92.0,
            max: 176.0,
            master: 124.0,
            multiplier: 0,
            min_label: String::new(),
            max_label: String::new(),
            master_label: String::new(),
        };
        state.rebuild(Selection::SmallestRatio);
        state
    }
}

impl PivotState {
    pub(crate) fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let (id, scope) = endpoint.split_once('@').unwrap_or((endpoint, ""));
        let portal_index = scope_index(scope, "portal");
        let portal = portal_index.and_then(|index| self.portals.get(index));
        let track_index = scope_index(scope, "track");
        let track = track_index.and_then(|index| self.track(index));
        let value = match id {
            "pivot.map" => ReadValue::PortalMap(PortalMapView {
                master: self.master,
                min: self.min - 4.0,
                max: self.max + 4.0,
                targets: &self.targets,
            }),
            "pivot.master.label" => ReadValue::Text(&self.master_label),
            "pivot.range" => ReadValue::Range(ScalarRange {
                min: (self.min - consts::RANGE_LOW) / (consts::RANGE_HIGH - consts::RANGE_LOW),
                max: (self.max - consts::RANGE_LOW) / (consts::RANGE_HIGH - consts::RANGE_LOW),
            }),
            "pivot.range.min_label" => ReadValue::Text(&self.min_label),
            "pivot.range.max_label" => ReadValue::Text(&self.max_label),
            "pivot.family.step" => ReadValue::Bool(self.family == Family::Step),
            "pivot.family.leap" => ReadValue::Bool(self.family == Family::Leap),
            "pivot.multiplier.1" => ReadValue::Bool(self.multiplier == 0),
            "pivot.multiplier.2" => ReadValue::Bool(self.multiplier == 1),
            "pivot.multiplier.4" => ReadValue::Bool(self.multiplier == 2),
            "pivot.selected.ratio" => ReadValue::Text(&self.selected_view.ratio),
            "pivot.selected.master" => ReadValue::Text(&self.selected_view.master),
            "pivot.selected.target" => ReadValue::Text(&self.selected_view.target),
            "pivot.selected.pulse" => ReadValue::Text(&self.selected_view.pulse),
            "pivot.selected.duration" => ReadValue::Text(&self.selected_view.duration),
            "pivot.selected.loop_a" => ReadValue::Text(&self.selected_view.loop_a),
            "pivot.selected.loop_b" => ReadValue::Text(&self.selected_view.loop_b),
            "pivot.footer.hint" => ReadValue::Text(&self.selected_view.hint),
            "pivot.no_tracks.hidden" => ReadValue::Bool(self.track(0).is_some()),
            "pivot.no_tracks.label" => ReadValue::Text(&self.selected_view.none),
            "pivot.portal.hidden" => ReadValue::Bool(portal.is_none()),
            "pivot.portal.active" => {
                ReadValue::Bool(portal_index.is_some_and(|index| self.selected == Some(index)))
            }
            "pivot.portal.ratio" => ReadValue::Text(&portal?.ratio),
            "pivot.portal.bpm" => ReadValue::Text(&portal?.bpm_label),
            "pivot.portal.pulse" => ReadValue::Text(&portal?.pulse_label),
            "pivot.portal.loop" => ReadValue::Text(&portal?.loop_label),
            "pivot.portal.stretch" => ReadValue::Text(&portal?.stretch_label),
            "pivot.track.hidden" => ReadValue::Bool(track.is_none()),
            "pivot.track.title" => ReadValue::Text(cell(track?, "title")),
            "pivot.track.artist" => ReadValue::Text(cell(track?, "artist")),
            "pivot.track.bpm" => ReadValue::Text(cell(track?, "bpm")),
            "pivot.track.key" => ReadValue::Text(cell(track?, "key")),
            _ => return None,
        };
        Some(value)
    }

    fn portal(&self, numerator: u16, denominator: u16) -> Option<Portal> {
        let bpm =
            (self.master * f32::from(numerator) / f32::from(denominator) * 100.0).round() / 100.0;
        if bpm < self.min || bpm > self.max || distance(bpm, self.master) < 0.05 {
            return None;
        }
        let mut pulse = self.master / f32::from(denominator);
        while pulse < 40.0 {
            pulse *= 2.0;
        }
        while pulse > 170.0 {
            pulse /= 2.0;
        }
        let duration = f32::from(denominator) * 4.0 * 60.0 / self.master;
        let stretch = (bpm / self.master - 1.0) * 100.0;
        Some(Portal {
            bpm,
            pulse,
            duration,
            loop_master: denominator,
            loop_target: numerator,
            ratio: format!("{denominator}:{numerator}"),
            bpm_label: format!("{bpm:.2}"),
            pulse_label: format!("{pulse:.2}"),
            loop_label: format!("{denominator} / {numerator}"),
            stretch_label: format!(
                "{}{:.2}%",
                if stretch >= 0.0 { "+" } else { "−" },
                stretch.abs()
            ),
        })
    }

    fn rebuild(&mut self, selection: Selection) {
        let pairs = match self.family {
            Family::Step => &consts::STEP,
            Family::Leap => &consts::LEAP,
        };
        self.portals = pairs
            .iter()
            .flat_map(|&(p, q)| [(q, p), (p, q)])
            .filter_map(|(n, d)| self.portal(n, d))
            .collect();
        self.portals.sort_by(|left, right| {
            distance(left.bpm, self.master).total_cmp(&distance(right.bpm, self.master))
        });
        self.selected = match selection {
            Selection::SmallestRatio => self
                .portals
                .iter()
                .enumerate()
                .min_by_key(|(_, portal)| portal.loop_master + portal.loop_target)
                .map(|(index, _)| index),
            Selection::Current => self
                .selected
                .map(|index| index.min(self.portals.len().saturating_sub(1)))
                .filter(|_| !self.portals.is_empty()),
            Selection::Index(index) => (!self.portals.is_empty())
                .then_some(index.min(self.portals.len().saturating_sub(1))),
        };
        self.targets = self
            .portals
            .iter()
            .enumerate()
            .map(|(index, portal)| PortalTarget {
                bpm: portal.bpm,
                is_selected: self.selected == Some(index),
            })
            .collect();
        self.min_label = format!("{:.0}", self.min);
        self.max_label = format!("{:.0}", self.max);
        self.master_label = format!("A · {:.2}", self.master);
        self.rebuild_selected();
    }

    fn rebuild_selected(&mut self) {
        let copy = CATALOG.pivot;
        let Some(portal) = self.selected.and_then(|index| self.portals.get(index)) else {
            self.selected_view = SelectedView {
                ratio: "—".to_owned(),
                master: format!("{:.2}", self.master),
                target: "—".to_owned(),
                pulse: copy.pulse_empty.clone(),
                duration: "—".to_owned(),
                loop_a: "—".to_owned(),
                loop_b: "—".to_owned(),
                hint: copy.hint_empty.clone(),
                none: copy.tracks_empty.clone(),
            };
            return;
        };
        let multiplier = [1, 2, 4][self.multiplier];
        let loop_a = (portal.loop_master * multiplier).to_string();
        let loop_b = (portal.loop_target * multiplier).to_string();
        let pulse = format!("{:.2}", portal.pulse);
        self.selected_view = SelectedView {
            ratio: portal.ratio.clone(),
            master: format!("{:.2}", self.master),
            target: portal.bpm_label.clone(),
            pulse: fill(&copy.pulse, &[("pulse", &pulse)]),
            duration: fill(
                &copy.duration,
                &[("duration", &format!("{:.1}", portal.duration))],
            ),
            hint: fill(
                &copy.hint,
                &[("pulse", &pulse), ("loop_a", &loop_a), ("loop_b", &loop_b)],
            ),
            none: fill(&copy.tracks, &[("bpm", &format!("{:.2}", portal.bpm))]),
            loop_a,
            loop_b,
        };
    }

    fn select(&mut self, index: usize) {
        self.selected = Some(index);
        for (target_index, target) in self.targets.iter_mut().enumerate() {
            target.is_selected = target_index == index;
        }
        self.rebuild_selected();
    }

    fn set_family(&mut self, family: Family) {
        self.family = family;
        self.rebuild(Selection::Index(0));
    }

    fn set_multiplier(&mut self, multiplier: usize) {
        self.multiplier = multiplier;
        self.rebuild_selected();
    }

    fn set_range(&mut self, min: f64, max: f64) {
        let (Some(min), Some(max)) = (range_bpm(min), range_bpm(max)) else {
            return;
        };
        if distance(min, self.min) > f32::EPSILON {
            self.min = min.min(self.max - consts::RANGE_GAP);
        }
        if distance(max, self.max) > f32::EPSILON {
            self.max = max.max(self.min + consts::RANGE_GAP);
        }
        self.rebuild(Selection::Current);
    }

    fn track(&self, index: usize) -> Option<&'static TableRow<'static>> {
        let bpm = self
            .selected
            .and_then(|selected| self.portals.get(selected))?
            .bpm;
        CATALOG
            .rows
            .iter()
            .filter(|track| {
                cell(track, "bpm")
                    .parse::<f32>()
                    .is_ok_and(|track_bpm| distance(track_bpm / bpm, 1.0) < 0.02)
            })
            .nth(index)
    }

    pub(crate) fn write(&mut self, id: &str, scope: Scope<'_>, value: &WriteValue) {
        match (id, value) {
            ("pivot.portal.select", WriteValue::Trigger) => {
                if let Some(index) = scope
                    .get("portal")
                    .and_then(|portal| portal.parse::<usize>().ok())
                    .filter(|index| *index < self.portals.len())
                {
                    self.select(index);
                }
            }
            ("pivot.family.step", WriteValue::Trigger) => self.set_family(Family::Step),
            ("pivot.family.leap", WriteValue::Trigger) => self.set_family(Family::Leap),
            ("pivot.multiplier.1", WriteValue::Trigger) => self.set_multiplier(0),
            ("pivot.multiplier.2", WriteValue::Trigger) => self.set_multiplier(1),
            ("pivot.multiplier.4", WriteValue::Trigger) => self.set_multiplier(2),
            ("pivot.range", WriteValue::Range(min, max)) => self.set_range(*min, *max),
            _ => {}
        }
    }
}

/// One column of a catalogue row, addressed the way the document addresses it.
///
/// A row carries its cells by column id rather than by field, so a reader that
/// wants four of nine columns names those four and nothing else. A column the
/// row does not carry reads as the em dash the pivot panel shows for absent
/// data.
fn cell<'a>(row: &'a TableRow<'a>, id: &str) -> &'a str {
    row.cells()
        .iter()
        .find(|cell| cell.id() == id)
        .and_then(|cell| match cell.value() {
            TableValue::Text(text) if !text.is_empty() => Some(text.as_ref()),
            _ => None,
        })
        .unwrap_or("—")
}

#[derive(Clone, Copy)]
enum Selection {
    SmallestRatio,
    Current,
    Index(usize),
}

fn range_bpm(value: f64) -> Option<f32> {
    if !value.is_finite() {
        return None;
    }
    let norm: f32 = value.clamp(0.0, 1.0).as_();
    let bpm = consts::RANGE_LOW + norm * (consts::RANGE_HIGH - consts::RANGE_LOW);
    Some((bpm / 2.0).round() * 2.0)
}

fn distance(left: f32, right: f32) -> f32 {
    (left - right).abs()
}

fn fill(template: &str, slots: &[(&str, &str)]) -> String {
    slots
        .iter()
        .fold(template.to_owned(), |text, (name, value)| {
            text.replace(&format!("{{{name}}}"), value)
        })
}

fn scope_index(scope: &str, name: &str) -> Option<usize> {
    scope.split(',').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| value.parse::<usize>().ok()).flatten()
    })
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn default_step_portal_matches_the_handoff() {
        let state = PivotState::default();
        let selected = state
            .selected
            .and_then(|index| state.portals.get(index))
            .unwrap();

        assert_eq!((selected.loop_master, selected.loop_target), (4, 3));
        assert_eq!(selected.bpm, 93.0);
        assert_eq!(selected.pulse, 62.0);
    }

    fn norm(bpm: f32) -> f64 {
        f64::from((bpm - consts::RANGE_LOW) / (consts::RANGE_HIGH - consts::RANGE_LOW))
    }

    #[kithara::test]
    fn range_keeps_an_eight_bpm_gap_and_two_bpm_steps() {
        let mut state = PivotState::default();

        let range = WriteValue::Range(1.0, norm(state.max));
        state.write("pivot.range", Scope::default(), &range);
        assert_eq!(state.min, 168.0);
        let range = WriteValue::Range(norm(state.min), 0.0);
        state.write("pivot.range", Scope::default(), &range);
        assert_eq!(state.max, 176.0);
    }
}
