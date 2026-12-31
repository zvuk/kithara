# Pop mixing matrix

Run the public rhythm and phase controls in the native sync suite.

```sh
just test run -p kithara-sync-tests --test sync -E 'test(pop_mixing_matrix)'
```

Run the analyzer and offline Host controls with the pinned model and decoder.
The audit reports `not run` when `KITHARA_POP_ROOT` is absent.
A public run gives no commercial acceptance evidence.

```sh
just test run --flash=off --net-backend=none -p kithara-analyze --test pop_mixing_matrix --no-default-features --features beat-nn-full,symphonia --success-output immediate
```

For each private step, append one row of arguments to the analyzer command.
Only the audit runs by default. The other four steps require ignored-test selection.

| Step | Arguments |
| --- | --- |
| Reconcile the corpus | `--profile stress -E 'test(=private_audit)'` |
| Measure one split | `--profile stress --run-ignored=only -E 'test(=private_baseline)'` |
| Score one split | `--profile stress --run-ignored=only -E 'test(=independent_receipts)'` |
| Compare two runs | `--profile stress --run-ignored=only -E 'test(=private_comparison)'` |
| Stage local manifests | `--profile stress --run-ignored=only -E 'test(=private_catalog)'` |

## Private audit

Set `KITHARA_POP_ROOT` to a private directory outside Git.
Keep credentials, audio, reports, annotations and catalogs outside Git.
Only the authorized operator can select recordings and approve their distribution.

Store each delivered rendition as `<id>.mp3`.
Freeze `corpus.json` as an object with two ordered arrays.
Use `original_ids` for the 48 decimal ID strings in the original study order.
Take this roster from the archived study input before classification.
Keep it fixed when the demo playlist changes.

For every private step, set `KITHARA_POP_ROSTER_SHA256` to the lowercase
SHA-256 digest from the independent study archive. The digest covers the
ordered array of ID strings in compact UTF-8 JSON without a final newline.
Never derive this value from the submitted corpus. The audit records this
digest and the digest of the complete corpus separately.

Use `tracks` for all original and added entries with these fields.

- `id` is a positive decimal Zvuk ID string without leading zeros.
  `sha256` is the lowercase digest of the delivered MP3. Both must be unique.
- `split` is `dev` or `heldout`. The 48 original IDs use the listening-audited
  `class` value `techno` or `pop`. New recordings use `dance`, `backbeat`,
  `halftime`, `kickless` or `syncopated`. Each new class needs at least four
  recordings and both splits.
- The additions span 80 through 150 BPM. Include both endpoints in each split
  to schedule both directions. If a split lacks either endpoint, its
  `extreme_pair` reports `not run`.
- `reference` contains independent `bpm`, nullable `beats_per_bar`, and sorted
  `beats_s`, `downbeats_s`, `backbeats_s` arrays in media seconds. Use null
  for a reference with no provable meter. Never derive labels from CLI output.
- `sections` contains `body_start_s`, `outro_start_s`, nullable
  `first_mix_in_bar` and `last_mix_out_bar`, and `ambiguous_s` as an array
  of half-open time pairs. Times before the body mark the intro.
- `audit` contains `title`, a unique `recording_id`, a human `listening_id`
  and a `reference_id` for the independent annotations. Use nonempty strings.
  Give alternate encodings of one performance the same recording ID.
- For the original 48 tracks, omit `audit.enrichment`. For each addition,
  include `artist`, release `year`, and the arrays `vocals` and `drums` in
  `audit.enrichment`. Cover both `female` and `male` vocals and both `live`
  and `programmed` drums across the additions. Include different artists and years.
  Backbeat and halftime tracks need backbeat annotations.

Listen to all 48 original entries. Check positions 1, 5, 7, 11, 12, 13, 19,
27, 29, 34, 35 and 42 before signing the partition.
`private_audit` writes `<corpus_sha256>.audit.json` with the original positions,
final class counts, annotations and additions. It checks the supplied records.
Only the curator can attest to the listening and annotation work.

## Pinned baseline

Select one split with `KITHARA_POP_SPLIT` and a new alphanumeric or hyphenated
run name with `KITHARA_POP_REPORT`. The runner creates
`<run>-<split>.json` once. Freeze settings before the held-out run.
Compare runs only with identical corpus digests and splits.

Use the same analyzer binary for both splits of a run.
Each invocation processes one file with `--symphonia --jobs 1 --artifacts waveform,beat,key --format json`.
This keeps the process exit code with its own track.
The report records the analyzer digest, version, backend, features,
`beat_this_full_v1` tag and artifact fingerprints.

For each eligible track, the runner stores only the compact nested `grid`
in `<grid_sha256>.grid.json`. The analyzer must return a complete record,
full source coverage, no missing frames and a final v1 grid for this ID.
The grid duration in frames must equal the raw extent minus the origin frame.
The `candidate` flag indicates local eligibility. Keep all other rows in the report.

Include missing files, incomplete records, and unknown meters in track counts.
The false confirmation rate counts only confirmed meters. Count a false
confirmation if the reference has no meter or the bar widths differ.
Also count one if the absolute downbeat p95 is absent or at least half a
reference beat. Count each track once.

Phase errors use the nearest published markers without a fitted offset.
Half and double tempo tags use a relative tolerance of two percent.

Both passes select Symphonia with gapless trimming disabled.
`decoder_backend` records the requested backend. The public WAV controls
check decoded rates and frame counts against the input files.
The Host uses 120 BPM and a ten-second crossfade.
The report records the queue advance reason and the consumed source marks
relative to the media origin. It samples speed and overlap every 512 frames.

Queue errors and unsyncable tracks record a failed capture.
Neither outcome proves a transition refusal.

The first and last consumed marks describe block boundaries.
They cannot measure skipped audio at the exact start or terminal frame.
Both `skipped_intro_s` and `skipped_outro_s` are null.
`skipped_audio_unavailable` states this limitation.
Captured Master PCM uses 48 kHz stereo interleaved little-endian floats in
`<pcm_sha256>.f32le` beside the report. Keep these files private.

The deck uses a crossfader gain of 0.25 for headroom. The harness repeats
each captured transition with the outgoing slot muted before the overlap.
Both passes must have the same timing, consumed source mapping and speed
measurements. Neither pass can apply limiter reduction.

For a checked replay, the capture binds two private files by digest.
`<mapping_sha256>.mapping.json` contains both consumed source traces.
`<incoming_sha256>.incoming.f32le` contains the isolated incoming overlap.
An unavailable replay leaves phase indeterminate.

## Independent scoring

Run `independent_receipts` with `KITHARA_POP_BASELINE` set to the baseline
path and `KITHARA_POP_RECEIPTS` set to the path of a private JSON array.
Use `<run>-<split>.receipts.json` for each array.
This writes a separate `.scored.json` report without a second render.
Each scoring pass uses only the supplied receipts. For each omitted pair,
it resets PCM to indeterminate and clears the listening ID and clash count.

Each entry names `from`, `to`, `mode` (`next` or `natural`), and the exact
`capture_sha256` from the measured pair. Set `sides` to null for listening
alone. Otherwise supply two objects in outgoing and incoming order.
Each object contains a nonempty `provenance`, a `profile` of `Kick` or
`Backbeat`, and sorted `attacks` as pairs of media frame and planned
absolute Host frame.

Use 48 kHz on both axes. Include only Host beats in the overlap.
At 120 BPM every Host beat lands on the 24,000-frame grid.
Do not submit consumed positions, offsets, windows or verdicts.

The scorer checks both digests. It subtracts the incoming overlap from
the recorded Master and maps each attack through the consumed source spans.
An attack needs a unique mapping. The native oracle measures both channels
of each deck. Each candidate needs one consumed owner in the search radius.

Shared annotations and offsets must agree across overlapping windows.
The scorer subtracts the decoded origin frame from the recorded raw extent.
It rescales this exclusive endpoint to the oracle rate with ceiling division.
Both source rate and media origin come from the measured track record.

The scorer joins offsets by common Host frame. Four bars span 16 Host beats.
The window needs at least four attacks per side and four common Host beats.
A backbeat window can contain eight attacks. Oracle failures remain failed,
and oracle indeterminate verdicts remain indeterminate with their original reason.
A nonzero analyzer exit remains a process failure even with complete JSON output.

The oracle runs across the entire overlap from the incoming start to the
outgoing end. The scorer keeps all four-bar and boundary windows in order.
A failure in any window keeps the pair failed, even with
incomplete evidence elsewhere. Empty evidence is indeterminate.

Candidate and consumed coordinates must lie inside the full captured overlap.
Qualified candidates must retain the native PCM context at capture boundaries.
Internal window boundaries do not limit early attacks.

Use a separate `listening_id` and `vocal_clashes` count,
both nullable. A missing listening receipt cannot attest zero clashes.
No baseline result authorizes publication or proves a post-fix improvement.

## Post-fix comparison

After the analysis and transition changes land, repeat both splits under
a new run name. Keep the corpus bytes and delivered MP3s unchanged.
Set `KITHARA_POP_BEFORE` and `KITHARA_POP_AFTER` to the two run names.
Supply all four raw reports and all four receipt arrays in the private directory.
Use `[]` to record absent receipts for a split.

`private_comparison` checks the corpus, pins, ordered tracks, pair identities,
capture digests and denominators. It scores the original receipts again.
It writes `<before>.<after>.comparison.json` once. Each split keeps the
input digests, counts, track metrics, Host outcomes, oracle verdicts,
listening IDs and clash counts.

Deltas subtract the old value from the new one. Missing measurements produce
null deltas. Phase deltas need complete window evidence on both sides.
A lower p95 cannot override a failed window.

`new_final` marks a change to a complete final grid. `new_candidate` marks
new local eligibility. Both fields are null if either analysis did not run
or the process failed. Review each change and get listening sign-off.

## Private catalog staging

Set `KITHARA_POP_REPORT` to the chosen run name.
Use a new Silvercomet prefix for each catalog.
Use `https://media.silvercomet.top/kithara/demo/<version>/<catalog>`,
where `version` is `v2` or later and `catalog` is `techno` or `pop`.
Keep every earlier edition for rollback. The private publisher handles
rights, asset transfer, HTTP checks and full MP3 decoding.

Set `KITHARA_POP_DELIVERY` to the publisher's JSON receipt file.
It contains `version` and a `tracks` array of selected entries.
Include at least one entry per catalog. Each entry contains these fields.

- `id`, `audio_url` and `grid_url` identify the asset pair under the prefix.
  Use `audio/<id>.mp3` and `grids/<id>.json`.
- `audio_status` and `grid_status` must both equal 200.
  `audio_sha256` and `grid_sha256` must match the measured files.
- `full_decode` must be true. `decoded_source` contains the delivered
  `sample_rate`, `media_origin_s` and `extent_frames`.
  Use the raw Symphonia clock with gapless trimming disabled.

`private_catalog` checks the receipts and local files. Each manifest must
contain at most 250 tracks and fit in 2 MiB. The harness writes the two
v1 manifests to `<version>/<catalog>/playlist.json` under the private root.
It cannot attest to remote delivery. The publisher must publish the manifests
last and check the iOS build with `KITHARA_DEMO_PLAYLIST_URLS`.
Load Techno, Pop and Underground Techno & Electro.
