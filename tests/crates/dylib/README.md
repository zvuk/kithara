# kithara-test-dylib

One dynamic library bundles product and harness crates shared by test binaries.
This keeps host and iOS test binaries small and fast to link.

On Windows the crate is empty and tests link their ordinary dependencies
statically. The combined graph exceeds the PE import library's 65535-object
limit, so it cannot be carried by a single Rust DLL.

## Usage

A test crate adds the dylib next to its ordinary dev-dependencies:

```toml
[target.'cfg(not(target_os = "android"))'.dev-dependencies]
kithara-test-dylib = { workspace = true }
```

and names it once in each test target. The test keeps its usual imports; the
linker resolves every crate the dylib carries from that one shared image:

```rust
#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;
use kithara_test_utils::{cancel_token, kithara, kithara_platform::CancelToken};

#[kithara::test]
fn cancelling_a_parent_reaches_its_child(cancel_token: CancelToken) {
    let child = cancel_token.child();
    cancel_token.cancel();
    assert!(child.is_cancelled());
}
```
