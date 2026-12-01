# kithara-test-dylib

One shared object that carries the product and harness graph every test binary
would otherwise link statically. On Android it also carries `kithara-app`
(`lib-only`). Binaries that opt in keep that code in a single image: depend on
this crate and import it so the linker sees the dylib.

## Usage

```rust
use kithara_test_dylib::{
    kithara_integration_tests::hls_url::{HlsSpec, hls_master_path},
    kithara_test_utils::Xorshift64,
};

let mut first = Xorshift64::new(7);
let mut second = Xorshift64::new(7);
assert_eq!(first.next_u64(), second.next_u64());

let path = hls_master_path(&HlsSpec::default());
assert!(path.starts_with("/stream/") && path.ends_with(".m3u8"));
```
