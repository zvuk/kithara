# kithara-file-tests

Integration tests for the public `kithara::file` facade live in [`tests`](tests).
Regular and real-media stress cases have separate binaries so unrelated domain
changes can reuse their compiled artifacts.

## Usage

```rust
use kithara::file::FileSrc;

#[kithara::test(native)]
fn readme_file_example() {
    let src = FileSrc::Local(std::path::PathBuf::from("track.mp3"));
    assert!(matches!(src, FileSrc::Local(_)));
}
```
