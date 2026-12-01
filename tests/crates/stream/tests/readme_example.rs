use std::io::{Read, Seek, SeekFrom};

use kithara_integration_tests::memory_source::{MemorySource, memory_stream};

#[kithara::test(native)]
fn readme_stream_example() {
    let mut stream = memory_stream(MemorySource::new(b"kithara-stream-fixture".to_vec()));
    stream.seek(SeekFrom::Start(8)).expect("seek to slice");
    let mut slice = [0_u8; 6];
    stream.read_exact(&mut slice).expect("read stream slice");
    assert_eq!(&slice, b"stream");
}
