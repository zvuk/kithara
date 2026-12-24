<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-ring.svg)](https://crates.io/crates/kithara-ring)
[![docs.rs](https://docs.rs/kithara-ring/badge.svg)](https://docs.rs/kithara-ring)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-ring

Lock-free single-producer single-consumer ring over caller-owned storage. Any
owner of a contiguous `Copy` slice, such as a pooled buffer, backs the `ringbuf`
ring slots. The owner drops through its own logic after both halves drop, so
memory stays in its original allocator.

## Usage

```rust
use kithara_ring::split;
use ringbuf::traits::{Consumer, Producer};

let Ok((mut prod, mut cons)) = split(vec![0.0_f32; 4]) else {
    unreachable!("a non-empty owner forms a ring");
};
assert_eq!(prod.push_slice(&[1.0, 2.0]), 2);
let mut out = [0.0; 2];
assert_eq!(cons.pop_slice(&mut out), 2);
assert_eq!(out, [1.0, 2.0]);
```

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-ring) for detailed contracts, invariants, and internals.
