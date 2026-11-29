# kithara-effects-tests

Integration tests for the effects domain: what an equaliser or a limiter does
to audible output when a real player and host drive it. Isolated effect
behaviour is a unit test inside `kithara-effects`, not here.

## Usage

```rust
use kithara::effects::GainDb;

#[kithara::test(native)]
fn readme_effects_example() {
    let unity = GainDb::from(0.0);
    assert_eq!(f32::from(unity), 0.0);
}
```
