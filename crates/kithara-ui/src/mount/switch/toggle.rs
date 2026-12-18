/// A sliding switch bound to one boolean endpoint.
#[derive(kithara_derive::Control)]
#[control(size = skin.toggle.size)]
pub(crate) struct Toggle;

#[cfg(any(feature = "iced", feature = "masonry"))]
pub(super) fn bool_endpoint(value: Option<&crate::render::ReadValue<'_>>) -> Option<bool> {
    match value {
        Some(crate::render::ReadValue::Bool(active)) => Some(*active),
        _ => None,
    }
}

#[cfg(any(feature = "iced", feature = "masonry"))]
mod host {
    use super::Toggle;
    use crate::{
        atoms::toggle::Binary,
        hosts::controls::{Draws, Grip, Reading},
        render::Skin,
    };

    impl Draws for Toggle {
        type Painter = Binary;

        fn data(&self, read: Reading<'_>) -> Option<bool> {
            super::bool_endpoint(read.value)
        }

        fn grip(&self, _skin: &Skin, _data: &bool) -> Grip {
            Grip::Press
        }

        fn painter(&self, skin: &Skin) -> Binary {
            Binary::toggle(skin)
        }
    }
}

#[cfg(all(test, any(feature = "iced", feature = "masonry")))]
mod tests {
    use kithara_test_utils::kithara;

    use super::bool_endpoint;
    use crate::render::ReadValue;

    #[kithara::test]
    fn bool_endpoint_reads_only_boolean_values() {
        assert_eq!(bool_endpoint(Some(&ReadValue::Bool(true))), Some(true));
        assert_eq!(bool_endpoint(Some(&ReadValue::Bool(false))), Some(false));
        assert_eq!(bool_endpoint(None), None);
        assert_eq!(bool_endpoint(Some(&ReadValue::Text("no"))), None);
    }
}
