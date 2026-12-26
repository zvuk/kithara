# Two-deck variant alignment

The `kithara-sync-tests` crate runs two decks of one track in `tests/crates/sync`.
This matrix checks that decoded PCM from HLS variants keeps one content clock.

## Codec profile audit

`DelayProfile::table_frames` sets the encoder bound in decoded frames.
The bound adds the backend decoder delay from `DelayProfile`.
Vorbis and ADPCM return no estimate.

| Codec | Encoder bound |
| --- | --- |
| AAC-LC | 2112 |
| HE-AAC v1 | 4224 |
| HE-AAC v2 | 6144 |
| MP3 | 576 |
| Opus | 312 |
| FLAC, ALAC, PCM, APE | 0 |
| Vorbis, ADPCM | no estimate |

The decoder marks delay `Declared` when AAC carries `elst` or `iTunSMPB`.
`crates/kithara-decode/src/mp4/scan.rs` reads `elst` and `iTunSMPB`.
`crates/kithara-decode/src/gapless/mp4.rs` prefers `elst` over `iTunSMPB`.
Zero leading and trailing counts do not declare delay.
A lossless codec settles at 0 without comparison.

An undeclared lossy variant can resolve by comparison against a declared or lossless sibling.
If comparison fails, the decoder uses the table bound.
If the table returns no bound, the decoder has no estimate.

| Stream | Profiles | Delay path |
| --- | --- | --- |
| Prod Zvuk DRM HLS | HE-AAC v2, two AAC-LC, FLAC on 8 of 10 listed tracks | Tests name these codecs. Gapless tags are not recorded. FLAC settles at 0. Undeclared AAC compares against FLAC. Tracks `79829257_2` and `34487517_1` omit FLAC. Undeclared AAC uses the table. |
| Stage Zvuk DRM HLS | HE-AAC v1 | Tests name HE-AAC v1. Gapless tags are not recorded. Undeclared delay uses table 4224 when no anchor exists. |
| Zvuk progressive | MP3 | A LAME tag declares delay. Without that tag, the table bound is 576. |
| Prepared `hls-zvuk-112355726` | HE-AAC v2, two AAC-LC, FLAC | The fixture contract records `mp4a.40.29`, `mp4a.40.2`, and `fLaC`. Gapless tags are not recorded. |
| `mixed_codec_ladder` and `long_hls` | AAC-LC 64k, 128k, 256k and FLAC | Mux writes no gapless boxes. AAC is undeclared. FLAC settles at 0. Undeclared AAC can resolve by comparison. |
| `gapless_hls` | same four variants | Mux writes `elst` and `iTunSMPB`. AAC is declared. |
| `packaged_ladder` | three AAC-LC variants | Mux writes no gapless boxes. No lossless sibling exists. Undeclared AAC uses table 2112. |
| `startup_codec_ladder` | HE-AAC v2 64k, AAC-LC 128k, AAC-LC 256k, FLAC | Default mux writes `elst`. AAC leading delay includes encoder `codec_delay`. FLAC settles at 0. |
| `hls_variants` catalog | AAC-LC, HE-AAC, HE-AAC v2, FLAC | Default profiles write no gapless boxes. Profiles with `Edts`, `ItunSmpb`, or `Both` declare delay. FLAC settles at 0. |
| Packaged fMP4 bodies | AAC-LC, HE-AAC v1, HE-AAC v2 | Default mux writes no gapless boxes. `he_aac_implicit` writes `iTunSMPB` on the declared case. |
| Encoded files | MP3, FLAC, ALAC | FLAC and ALAC settle at 0. MP3 uses a LAME tag or table 576. |

`probe_codec_gapless` reads MP4 tags only for AAC-LC, HE-AAC, and HE-AAC v2.
Vorbis and ADPCM do not appear in the Zvuk tests or these fixture ladders.
`VariantInput` keys accept only AAC-LC, HE-AAC, HE-AAC v2, and FLAC.

## Ladders and truth PCM

The packaged control ladder has three variants.
Those variants are FLAC, AAC-LC with declared delay, and AAC-LC with undeclared delay.
The real-encoder ladder has four variants.
Those variants are FLAC, AAC-LC 64k, AAC-LC 256k, and HE-AAC 64k.

`hls_alignment_truth_indexed_click_track` holds the source PCM for both ladders.
Each beat has a distinct pitch. The declared AAC-LC delay is 2112 frames.
The undeclared delay is 1536 frames. Profile fallback shifts it by 576 frames.

## Measurement and rows

Each row runs linear FFT stereo cross-correlation on the whole capture.
The same measure runs on windows before, across, and after each event.
The frame limit is `ALIGNMENT_FRAMES = 1`.
Each render block must report the same content position on both decks.
Rows cover every unordered pair on each ladder.
Each pair runs on Symphonia, Apple, and Android decoders.

Scenarios are Start, Seek, Switch, Auto on a throttled network, and +8% Tempo.

## Acceptance

CI must generate the fixture catalog and run all nine pairs for each backend.
Android runs these cases on the real clock in the Flash build.
Each deck must stay synchronized. Seek and tempo windows use the consumed command frame.
In Auto, deck B must switch to FLAC and then to a lower rate.
The test requires a throttled media transfer, its throughput sample, a lower bandwidth
estimate, and both transitions in the consumed PCM.
