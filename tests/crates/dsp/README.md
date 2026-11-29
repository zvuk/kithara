# kithara-dsp-tests

Integration tests for `kithara-dsp` kernels against the scalar helpers other
crates own: a kernel that promises to match `kithara-signal` is checked against
it here, where `kithara-dsp` cannot use it as an oracle. Kernel-to-oracle
parity inside the crate stays in `kithara-dsp`'s own tests. The `dsp` lane runs
both.

## Usage

```rust
use kithara::dsp::sanitize;

#[kithara::test(native)]
fn readme_dsp_example() {
    let mut samples = [f32::NAN, 0.25_f32];
    sanitize(&mut samples);
    assert_eq!(samples, [0.0, 0.25]);
}
```
