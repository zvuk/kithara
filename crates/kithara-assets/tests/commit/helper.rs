use kithara_assets::{AcquisitionResult, WriteSide};

/// Stream `data` through a Pending writer and commit it.
pub(crate) fn write_commit<W: WriteSide>(acq: AcquisitionResult<W, W::Reader>, data: &[u8]) {
    let AcquisitionResult::Pending(writer) = acq else {
        panic!("expected a Pending writer");
    };
    writer.write_at(0, data).expect("write_at");
    drop(
        writer
            .commit(Some(data.len() as u64))
            .expect("commit resource"),
    );
}
