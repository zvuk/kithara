<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-pack.svg)](https://crates.io/crates/kithara-pack)
[![docs.rs](https://docs.rs/kithara-pack/badge.svg)](https://docs.rs/kithara-pack)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-pack

Deterministic USTAR resource packs for native and WASM clients. The crate checks
names, sizes, framing and SHA-256 without extracting files. Applications own
grouping, credentials, cache policy and payload checks.

## Usage

```rust
use kithara_pack::{Decoder, Event, Limits, PackPin, Writer};

let limits = Limits { entries: 16, entry_bytes: 64 << 20, payload_bytes: 128 << 20 };
let mut writer = Writer::new(Vec::new(), limits);
writer.append("manifest.json", 2, &b"{}"[..])?;
let bytes = writer.finish()?;
# Ok::<(), kithara_pack::Error>(())
```

Pass a trusted pin and limits to `Decoder::new`. For each chunk, call
`next(&mut remaining)` until empty. Stage each `Event::Entry` name and range
and each borrowed `Event::Data` slice. Publish only after `finish()` returns a
checked `Directory` and application checks pass. Discard staged data on error.

The decoder keeps one 512-byte header and up to `Limits::entries` names of
at most 255 bytes. It rejects links, extensions, unsafe or duplicate paths,
bad padding, truncation and trailing bytes. Packs must end with two zero blocks.

### Build a pack

Use ordered files and a new output path. Publish the digest and byte length
in the application catalog. Keep a stable URL for each unchanged group.

```sh,doctest
pack_dir=$(mktemp -d)
trap 'rm -rf "$pack_dir"' EXIT
printf '{}' > "$pack_dir/manifest.json"
cargo run --locked --profile test-release -p kithara-pack --features cli -- \
  --root "$pack_dir" --output "$pack_dir/bootstrap.tar" manifest.json
pack_names=$(tar -tf "$pack_dir/bootstrap.tar")
test "$pack_names" = manifest.json
pack_payload=$(tar -xOf "$pack_dir/bootstrap.tar" manifest.json)
test "$pack_payload" = '{}'
```

## Features

### Runtime loading

Enable `runtime` and select HTTP and TLS features. Use `PackLoader::new(store,
pools)` with the shared store and its pool region. On native targets, open
packs inside the application runtime. Pass the application downloader to
`remote` and a separate discriminator for each security namespace.
The default key ignores query and fragment and includes the digest and length.

Give each open a cancellation child. Concurrent opens share one transfer under
the first writer's limits. Each caller also checks its own limits. The last
waiter releases uncommitted storage. A failed open does not start a new fetch.
Keep the previous ready pack until its replacement succeeds.

Native `local` copies an absolute file into the store. Local copies and cache
checks use one pooled buffer of up to 16 KiB. Remote writes borrow downloader
chunks. The memory store copies the snapshot at commit and releases its pooled
buffer. Browser memory entries expire with the store or earlier.
`ReadyPack` holds the reader and bounds each read to one entry.

### Web decoder

The `web` feature exports `WebDecoder(length, digestBytes, maxEntries,
maxEntryBytes, maxPayloadBytes)`. Call `push(chunk, callback)` with up to
64 KiB per chunk. Callbacks receive `(path, size, undefined)` for entries and
`(null, offset, Uint8Array)` for data. A callback exception closes the decoder.
Call `finish()` before publication and `free()` on every path.

See [crate contracts](https://github.com/zvuk/kithara/wiki/Crates) for the workspace ownership map.
