# kithara-stream-tests

Integration tests for the public `kithara::stream` facade. The test sources
live in [`tests`](tests).

This package selects only the facade modules and in-memory source support needed
for stream tests. Keeping it separate prevents changes in unrelated domains
from rebuilding these test binaries.

## Usage

```rust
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
```
