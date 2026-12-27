# iOS playlist verification

Run from the demo directory after project generation. Set `DESTINATION`
to an iPhone simulator destination and `DD` to an absolute DerivedData
path outside Git. Keep the same path for all builds.

## Selector and queue

Unset the playlist environment variables. Run the four UI classes.
Check the result bundle for executed tests in each class and four screenshots.

```sh
xcodebuild test -project KitharaDemo.xcodeproj -scheme KitharaDemoUITests_iOS \
  -destination "$DESTINATION" -derivedDataPath "$DD" \
  -only-testing:KitharaDemoUITests_iOS/PlayerComparison \
  -only-testing:KitharaDemoUITests_iOS/PlayerScreenshots \
  -only-testing:KitharaDemoUITests_iOS/PlaylistSelector \
  -only-testing:PlaylistSwitchUITests_iOS/PlaylistSwitch
```

## Configured apps

The configured tests require the open catalog cutover. Export
`KITHARA_DEMO_PLAYLIST_URLS` with the Techno and Pop manifest URLs.
Set `KITHARA_PLAYLIST_EXPECTATIONS` to the absolute path of a JSON file
outside Git. Use keys `open`, `techno` and `pop`. Each value must contain
`title` and `firstTrack` strings from the approved catalog. Use distinct
catalog titles. Include no URLs or credentials. Keep test results private.

```sh
for scheme in ConfiguredPlaylists_iOS ConfiguredPlaylistsRx_iOS; do
  xcodebuild test -project KitharaDemo.xcodeproj -scheme "$scheme" \
    -destination "$DESTINATION" -derivedDataPath "$DD" \
    KITHARA_PLAYLIST_EXPECTATIONS="$KITHARA_PLAYLIST_EXPECTATIONS" || exit 1
done
```

Confirm that both runs pass `testOpenTechnoPopRoundTrip`. Check the
packaged catalog IDs and order separately. The test checks the selector
and first track after each switch. It does not measure audio playback.

## Public rebuild

After OSS task 2.2, unset `KITHARA_DEMO_PLAYLIST_URLS`,
`KITHARA_DEMO_PLAYLIST_SHA256S`, `KITHARA_DEMO_PLAYLIST_STAGED_DIR`
and `KITHARA_PLAYLIST_EXPECTATIONS`. Rebuild both apps without cleaning.
Inspect each public app for one open catalog in `DemoPlaylists.json`,
no raw `MixPlaylist` folder and no private data. Check the hosted test
app and macOS app too. Check Git status after each build. Run the OSS
checks on tracked resources, public bundles and logs before release.
