<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-app-library

Workspace crate (`publish = false`) defining library sources for `kithara-app`.
Sources provide tree branches, rows, pages, and UI endpoints. The app renders
these and routes reads and writes to the owning source.

## Usage

A source exports a `Factory` that returns a `Registration`. It receives the
services the app shares with plugins in `Environment`, and its configuration
and cancellation token in `Context`. The context may also supply the source's
native preference file; an absent path requests session-only preferences. `Secrets::native` keeps secrets in the
`secrets` section of the configuration overlay it is given, or with the
`keystore` feature in the operating system's store; without either, such as in
the browser, every call returns `SecretError::Unsupported`.

Use `Registration::fill` to add a document to an app collection, and
`Registration::key_access` to grant the source's token to key requests of one
domain. The app builds the source after loading the text catalog.

`Playable` transfers the initial media URL and catalogue tags. A source can
also supply a stable catalogue identity and available `PlaybackChoice` URLs;
the initial URL must name one of those choices. Drag decoding validates the
identity, labels and HTTP URLs before the shell receives them. Sources without
quality choices keep their ordinary URL loading behavior.

```rust
use std::collections::BTreeMap;

use kithara_app_library::{InvalidPlayable, Playable, PlaybackChoice};
use kithara_net::Headers;
use url::Url;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let hls = Url::parse("https://example.com/master.m3u8")?;
    let mp3 = Url::parse("https://example.com/track.mp3")?;
    let mut playable = Playable::new(hls.as_str().to_owned());
    playable.title = Some("Nocturne".to_owned());
    playable.identity = Some("zvuk:track:42".to_owned());
    playable.choices = vec![
        PlaybackChoice { source: hls, headers: Headers::default(), label: "Auto".to_owned(), adaptive: true },
        PlaybackChoice { source: mp3, headers: Headers::default(), label: "MP3 320".to_owned(), adaptive: false },
    ];

    let record = BTreeMap::<String, String>::from(playable.clone());
    let decoded = Playable::try_from(record)?;
    assert_eq!(decoded, playable);
    assert_eq!(decoded.choices.len(), 2);

    assert!(matches!(Playable::try_from(BTreeMap::new()), Err(InvalidPlayable)));
    Ok(())
}
```

See [library sources](https://github.com/zvuk/kithara/wiki/kithara-app#library-sources)
for the source contract.
