use kithara_assets::{AcquisitionResult, WriteSide};

/// Extract the Pending writer or panic.
pub(crate) fn pending<W: WriteSide>(acq: AcquisitionResult<W, W::Reader>) -> W {
    let AcquisitionResult::Pending(writer) = acq else {
        panic!("expected a Pending writer");
    };
    writer
}
