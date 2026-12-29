# Pop mixing baseline

The native `pop_mixing_matrix` test target runs public WAV controls. It prints
`not run` for the private matrix when `KITHARA_POP_ROOT` is absent. A green
test without private inputs gives no commercial acceptance evidence.

Run the registered analyzer target with the pinned model and decoder.

```sh
just test run --flash=off --net-backend=none --no-default-features --features beat-nn-full,symphonia --narrow='binary_id(=kithara-analyze::pop_mixing_matrix)' --success-output immediate
```

For private runs, add `--profile stress -E 'test(=private_baseline)'`.
For the scoring pass, use `--profile stress -E 'test(=independent_receipts)'`.

Keep the private directory outside Git. Store each delivered rendition as
`<id>.mp3`. Freeze `corpus.json` as an ordered array of entries with these fields.

- `id` is the decimal Zvuk ID as a string. `sha256` is the lowercase digest
  of the delivered MP3. Both must be unique.
- `split` is `dev` or `heldout`. The 48 original IDs use the listening-audited
  `class` value `techno` or `pop`. New recordings use `dance`, `backbeat`,
  `halftime`, `kickless` or `syncopated`. Each new class needs at least four
  recordings and both splits. The additions span 80 through 150 BPM.
- `reference` contains independent `bpm`, nullable `beats_per_bar`, and sorted
  `beats_s`, `downbeats_s`, `backbeats_s` arrays in media seconds. Use null
  for a reference with no provable meter. Never derive labels from CLI output.
- `sections` contains `body_start_s`, `outro_start_s`, nullable
  `first_mix_in_bar` and `last_mix_out_bar`, and `ambiguous_s` as an array
  of half-open time pairs. Times before the body mark the intro.

Select one split with `KITHARA_POP_SPLIT` and a new alphanumeric or hyphenated
run name with `KITHARA_POP_REPORT`. The runner creates
`<run>-<split>.json` once. Freeze settings before the held-out run.
Compare runs only with identical corpus digests and splits.

Include missing files, incomplete records, and unknown meters in track counts.
The false confirmation rate counts only confirmed meters. Count a false
confirmation if the reference has no meter or the bar widths differ.
Also count one if the absolute downbeat p95 is absent or at least half a
reference beat. Count each track once.

Phase errors use the nearest published markers without a fitted offset.
Half and double tempo tags use a relative tolerance of two percent.

Both passes select Symphonia with gapless trimming disabled. The Host uses
120 BPM and a ten-second crossfade.
The report records the queue advance reason and the consumed source marks
relative to the media origin. It samples speed and overlap every 512 frames.

The first and last consumed marks describe block boundaries.
They cannot measure skipped audio at the exact start or terminal frame.
Both `skipped_intro_s` and `skipped_outro_s` are null.
`skipped_audio_unavailable` states this limitation.
Captured Master PCM uses 48 kHz stereo interleaved little-endian floats in
`<pcm_sha256>.f32le` beside the report. Keep these files private.

Run `independent_receipts` with `KITHARA_POP_BASELINE` set to the baseline
path and `KITHARA_POP_RECEIPTS` set to the path of a private JSON array.
This writes a separate `.scored.json` report without a second render.
Each scoring pass uses only the supplied receipts. For each omitted pair,
it resets PCM to indeterminate and clears the listening ID and clash count.

Each entry names `from`, `to`, `mode` (`next` or `natural`), and the exact
`capture_sha256` from the measured pair. Each element of `windows` contains
`sample_rate` and `oracle`. Store the serialized
`kithara_integration_tests::cochlea::phase::Window` in `oracle` without changes.
Keep its verdict, signed frame offsets, and annotation Host frames.
Each candidate needs one consumed owner within the oracle search radius.
Shared annotations and offsets must agree across overlapping windows.

Annotation `source` uses media frames at the receipt `sample_rate`.
The scorer subtracts the decoded origin frame from the recorded raw extent.
It rescales this exclusive endpoint to the oracle rate with ceiling division.
Both source rate and media origin come from the measured track record.

The scorer joins offsets by common Host frame. Four bars span 16 Host beats.
The window needs at least four attacks per side and four common Host beats.
A backbeat window can contain eight attacks. Oracle failures remain failed,
and oracle indeterminate verdicts remain indeterminate with their original reason.
A nonzero analyzer exit remains a process failure even with complete JSON output.

Run the oracle across the entire overlap, from the incoming start to the
outgoing end. Supply every returned window in order, including overlapping
four-bar windows and boundary windows. The scorer checks this coverage through
the same oracle. A failure in any window keeps the pair failed, even with
incomplete evidence elsewhere. Empty evidence is indeterminate.

Candidate and consumed coordinates must lie inside the full captured overlap.
Qualified candidates must retain the native PCM context at capture boundaries.
Internal window boundaries do not limit early attacks.

Use a separate `listening_id` and `vocal_clashes` count,
both nullable. A missing listening receipt cannot attest zero clashes.
No baseline result authorizes publication or proves a post-fix improvement.
