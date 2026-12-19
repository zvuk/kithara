# Parity fixtures

Golden fixtures ported from `danigb/beat-this-rs` @ `089b509` (MIT), itself a
port of CPJKU `beat_this` (ISMIR 2024, MIT - code and weights).

- `golden_small.json` - beat/downbeat times in seconds produced by the Python
  reference `beat_this` v1.1.0 (`small1.ckpt`, minimal postprocessing, 50 fps)
  on `It Don't Mean A Thing - Kings of Swing.mp3`. Copied verbatim from
  `beat-this-rs/tests/fixtures/golden_small.json`.
- `beat_test_mono_22050.f32le` - the same track pre-decoded to raw mono f32
  little-endian PCM at 22 050 Hz (3 432 959 samples, 155.69 s). Produced offline
  from `beat-this-rs/test_files/It Don't Mean A Thing - Kings of Swing.mp3` with
  its `load_audio` path (symphonia 0.6 decode -> channel-average downmix ->
  rubato 3.0 sinc resample, `sinc_len` 256, Blackman-Harris2). That matches the
  parity suite input. Pre-decoding keeps `kithara-beat` free of decoder and
  resampler dependencies; its contract starts at mono f32 22 050 Hz.

Parity criterion: F-measure >= 0.99 at the standard +/-70 ms MIR window for both
beats and downbeats. The small structural model has logit peaks near `> 0`,
where rten float output differs from torch by an epsilon. So exact F = 1.0 is
not guaranteed. The full FP32 model achieves F = 1.0 and checks exact shared
pipeline stages.

## Degara goldens

Beat times in seconds, the reference the signal-processing backend is scored against, all
recorded by `record_degara_golden.py`.

| golden | fixture | from | beats | median |
|---|---|---|---|---|
| `golden_degara.json` | `beat_test_mono_22050.f32le` | whole file | 292 | 114.84 BPM |
| `golden_degara_track.json` | `track_excerpt_mono_22050.f32le` | whole file | 86 | 109.96 BPM |
| `golden_degara_windowed.json` | `beat_test_mono_22050.f32le` | windowed, 0 s | 289 | |
| `golden_degara_track_windowed.json` | `track_excerpt_mono_22050.f32le` | windowed, 0 s | 87 | |
| `golden_degara_track_windowed_from7.json` | `track_excerpt_mono_22050.f32le` | windowed, 7 s | 74 | |

`track_excerpt_mono_22050.f32le` is the first 45 s of `assets/track.mp3`, where the reference
holds one steady level and reading a submultiple is the failure to catch.

`tests/degara.rs` scores against the windowed goldens. Each call takes 30 s,
keeps the front 28 s, and cuts to length only while 32 s remains ahead. Sliced
into those windows, the whole-file goldens agree with the windowed runs at only
F = 0.64-0.84.

- **Reference**: Essentia 2.1-beta6-dev, macOS arm64 wheel. AGPL-3.0 - run for its output,
  never carried across.
- **Algorithm**: Essentia's BeatTrackerDegara at its defaults, minTempo 40, maxTempo 208.
- **Input**: the mono fixtures above, resampled 22 050 -> 44 100 Hz for the
  algorithm. Windowed goldens slice at 22 050 Hz first, matching the test.

Parity criterion: F-measure >= 0.85 at the +-70 ms MIR window, and a grid within 5% of the
reference's tempo.

## Spectral references

`reference_spectral_beat.json`, `reference_spectral_track.json` and
`reference_spectral_track_from7.json` pin raw `SpectralBeats` output on the
`tests/degara.rs` windows. Those windows cut from `beat_test_mono_22050.f32le`
and `track_excerpt_mono_22050.f32le` (from 7 s) as `[position bits, confidence]`
arrays. Positions compare as f32 bits, confidence within 1e-3. Record them again
only for an intended change of the detector:

```bash
KITHARA_BEAT_UPDATE_REFERENCE=1 just test run --lane=analysis -E 'test(spectral_beats)'
```

## Rounded wire grid

`benches/fixtures/rounded_grid.json` keeps the first 128 listed beats and 32
downbeats from a complete full-model `TrackAnalysis` read. It encodes 4
`[ord, start, step, count]` tuple runs in clean schema v1 (`v: 1`). Beat times,
ordinals, tempo, meter (`[4, 3]`), and duration stay `f64` bit-exact.
Publication identity and revision are sanitized; confidence and redundant
downbeat arrays are absent.

It is a codec fixture independent of any app catalog, stored under `benches` so
the published crate keeps it.
Source JSON SHA256: `14610af79dcfd1cfba1e0e493bfb0aed3d6f0224c3767d11680bb50db35a5e9a`.
Canonical fixture SHA256: `03e5aa14b64e44fd3e2edd235a72c03959535b164b050b10f9657597fb44a9f9`.
