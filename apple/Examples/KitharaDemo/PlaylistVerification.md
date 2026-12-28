# iOS playlist checks

Run from the demo directory after project generation. Set `DESTINATION`
to an iPhone simulator destination. Use one Render run for all steps.
Check that the run directory and the system disk use different devices.

```sh
set -eu
B=$("$HOME/.local/bin/build-temp" ios-playlists)
B=$(cd "$B" && pwd -P)
case "$B" in /Volumes/Render/*) ;; *) exit 1 ;; esac
test "$(stat -f %d "$B")" != "$(stat -f %d /System/Volumes/Data)"
export TMPDIR="$B/tmp/"
DD="$B/derived-data"
clear_playlists() {
  unset KITHARA_DEMO_PLAYLIST_URLS KITHARA_DEMO_PLAYLIST_SHA256S
  unset KITHARA_DEMO_PLAYLIST_STAGED_DIR KITHARA_PLAYLIST_EXPECTATIONS
}
build_playlist_hosts() {
  xcodebuild build-for-testing -project KitharaDemo.xcodeproj \
    -scheme KitharaDemoUnitTests_iOS -configuration Debug \
    -destination "$DESTINATION" -derivedDataPath "$DD"
  git status --short
  xcodebuild build -project KitharaDemo.xcodeproj \
    -scheme KitharaDemoUITests_macOS -configuration Debug \
    -destination 'platform=macOS' -derivedDataPath "$DD"
  git status --short
}
```

## Selector and queue

Run all four classes. Check that each test passes. Reject skipped tests.
Check the four tab screenshots in the result bundle.

```sh
clear_playlists
xcodebuild test -project KitharaDemo.xcodeproj -scheme KitharaDemoUITests_iOS \
  -destination "$DESTINATION" -derivedDataPath "$DD" \
  -resultBundlePath "$B/selector.xcresult" \
  -only-testing:KitharaDemoUITests_iOS/PlayerComparison \
  -only-testing:KitharaDemoUITests_iOS/PlayerScreenshots \
  -only-testing:KitharaDemoUITests_iOS/PlaylistSelector \
  -only-testing:PlaylistSwitchUITests_iOS/PlaylistSwitch
git status --short
```

## Configured apps

Use the approved open catalog. Export `KITHARA_DEMO_PLAYLIST_URLS` as
a JSON array with the Techno and Pop manifest URLs in that order.
Set `KITHARA_PLAYLIST_EXPECTATIONS` to an absolute JSON file path outside Git.
Use keys `open`, `techno` and `pop`. Each object must contain three strings.

| Key | Approved manifest field |
| --- | --- |
| `title` | `title` |
| `firstTrack` | `tracks[0].title` |
| `firstTrackId` | `tracks[0].id` |

Use distinct catalog titles and distinct first track IDs for this test.
Exclude URLs and credentials from this file.
Keep the results private. Run the schemes in sequence.

```sh
for scheme in ConfiguredPlaylists_iOS ConfiguredPlaylistsRx_iOS; do
  xcodebuild test -project KitharaDemo.xcodeproj -scheme "$scheme" \
    -destination "$DESTINATION" -derivedDataPath "$DD" \
    -resultBundlePath "$B/$scheme.xcresult" \
    KITHARA_PLAYLIST_EXPECTATIONS="$KITHARA_PLAYLIST_EXPECTATIONS"
  git status --short
done
build_playlist_hosts
```

Check that both runs pass `testOpenTechnoPopRoundTrip`. Check the packaged
catalog IDs and order separately. The test checks the selector, the first
queue entry and the paused state. It does not measure audio playback.

## Public rebuild

After OSS task 2.2, rebuild all targets without cleaning DerivedData.

```sh
clear_playlists
for scheme in KitharaDemo_iOS KitharaDemoRx_iOS; do
  xcodebuild build -project KitharaDemo.xcodeproj -scheme "$scheme" \
    -configuration Debug -destination "$DESTINATION" -derivedDataPath "$DD"
  git status --short
done
build_playlist_hosts
```

Require only the open catalog in `DemoPlaylists.json` for `KitharaDemo_iOS`,
`KitharaDemoRx_iOS` and `KitharaDemo_macOS`. The macOS UI scheme builds
the macOS app. The unit tests use `KitharaDemo_iOS` as their host.
Check its catalog again after `build-for-testing`.

`PlaylistHost_iOS` serves only `PlaylistSwitch`. Its two fixture catalogs
share the first track. Keep both catalogs for this test.

Reject raw `MixPlaylist` folders, private catalogs and secrets.
Check that Git shows no downloads.
Check for stale `Sources/Generated/Secrets.swift`. Run the OSS checks on
tracked resources, public bundles and logs before release.
