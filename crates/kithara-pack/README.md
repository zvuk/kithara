<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![crates.io](https://img.shields.io/crates/v/kithara-pack.svg)](https://crates.io/crates/kithara-pack)
[![docs.rs](https://docs.rs/kithara-pack/badge.svg)](https://docs.rs/kithara-pack)
[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-pack

Deterministic standard USTAR resource packs, shared by native and WASM clients.
The crate owns framing, resource limits and whole-pack integrity. Applications
own grouping, network requests, credentials, caching and typed resource admission.
It does not extract files to disk or depend on the audio/UI runtime.

```rust
use kithara_pack::{Decoder, Event, Limits, PackPin, Writer};

let limits = Limits { entries: 16, entry_bytes: 64 << 20, payload_bytes: 128 << 20 };
let mut writer = Writer::new(Vec::new(), limits);
writer.append("manifest.json", 2, &b"{}"[..])?;
let bytes = writer.finish()?;
# Ok::<(), kithara_pack::Error>(())
```

Construct `Decoder::new(trusted_pin, limits)` before accepting bytes. It refuses
a pin outside the configured framing/payload budget. Feed each received network
chunk through `Decoder::next(&mut remaining)` until the input is consumed.
`Event::Entry` announces a canonical relative UTF-8 name and its payload range
in the archive. `Event::Data` borrows sequential payload bytes and their file
offset.

The reader keeps one 512-byte header plus at most `Limits::entries` names of
at most 255 bytes. It never keeps payload bytes. Consumers must stage events and
publish only after `finish()` returns a checked `Directory` and their own
resource checks succeed. `Directory::range` and `entries` expose only checked
payload bounds; `Directory::pin` identifies the checked backing. Any decoding
error invalidates the reader; dropping the reader and staged owner cancels the
transfer.

Only regular USTAR entries are supported. Links, extension records, duplicate
or unsafe names, corrupt headers, invalid padding, truncation and trailing bytes
are errors. Two zero blocks end the archive. Compression and HTTP Range are not
part of this contract. The writer fixes ownership, permissions and timestamps;
ordered names and bytes completely determine the resulting pack.

Build an archive from explicitly ordered files (output must not already exist):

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

Name the published archive by its SHA-256 and publish that digest and byte length
through the application bootstrap/catalog. Unchanged groups retain URLs and use
the application's existing immutable HTTP cache policy. Do not combine the whole
catalog into a single download when only one resource group is demanded.

The `web` feature exports `WebDecoder` through wasm-bindgen, using this same
reader. Construct `WebDecoder(length, digestBytes, maxEntries, maxEntryBytes, maxPayloadBytes)`
and call `push(chunk, callback)` with chunks up to 64 KiB. Entry callbacks
receive `(path, size, undefined)` and data callbacks `(null, offset, Uint8Array)`.
The adapter checks the host array length before copying into one reusable
64 KiB scratch buffer; it never marshals an oversized input into WASM first.

Call `finish()` before publishing, then `free()` on every path. Callback
exceptions close the reader permanently. Hosts use the same reader without
imposing application-specific payload formats.

See [crate contracts](https://github.com/zvuk/kithara/wiki/Crates) for the workspace ownership map.

## Runtime loading

Enable `runtime` and select the application's HTTP backend and TLS features.
On native targets, poll opens inside the application runtime.
Construct `PackLoader::new(store, pools)` with the shared store and its pool
region. Pass the application downloader to `remote` even on a cache hit.
Supply a distinct discriminator for each security namespace that shares a URL.
The default layout ignores the query and fragment. The full digest and decoded
length select the version within that namespace.

Each open takes a cancellation child. Concurrent opens share the pending
writer and its transfer. The last waiter releases uncommitted storage.
The first writer's limits bound the transfer. Each waiter also checks its own
limits before admission. A failed open returns an error without a retry.
Keep the previous ready pack until the replacement succeeds.

On native targets, `local` copies an absolute source into owned store backing.
Cache hits and local copies use one pooled buffer of at most 16 KiB.
Remote writes use borrowed downloader chunks. The decoder retains one header
and bounded directory metadata. The memory store uses the pool for writes.
At commit, storage copies the snapshot and releases the working buffer.
Browser memory entries last at most for the store lifetime.

A ready pack retains its reader lease. Entry reads require the entire requested
span to fit. No entry includes padding or bytes from another file.
