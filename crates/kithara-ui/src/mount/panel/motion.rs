use num_traits::cast::AsPrimitive;

use crate::render::ReadValue;

pub(crate) fn seconds(value: Option<&ReadValue<'_>>) -> f32 {
    match value {
        Some(ReadValue::Scalar(seconds)) => seconds.as_(),
        _ => 0.0,
    }
}
