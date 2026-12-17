use kithara_ui::{
    registry::{EndpointCategory, EndpointDesc, ValueKind},
    render::{ReadValue, Scope, StereoLevels, WriteValue},
};
use num_traits::cast::AsPrimitive;

use crate::demo::MapEndpoints;

pub(crate) struct MixerState {
    cue: [[bool; 2]; 2],
    fx: [[bool; 2]; 2],
    faders: [[f64; 2]; 2],
    filters: [[f64; 2]; 2],
    gains: [[f64; 2]; 2],
    standard: [[f64; 3]; 2],
    xone: [[f64; 4]; 2],
    crossfader: f64,
}

impl Default for MixerState {
    fn default() -> Self {
        Self {
            crossfader: 0.5,
            cue: [[true, false], [true, false]],
            faders: [[0.76, 0.68], [0.76, 0.68]],
            filters: [[0.61, 0.39], [0.5, 0.5]],
            fx: [[true, false], [false, true]],
            gains: [[0.5, 0.5], [0.5, 0.5]],
            standard: [[0.68, 0.52, 0.44], [0.57, 0.48, 0.63]],
            xone: [[0.66, 0.54, 0.46, 0.58], [0.55, 0.43, 0.62, 0.49]],
        }
    }
}

impl MixerState {
    const A: usize = 0;
    const B: usize = 1;
    const FX1: usize = 0;
    const FX2: usize = 1;
    const HI: usize = 0;
    const HI_MID: usize = 1;
    const LO: usize = 2;
    const LO_MID: usize = 2;
    const MID: usize = 1;
    const STANDARD: usize = 0;
    const XONE: usize = 1;
    const XONE_LO: usize = 3;

    fn channel(name: &str) -> Option<usize> {
        match name {
            "a" => Some(Self::A),
            "b" => Some(Self::B),
            _ => None,
        }
    }

    fn channel_flag(&mut self, deck: usize, field: &str) -> Option<&mut bool> {
        match field {
            "toggle_cue" => Some(&mut self.cue[Self::STANDARD][deck]),
            "toggle_fx1" => Some(&mut self.fx[deck][Self::FX1]),
            "toggle_fx2" => Some(&mut self.fx[deck][Self::FX2]),
            _ => None,
        }
    }

    fn channel_read(&self, deck: usize, field: &str) -> Option<ReadValue<'_>> {
        match field {
            "fx1" => Some(ReadValue::Bool(self.fx[deck][Self::FX1])),
            "fx2" => Some(ReadValue::Bool(self.fx[deck][Self::FX2])),
            "cue" => Some(ReadValue::Bool(self.cue[Self::STANDARD][deck])),
            "fader" => Some(ReadValue::Scalar(self.faders[Self::STANDARD][deck])),
            "levels" => Some(ReadValue::Stereo(self.levels(Self::STANDARD, deck))),
            _ => None,
        }
    }

    fn deck(scope: Scope<'_>) -> Option<usize> {
        Self::channel(scope.get("deck")?)
    }

    fn eq_read(&self, mode: usize, deck: usize, band: &str) -> Option<f64> {
        match (mode, band) {
            (Self::STANDARD, "hi") => Some(self.standard[deck][Self::HI]),
            (Self::STANDARD, "mid") => Some(self.standard[deck][Self::MID]),
            (Self::STANDARD, "lo") => Some(self.standard[deck][Self::LO]),
            (Self::STANDARD, "filter") => Some(self.filters[Self::STANDARD][deck]),
            (Self::XONE, "hi") => Some(self.xone[deck][Self::HI]),
            (Self::XONE, "hi_mid") => Some(self.xone[deck][Self::HI_MID]),
            (Self::XONE, "lo_mid") => Some(self.xone[deck][Self::LO_MID]),
            (Self::XONE, "lo") => Some(self.xone[deck][Self::XONE_LO]),
            _ => None,
        }
    }

    fn eq_slot(&mut self, mode: usize, deck: usize, band: &str) -> Option<&mut f64> {
        match (mode, band) {
            (Self::STANDARD, "hi") => Some(&mut self.standard[deck][Self::HI]),
            (Self::STANDARD, "mid") => Some(&mut self.standard[deck][Self::MID]),
            (Self::STANDARD, "lo") => Some(&mut self.standard[deck][Self::LO]),
            (Self::STANDARD, "filter") => Some(&mut self.filters[Self::STANDARD][deck]),
            (Self::XONE, "hi") => Some(&mut self.xone[deck][Self::HI]),
            (Self::XONE, "hi_mid") => Some(&mut self.xone[deck][Self::HI_MID]),
            (Self::XONE, "lo_mid") => Some(&mut self.xone[deck][Self::LO_MID]),
            (Self::XONE, "lo") => Some(&mut self.xone[deck][Self::XONE_LO]),
            _ => None,
        }
    }

    fn flag(&mut self, id: &str, scope: Scope<'_>) -> Option<&mut bool> {
        if id == "mixer.strip.toggle_cue" {
            let mode = Self::mode(scope.get("mode")?)?;
            let deck = Self::deck(scope)?;
            return Some(&mut self.cue[mode][deck]);
        }
        let rest = id.strip_prefix("mixer.channel.")?;
        let (deck, field) = rest.split_once('.')?;
        self.channel_flag(Self::channel(deck)?, field)
    }

    pub(crate) fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let (id, scope) = Scope::split(endpoint);
        if id == "mixer.xfade" {
            return Some(ReadValue::Scalar(self.crossfader));
        }
        if let Some(rest) = id.strip_prefix("mixer.strip.") {
            return self.strip_read(rest, scope);
        }
        let rest = id.strip_prefix("mixer.")?;
        let (group, tail) = rest.split_once('.')?;
        let (deck, field) = tail.split_once('.')?;
        let deck = Self::channel(deck)?;
        if group == "channel" {
            return self.channel_read(deck, field);
        }
        self.eq_read(Self::mode(group)?, deck, field)
            .map(ReadValue::Scalar)
    }

    fn levels(&self, mode: usize, channel: usize) -> StereoLevels {
        let (l, r) = if channel == Self::A {
            (0.82, 0.71)
        } else {
            (0.63, 0.74)
        };
        StereoLevels {
            l,
            r,
            volume: self.faders[mode][channel].as_(),
        }
    }

    fn mode(name: &str) -> Option<usize> {
        match name {
            "standard" => Some(Self::STANDARD),
            "xone" => Some(Self::XONE),
            _ => None,
        }
    }

    fn scalar(&mut self, id: &str, scope: Scope<'_>) -> Option<&mut f64> {
        if id == "mixer.xfade" {
            return Some(&mut self.crossfader);
        }
        if let Some(rest) = id.strip_prefix("mixer.strip.") {
            return self.strip_scalar(rest, scope);
        }
        let rest = id.strip_prefix("mixer.")?;
        let (group, tail) = rest.split_once('.')?;
        let (deck, field) = tail.split_once('.')?;
        let deck = Self::channel(deck)?;
        if group == "channel" && field == "fader" {
            return Some(&mut self.faders[Self::STANDARD][deck]);
        }
        self.eq_slot(Self::mode(group)?, deck, field)
    }

    fn strip_read(&self, rest: &str, scope: Scope<'_>) -> Option<ReadValue<'_>> {
        let mode = Self::mode(scope.get("mode")?)?;
        if rest == "bands" {
            let count = if mode == Self::XONE { 4.0 } else { 3.0 };
            return Some(ReadValue::Scalar(count));
        }
        let deck = Self::deck(scope)?;
        match rest {
            "gain" => Some(ReadValue::Scalar(self.gains[mode][deck])),
            "filter" => Some(ReadValue::Scalar(self.filters[mode][deck])),
            "fader" => Some(ReadValue::Scalar(self.faders[mode][deck])),
            "levels" => Some(ReadValue::Stereo(self.levels(mode, deck))),
            "cue" => Some(ReadValue::Bool(self.cue[mode][deck])),
            band => self.eq_read(mode, deck, band).map(ReadValue::Scalar),
        }
    }

    fn strip_scalar(&mut self, rest: &str, scope: Scope<'_>) -> Option<&mut f64> {
        let mode = Self::mode(scope.get("mode")?)?;
        let deck = Self::deck(scope)?;
        match rest {
            "gain" => Some(&mut self.gains[mode][deck]),
            "filter" => Some(&mut self.filters[mode][deck]),
            "fader" => Some(&mut self.faders[mode][deck]),
            band => self.eq_slot(mode, deck, band),
        }
    }

    pub(crate) fn write(&mut self, id: &str, scope: Scope<'_>, value: &WriteValue) {
        match value {
            WriteValue::Trigger => {
                if let Some(flag) = self.flag(id, scope) {
                    *flag = !*flag;
                }
            }
            WriteValue::Scalar(value) => {
                if let Some(scalar) = self.scalar(id, scope) {
                    *scalar = value.clamp(0.0, 1.0);
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn insert_endpoints(registry: &mut MapEndpoints) {
    registry.insert(
        EndpointCategory::Model,
        "mixer.strip.bands",
        EndpointDesc::new(ValueKind::Scalar).with_scope("mode"),
    );
    for id in [
        "mixer.strip.gain",
        "mixer.strip.filter",
        "mixer.strip.hi",
        "mixer.strip.hi_mid",
        "mixer.strip.mid",
        "mixer.strip.lo_mid",
        "mixer.strip.lo",
        "mixer.strip.fader",
    ] {
        registry.insert(
            EndpointCategory::Parameter,
            id,
            EndpointDesc::new(ValueKind::Scalar)
                .with_scope("mode")
                .with_scope("deck"),
        );
    }
    registry.insert(
        EndpointCategory::Telemetry,
        "mixer.strip.levels",
        EndpointDesc::new(ValueKind::Stereo)
            .with_scope("mode")
            .with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Model,
        "mixer.strip.cue",
        EndpointDesc::new(ValueKind::Bool)
            .with_scope("mode")
            .with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Command,
        "mixer.strip.toggle_cue",
        EndpointDesc::new(ValueKind::Trigger)
            .with_scope("mode")
            .with_scope("deck"),
    );
    for id in [
        "mixer.standard.a.hi",
        "mixer.standard.a.mid",
        "mixer.standard.a.lo",
        "mixer.standard.a.filter",
        "mixer.standard.b.hi",
        "mixer.standard.b.mid",
        "mixer.standard.b.lo",
        "mixer.standard.b.filter",
        "mixer.xone.a.hi",
        "mixer.xone.a.hi_mid",
        "mixer.xone.a.lo_mid",
        "mixer.xone.a.lo",
        "mixer.xone.b.hi",
        "mixer.xone.b.hi_mid",
        "mixer.xone.b.lo_mid",
        "mixer.xone.b.lo",
        "mixer.channel.a.fader",
        "mixer.channel.b.fader",
        "mixer.xfade",
    ] {
        registry.insert(
            EndpointCategory::Parameter,
            id,
            EndpointDesc::new(ValueKind::Scalar),
        );
    }
    for id in [
        "mixer.channel.a.fx1",
        "mixer.channel.a.fx2",
        "mixer.channel.b.fx1",
        "mixer.channel.b.fx2",
        "mixer.channel.a.cue",
        "mixer.channel.b.cue",
    ] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(ValueKind::Bool),
        );
    }
    for id in ["mixer.channel.a.levels", "mixer.channel.b.levels"] {
        registry.insert(
            EndpointCategory::Telemetry,
            id,
            EndpointDesc::new(ValueKind::Stereo),
        );
    }
    for id in [
        "mixer.channel.a.toggle_fx1",
        "mixer.channel.a.toggle_fx2",
        "mixer.channel.b.toggle_fx1",
        "mixer.channel.b.toggle_fx2",
        "mixer.channel.a.toggle_cue",
        "mixer.channel.b.toggle_cue",
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger),
        );
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn crossfader_and_channel_faders_persist_scalar_writes() {
        let mut mixer = MixerState::default();
        let (_, empty) = Scope::split("mixer.xfade");

        assert_eq!(mixer.get("mixer.xfade"), Some(ReadValue::Scalar(0.5)));
        mixer.write("mixer.xfade", empty, &WriteValue::Scalar(0.27));
        assert_eq!(mixer.get("mixer.xfade"), Some(ReadValue::Scalar(0.27)));

        mixer.write("mixer.channel.a.fader", empty, &WriteValue::Scalar(0.41));
        assert_eq!(
            mixer.get("mixer.channel.a.fader"),
            Some(ReadValue::Scalar(0.41))
        );
        assert!(matches!(
            mixer.get("mixer.channel.a.levels"),
            Some(ReadValue::Stereo(StereoLevels { volume, .. })) if volume == 0.41
        ));

        let (id, xone_b) = Scope::split("mixer.strip.gain@deck=b,mode=xone");
        mixer.write(id, xone_b, &WriteValue::Scalar(0.73));
        assert_eq!(
            mixer.get("mixer.strip.gain@deck=b,mode=xone"),
            Some(ReadValue::Scalar(0.73))
        );
    }

    #[kithara::test]
    fn cue_and_fx_activation_persist_bool_reads() {
        let mut mixer = MixerState::default();
        let (_, empty) = Scope::split("mixer.xfade");

        assert_eq!(
            mixer.get("mixer.channel.a.cue"),
            Some(ReadValue::Bool(true))
        );
        mixer.write("mixer.channel.a.toggle_cue", empty, &WriteValue::Trigger);
        assert_eq!(
            mixer.get("mixer.channel.a.cue"),
            Some(ReadValue::Bool(false))
        );
        mixer.write("mixer.channel.b.toggle_fx1", empty, &WriteValue::Trigger);
        assert_eq!(
            mixer.get("mixer.channel.b.fx1"),
            Some(ReadValue::Bool(true))
        );

        let (id, xone_b) = Scope::split("mixer.strip.toggle_cue@deck=b,mode=xone");
        mixer.write(id, xone_b, &WriteValue::Trigger);
        assert_eq!(
            mixer.get("mixer.strip.cue@deck=b,mode=xone"),
            Some(ReadValue::Bool(true))
        );
    }
}
