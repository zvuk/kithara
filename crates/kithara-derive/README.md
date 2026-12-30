<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-derive.svg)](https://crates.io/crates/kithara-derive)
[![docs.rs](https://docs.rs/kithara-derive/badge.svg)](https://docs.rs/kithara-derive)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-derive

Proc-macros for Kithara production code: configuration, bounded values, events,
model conversion, typestate, vocabulary, and UI traits. Product types stay in
the owning crates.

No default features. Enable each derive with its matching feature:
`built-default`, `control`, `control-painter`, `enum-str`, `event`, `mirror`,
`patch`, `phase`, `pool`, `ranged`, `skin-walk`, and `variants`. Feature
`event` exports `Event` and `EventSet` as one event contract.

## Usage

```rust
use kithara_derive::Patch;
struct AssetStore<S>(std::marker::PhantomData<S>);

#[derive(Patch)]
pub struct HlsConfig<S> {
    /// The caller hands this over; a document cannot name it.
    #[patch(skip)]
    pub store: AssetStore<S>,
    /// Max segments to download per step.
    pub download_batch_size: usize,
    /// Max bytes the downloader may run ahead of the reader.
    pub look_ahead_bytes: Option<u64>,
}

let mut config = HlsConfig::<()> {
    store: AssetStore(std::marker::PhantomData),
    download_batch_size: 1,
    look_ahead_bytes: None,
};
let patch: HlsConfigPatch = serde_yaml_ng::from_str("download_batch_size: 5\n").expect("valid YAML");
config.apply(patch);
assert_eq!(config.download_batch_size, 5);
```

### Bounded Scalars

`Ranged` accepts one attribute on a concrete numeric tuple newtype:
`#[ranged(min = <literal>, max = <literal>, default = <literal>, clamp)]`.
Bounds are required; `default` and `clamp` are optional. Float fields use float
literals; integer fields use integer literals, optionally negated. Generics,
repeated keys, and out-of-order bounds are refused.

```rust
use kithara_derive::Ranged;

#[derive(Clone, Copy, Debug, PartialEq, Ranged)]
#[ranged(min = -24.0, max = 6.0, default = 0.0, clamp)]
struct Gain(f32);

assert_eq!(Gain::from(f32::NAN), Gain::DEFAULT);
assert_eq!(Gain::checked(7.0), None);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Ranged)]
#[ranged(min = 0, max = 100, default = 100)]
struct Share(u8);

assert_eq!(Share::checked(101), None);
assert_eq!(u8::from(Share::default()), 100);
```

### Events

`Event` derives a lowercase topic from the type name. It removes one trailing
`Event` if a name remains. The kind is the variant name or the struct name.
It rejects unions and type, lifetime, or const parameters. `EventSet` accepts a nonempty
concrete enum of tuple variants, each wrapping one event type.

```rust
use kithara_derive::{Event, EventSet};

#[derive(Clone, Debug, Event)]
enum PlaybackEvent {
    Started,
    Stopped,
}

#[derive(Clone, Debug, EventSet)]
enum ObserverEvent {
    Playback(PlaybackEvent),
}

let event = ObserverEvent::from(PlaybackEvent::Started);
assert!(matches!(event, ObserverEvent::Playback(PlaybackEvent::Started)));
```

### Buffer-Pool Schemas

`Pool` accepts a concrete nonempty struct whose private named fields are
`PoolSlot<K>` (any path ending in `PoolSlot`, one key argument). It keeps the
declared struct and adds module-private `builder(OverallBudget)` with one
required `PoolConfig` setter per field, plus one `HasPool<K>` impl per field.
Refused: enums, tuple or unit structs, generics, visible fields, other field
types, and fields named `builder`, `build`, `__build_region`, or
`overall_budget`.

```rust
use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolSlot};

#[derive(Pool)]
pub struct AppPools {
    bytes: PoolSlot<u8>,
    samples: PoolSlot<f32>,
}

let config = || PoolConfig::builder().max_buffers(32).build();
let pools = AppPools::builder(OverallBudget(64 * 1024 * 1024))
    .bytes(config())
    .samples(config())
    .build()
    .expect("pool fits");
let mut bytes = pools.get::<u8>();
bytes.try_extend_from_slice(b"pcm").expect("within budget");
assert_eq!(&bytes[..], b"pcm");
```

`kithara-bufpool` re-exports the derive beside `PoolSlot`. Expansion names the
pool owner as the declaring crate reaches it: `kithara::bufpool` through
`kithara`, or `kithara_bufpool` directly. A manifest that names both owners is
refused because the facade `bufpool` module is optional and the crate cannot
say which owner it means. A repeated key, including one through two type
aliases, fails to compile.

## Key Types

- `#[derive(BuiltDefault)]` - `Default` through an existing builder
- `#[derive(Control)]` - document-owned UI size contract
- `#[derive(ControlPainter)]` - forwards structural draw arguments
- `#[derive(EnumStr)]` - closed enum vocabulary
- `#[derive(Mirror)]` - matching product conversion
- `#[derive(Patch)]` - `<Struct>Patch` and `<Struct>::apply`
- `#[derive(Phase)]` - closed typestate phase trait
- `#[derive(Pool)]` - pool schema builder and `HasPool<K>` dispatch
- `#[derive(Ranged)]` - bounded scalar construction and deserialization
- `#[derive(SkinWalk)]` - skin frame and text-role traversal
- `#[derive(Variants)]` - unit enum variants in declaration order
- `#[derive(Event)]` - registers a concrete event type
- `#[derive(EventSet)]` - consumer adapter over event channels
- `#[patch(skip)]` - not a document key; naming it is refused by name, not dropped silently
- `#[patch(nested)]` - field type has a patch; document names it under the same key; merge recurses
- `#[patch(attribute(...))]` - one generated patch-field attribute, for example `serde(with = "kithara_config::duration::option")` on `Duration`

## Integration

Document-configuration owners use this crate. `kithara-app` deserializes
generated patches from `app.yaml` and applies them.

See [crate contracts](https://github.com/zvuk/kithara/wiki/kithara-derive).
