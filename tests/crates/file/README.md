# kithara-file-tests

Integration tests for the public `kithara::file` facade live in [`tests`](tests).
Regular and real-media stress cases have separate binaries so unrelated domain
changes can reuse their compiled artifacts.

## Usage

```rust
use std::path::PathBuf;

use kithara::{
    assets::{AssetStore, StorageBackend},
    file::{FileConfig, FileSrc},
    platform::CancelScope,
};
use kithara_integration_tests::bufpool_ext::pools;

#[kithara::test(native)]
fn readme_file_example() {
    let scope = CancelScope::new(None);
    let store = AssetStore::builder(pools())
        .backend(StorageBackend::Memory)
        .cancel(scope.token())
        .build();
    let path = PathBuf::from("track.mp3");
    let config = FileConfig::for_src(FileSrc::Local(path.clone()))
        .store(store)
        .build();
    assert_eq!(config.src(), &FileSrc::Local(path));
}
```
