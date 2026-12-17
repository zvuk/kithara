use std::cell::OnceCell;

use kithara::{
    host::OutputDeviceSelection,
    ui::render::{Node, ReadValue, Scope, TableCell, TableRow},
};

use super::value::Value;
use crate::engine::EngineSnapshot;

pub(super) struct AudioNode<'a> {
    snapshot: &'a EngineSnapshot,
    rows: OnceCell<Vec<TableRow<'a>>>,
}

impl<'a> AudioNode<'a> {
    pub(super) const fn new(snapshot: &'a EngineSnapshot) -> Self {
        Self {
            snapshot,
            rows: OnceCell::new(),
        }
    }

    fn rows(&self) -> Vec<TableRow<'a>> {
        let requested = &self.snapshot.output_device.requested;
        let default = TableRow::new(
            vec![TableCell::text("name", "System Default")],
            *requested == OutputDeviceSelection::Default,
        );
        std::iter::once(default)
            .chain(self.snapshot.output_devices.iter().map(|device| {
                let name = device.name.trim();
                let duplicate = self
                    .snapshot
                    .output_devices
                    .iter()
                    .any(|other| other.id != device.id && other.name.trim() == name);
                let label = if duplicate {
                    std::borrow::Cow::Owned(format!("{name} ({})", device.id.as_ref()))
                } else {
                    std::borrow::Cow::Borrowed(name)
                };
                TableRow::new(
                    vec![TableCell::text("name", label)],
                    *requested == OutputDeviceSelection::Named(device.id.clone()),
                )
            }))
            .collect()
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a AudioNode<'b> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "rows" => ReadValue::Table(self.rows.get_or_init(|| self.rows())),
            "diagnostic" => ReadValue::Text(
                self.snapshot
                    .output_device
                    .reroute_reason
                    .as_deref()
                    .unwrap_or_default(),
            ),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}

#[cfg(test)]
mod tests {
    use ::kithara::host::{OutputDeviceId, OutputDeviceInfo};
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn audio_lists_same_name_devices_separately_and_renders_fallback_notice() {
        let mut snapshot = EngineSnapshot::unpublished();
        snapshot.output_devices = ["usb:1", "usb:2"]
            .map(|id| OutputDeviceInfo {
                id: OutputDeviceId::from(id.to_owned()),
                name: "USB DAC".into(),
                channels: 2,
                sample_rates: vec![48_000],
                is_default: false,
            })
            .into();
        snapshot.output_devices[1].name.push(' ');
        snapshot.output_device.requested =
            OutputDeviceSelection::Named(snapshot.output_devices[1].id.clone());
        snapshot.output_device.fell_back_to_default = true;
        snapshot.output_device.reroute_reason = Some("USB DAC disconnected".into());
        let audio = AudioNode::new(&snapshot);
        let rows = audio.rows();
        assert_eq!(rows.len(), 3);
        assert!(!rows[1].selected());
        assert!(rows[2].selected());
        let first = rows[1].cells()[0].value();
        let second = rows[2].cells()[0].value();
        assert_ne!(first, second);
        assert_eq!(
            first,
            &::kithara::ui::render::TableValue::Text("USB DAC (usb:1)".into())
        );
        assert_eq!(
            second,
            &::kithara::ui::render::TableValue::Text("USB DAC (usb:2)".into())
        );
        let node = (&audio)
            .child("diagnostic", Scope::split("").1)
            .expect("notice node");
        assert_eq!(node.read(), Some(ReadValue::Text("USB DAC disconnected")));
    }
}
