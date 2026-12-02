<div align="center">

<img src="https://raw.githubusercontent.com/zvuk/kithara/main/logo.svg" alt="kithara" width="300">

</div>

<div align="center">

[![License](https://img.shields.io/badge/license-MIT%2FApache--2.0-blue.svg)](https://github.com/zvuk/kithara/blob/main/LICENSE-MIT)

</div>

# kithara-app-zvuk

Workspace crate (`publish = false`) providing the Zvuk library source and page.
Supports search, liked tracks, playlists, HLS/progressive stream resolution, and like/unlike
requests on native and WASM targets.

## Usage

Add `Source::FACTORY` to the app's source list; it mounts the source from
its `sources.zvuk` entry. `Source::registered` builds the same registration
over services the caller supplies.

```rust,no_run
use std::{path::PathBuf, sync::Arc};

use kithara_app_library::{Registration, Secrets};
use kithara_app_zvuk::{Client, Config, Opener, Source};
use kithara_net::{HttpClient, RetryPolicy};
use kithara_platform::{CancelToken, tokio::runtime::Handle};

fn mount_zvuk(
    net: HttpClient,
    open: Arc<dyn Opener>,
    runtime: &Handle,
    cancel: CancelToken,
) -> Result<Registration, Box<dyn std::error::Error>> {
    let config: Config = serde_json::from_str(r#"{"user_agent": "my-player/1.0"}"#)?;
    let mutations = net.with_retry_policy(RetryPolicy::builder().max_retries(0).build());
    let registration = Source::registered()
        .client(Client::with_transports(net, mutations, &config))
        .secrets(Secrets::native(None))
        .open(open)
        .runtime(runtime)
        .cancel(cancel)
        .settings_path(PathBuf::from("zvuk.json"))
        .call()?;
    Ok(registration)
}
```

### Configuration

The source owns the schema of its entry. `user_agent` is the client identity
every request carries; it is a literal or an environment reference that the
document resolves like any other. A null or absent entry mounts no source.

```yaml
sources:
  zvuk:
    user_agent: <client identity>
```

### Account

The account connects through Zvuk's device sign-in: Connect requests a code,
opens its confirmation page in the system browser and polls, at most every two
seconds, until the code is confirmed, expires or is cancelled. The access token lives
under the key `zvuk` of the app's secret store: the `secrets` section of the
configuration overlay, or with `keystore` the operating system's store under the
service `kithara`. A stored token starts the account signed in; a build without
`keystore` also takes one written by hand as `secrets: { zvuk: <token> }`.
Disconnect asks Zvuk to revoke the session and removes the stored token whatever
Zvuk answers; a code confirmed while the store refuses the write is revoked
again.

The account task is the single writer of the token. Catalogue requests and the
`zvuk.com` key grant read it per request; without a token the catalogue sends
no request. The token stays out of `Debug` output, errors and logs.

Catalogue reads keep the shared client's retry policy; like and unlike requests
go out once.

### Search

Search offers Tracks, Artists and Albums scopes over one trimmed query. Changing
scope keeps that query and replaces the previous result set; up to three service
suggestions can replace it explicitly. Load more follows the accepted opaque
cursor and appends each stable result identity at most once. Artist and album
rows open their track lists through their stable identities, and Back restores
the retained search without another request.

Track metadata appears before stream resolution. Pending, unavailable or failed
stream rows stay visible but carry no drag data; changing the query, scope,
entity, account or shutting down cancels the obsolete request and enrichment.

See [library sources](https://github.com/zvuk/kithara/wiki/kithara-app#library-sources)
for the source contract.

### Streaming

Adaptive streaming chooses the initial URL for new resources: adaptive HLS
when enabled, progressive MP3 or FLAC when disabled. New fixed loads prefer
available High MP3, then Mid MP3, then lossless FLAC. The source supplies its
available quality URLs and stable catalogue identity in the drag snapshot;
changing the source preference leaves earlier snapshots intact. A deck's
explicit AUTO or fixed-quality choice governs its loaded track independently.

The native application stores the preference in `kithara/zvuk.json` under the
operating system's user configuration directory. Writes finish before the
switch accepts its new value; a failure is shown and preserves the accepted
value. The sidecar does not modify the secret overlay. A caller supplying
`Source::registered` without `settings_path` explicitly gets a session preference.
