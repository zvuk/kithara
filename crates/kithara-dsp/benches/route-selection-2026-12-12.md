# Route-selection timings, 2026-12-12

Evidence note for the `kernels` bench route-list rows. No route cell is changed here. Task 3.2 stays open.

## Routed kernel timings (three CI passes)

Measured source pin in every log: `1d840a4cd6281102fa619c5bffd764cb5787c2ac`.
Current HEAD: `a3d04db60335a00d0d985be901d918b70a797e87`.
`crates/kithara-dsp` is byte-identical between the pin, pipeline revision `7b24d3506195b95ac0e0ddb5944ce32602033ae4`, and HEAD.
The full trees differ: `1d840a4cd..a3d04db60` is 155 files, including 5 under `crates/kithara-bufpool`, a direct dependency of `kithara-dsp`.
These timings measure the historical tree `1d840a4cd6281102fa619c5bffd764cb5787c2ac` only.

### Provenance

- pass 1 linux: `194c012faf2f200498bd6afddefe3c779d62e09904fc156a1af55890fa3e57b3` (96025 bytes)
- pass 1 mac: `03685ab2ea04108a48594fd6a050238bff23aee78b8554affe9088e8009fdf78` (99972 bytes)
- pass 2 linux: `a31a2273ab220bf4fe79c5886fdca8ba20bfd8fe2bafaa08200583036718ac40` (96220 bytes)
- pass 2 mac: `92033bfe81fe41d01ac1a31f7aa6d3a1a6c8a76aae2f40533ef699122e906c9a` (99972 bytes)
- pass 3 linux: `0d54038fab715be19dd2ecd4d5122bc47a7bc223c0d078c650a46838fa478e64` (96025 bytes)
- pass 3 mac: `bda47d866337c211a801a24f154dcbb2280c05d5fd06abb9c8ce34dbcf74a93b` (99972 bytes)
- sha256 of the six files concatenated in that order: `51152596cdc02239f1711f3d52c575578b6f32fffce74a2fef01d2c55b29ed07`
- Mac pass 1: GitLab `deep:bench-macos` job `11507191`. The artifact revision is the source pin.
- Mac pass 2: GitLab `deep:bench-macos` job `11508195`. The artifact revision is `7b24d3506195b95ac0e0ddb5944ce32602033ae4`. The bench log fetches and measures `1d840a4cd6281102fa619c5bffd764cb5787c2ac`.
- Mac pass 3: GitLab `deep:bench-macos` job `11508433`. The artifact revision is `7b24d3506195b95ac0e0ddb5944ce32602033ae4`. The bench log fetches and measures `1d840a4cd6281102fa619c5bffd764cb5787c2ac`.
- Pass 1 Mac trace checks out `1d840a4c` as detached HEAD (ref `develop`) before the harness fetches the full pin. That short SHA is the pin.
- Linux bench logs contain no GitHub run id and no GitLab job id. Hosts are pass 1 `d5d93165ec51`, pass 2 `4fd8ca473b86`, pass 3 `fcc634faed07` (`os=linux arch=x86_64`).
- Mac host is `tresor.disrupt.zvq.me` (`os=macos arch=aarch64`) on all three passes.

CI producer metadata, read back when publishing this note:

| Pass | Linux run / job | macOS job |
| --- | --- | --- |
| 1 | [48952873355 / 150567705533](https://github.com/gerasim13/kithara/actions/runs/48952873355/job/150567705533) | [11507191](https://gitlab.zvq.me/disrupt/kithara/-/jobs/11507191) |
| 2 | [48967223135 / 150610888577](https://github.com/gerasim13/kithara/actions/runs/48967223135/job/150610888577) | [11508195](https://gitlab.zvq.me/disrupt/kithara/-/jobs/11508195) |
| 3 | [48978031796 / 150645054166](https://github.com/gerasim13/kithara/actions/runs/48978031796/job/150645054166) | [11508433](https://gitlab.zvq.me/disrupt/kithara/-/jobs/11508433) |

All six jobs report success. The Linux run heads equal the measured pin; macOS
passes 2 and 3 have the pipeline revision recorded above. Execution and timings
come from the retained raw logs, rather than those job conclusions alone.

Harness line in each log: `cargo bench --locked -p kithara-dsp --bench kernels` with `--features routes,spectrum`, then Criterion `--sample-size 20 --save-baseline head`. Toolchain path in the logs is Rust 1.100.0.

### Extraction

Extraction, applied to the timed table (lines matching `name <ns> ns <elements> UNCOMPARED`):

- A row is routed when its case id contains a route-list form token `entry`, `simd`, `scalar`, or `platform`, including the `route_` prefix (`route_entry`, `route_simd`, `route_scalar`, `route_platform`), and the group is built from `routes()` or the token itself carries the `route_` prefix.
- Bare-form groups: autocorrelation, biquad, crossover_df1_svf, curve_cubic, curve_hold, curve_linear, div, layout_routes, mul_add, ramp, ratio_ramp, routes/svf, routes/window, spectrum, vector.
- `crossfade_linear_entry` and `crossfade_linear_simd` are routed in full. The unsuffixed `crossfade_linear` group and `crossfade_previous_audio` are outside the route list.
- Local baselines that reuse the word `scalar` without `routes()` are excluded: `multiply_squared_in_place/scalar_128`, `multiply_squared_in_place/scalar_512`, `narrow_f64/scalar_128`, `narrow_f64/scalar_512`, `svf_fixed/2ch_highpass_scalar_128`, `svf_fixed/2ch_highpass_scalar_512`, `svf_fixed/2ch_lowpass_scalar_128`, `svf_fixed/2ch_lowpass_scalar_512`.
- Rows with no route-form token are excluded (214 ids, the same set on both hosts). Largest excluded groups: layout 54, crossfade_linear 23, crossfade_previous_audio 23, crossover_df1_svf 12, downmix 12, interp 12, last_loud 12, source_frames 10.

Counts:

- Linux timed = listed = 527 on each pass; the three pass id sets are equal. Routed 305. Excluded 222.
- Mac timed = listed = 570 on each pass; the three pass id sets are equal. Routed 348. Excluded 222.
- Union of routed ids: 351. On both hosts: 302. Linux only: 3 (`spectrum/route_simd_1024`, `spectrum/route_simd_3072`, `spectrum/route_simd_4096`). Mac only: 46 (platform rows the Linux route list does not build).
- Every timed status is `UNCOMPARED`.
- Features on the compile line: `routes,spectrum`. Bench target: `kernels`. Criterion arguments include `--sample-size 20`.
- `crossover_df1_svf` then sets its own sample size in the measured bench source: 100 samples and 20 s when the case is 3-band and 512 frames, otherwise 20 samples and 5 s. The log does not print the effective sample size per row.

### Noise rule

Noise rule, applied to the three published Time values (one per pass). Those logs do not carry a within-run minimum or maximum. For one Mac pass-1 row, `ratio_ramp/scalar_128` prints 20.39 ns; the Criterion slope point estimate in that pass's `estimates.json` is 20.387 ns and the within-run median is 20.232 ns. `m` below is the median of the three published times, not that within-run median.

- `m` = median of the three published times.
- `N` = (max − min) / (2m) across those three times.
- For scalar versus simd, `S` = m(scalar) / m(simd) and `N` = max(N_scalar, N_simd). Scalar is faster when `S*(1+2N) < 1`. Simd is faster when `S*(1-2N) > 1`. Otherwise the pair is inside noise.
- Platform uses the same two inequalities: `S` = m(platform) / m(simd) for platform versus simd, and `S` = m(scalar) / m(platform) for scalar versus platform.
- The entry range is the closed interval [min, max] of the entry's three published times. It overlaps the selected route when that interval overlaps the selected form's [min, max].
- Linux passes ran on three hosts, so Linux `N` includes cross-host spread. Mac passes ran on one host.
- A case matches the declared cell when the declared form is strictly faster than every other measured non-entry form under those inequalities and the entry interval overlaps the declared form. Inside noise is not a match. A faster alternative, or an entry interval that misses the declared form, is adverse. Entry only means the host measured the declared form and no other non-entry form, the entry interval overlaps, and the row is not a speed ranking. Task 3.2 stays open: this note does not change a cell.

### Limitations

- The table is the `kernels` bench route-list rows. Vector fade, reverb, chorus, and delay benches were not in this run.
- The 12 `df1_*` rows in `crossover_df1_svf` are a separate biquad baseline, not a `routes()` form.
- Layout and SVF stay unresolved or adverse where the cases disagree. A matching row covers only the sizes that were timed.
- Entry overlap describes timing agreement only; it does not establish numerical parity. Task 3.2 is not complete.

### Readings

Declared cells are the `targets: [apple, x86, other]` row in `crates/kithara-dsp/src/backend/route/table.rs` at the measured pin (DSP sources match HEAD). A reading is the noise rule on the measured rows. It does not close task 3.2.

- `ratio_ramp` mac declared `scalar`: matches (2 match, 0 inside noise, 0 adverse, 0 entry-only, 0 selected absent, 2 cases).
- `ratio_ramp` linux declared `simd`: matches (2 match, 0 inside noise, 0 adverse, 0 entry-only, 0 selected absent, 2 cases).
- `crossover` mac declared `simd`: unresolved (8 match, 4 inside noise, 0 adverse, 0 entry-only, 0 selected absent, 12 cases).
- `crossover` linux declared `scalar`: unresolved (9 match, 3 inside noise, 0 adverse, 0 entry-only, 0 selected absent, 12 cases).
- `layout_interleave` mac declared `platform`: adverse (1 match, 2 inside noise, 3 adverse, 0 entry-only, 0 selected absent, 6 cases).
- `layout_interleave` linux declared `scalar`: adverse (3 match, 1 inside noise, 2 adverse, 0 entry-only, 0 selected absent, 6 cases).
- `layout_deinterleave_major` mac declared `platform`: adverse (1 match, 3 inside noise, 2 adverse, 0 entry-only, 0 selected absent, 6 cases).
- `layout_deinterleave_major` linux declared `scalar`: adverse (3 match, 2 inside noise, 1 adverse, 0 entry-only, 0 selected absent, 6 cases).
- `layout_deinterleave` mac declared `platform`: unresolved (0 match, 2 inside noise, 0 adverse, 0 entry-only, 0 selected absent, 2 cases).
- `layout_deinterleave` linux declared `scalar`: unresolved (0 match, 2 inside noise, 0 adverse, 0 entry-only, 0 selected absent, 2 cases).
- `layout_downmix` mac declared `simd`: adverse (3 match, 1 inside noise, 2 adverse, 0 entry-only, 0 selected absent, 6 cases).
- `layout_downmix` linux declared `simd`: adverse (2 match, 2 inside noise, 2 adverse, 0 entry-only, 0 selected absent, 6 cases).
- `svf_fixed` mac declared `scalar`: matches (4 match, 0 inside noise, 0 adverse, 0 entry-only, 0 selected absent, 4 cases).
- `svf_fixed` linux declared `simd`: adverse (0 match, 0 inside noise, 4 adverse, 0 entry-only, 0 selected absent, 4 cases).
- `svf_process` mac declared `scalar`: unresolved (3 match, 1 inside noise, 0 adverse, 0 entry-only, 0 selected absent, 4 cases).
- `svf_process` linux declared `simd`: adverse (0 match, 0 inside noise, 4 adverse, 0 entry-only, 0 selected absent, 4 cases).
- `svf_gains` mac declared `platform`: matches (2 match, 0 inside noise, 0 adverse, 0 entry-only, 0 selected absent, 2 cases).
- `svf_gains` linux declared `simd`: entry-only (0 match, 0 inside noise, 0 adverse, 2 entry-only, 0 selected absent, 2 cases).

Ratio and crossover, layout, and SVF case numbers follow. Other kernels are in the status table. Every routed row, including adverse rows, is in the timing table.

### ratio_ramp

Declared targets `[apple, x86, other]` = `Scalar, Simd, Simd`.

**mac** declared `scalar`, reading `matches`, 2 cases.

- `*_128`; scalar/simd S=0.6687 N=0.2369 S*(1+2N)=0.9856 S*(1-2N)=0.3519 scalar faster; entry overlap
  scalar m=20.39 N=0.2369 [18.81,28.47]; simd m=30.49 N=0.0180 [30.31,31.41]; entry m=20.48 N=0.1135 [18.79,23.44]
  per-pass scalar/simd 0.6687 0.6206 0.9064
- `*_512`; scalar/simd S=0.6594 N=0.0171 S*(1+2N)=0.6820 S*(1-2N)=0.6368 scalar faster; entry overlap
  scalar m=80.22 N=0.0123 [78.91,80.89]; simd m=121.65 N=0.0171 [120.05,124.22]; entry m=81.31 N=0.0264 [79.28,83.58]
  per-pass scalar/simd 0.6458 0.6573 0.6649

**linux** declared `simd`, reading `matches`, 2 cases.

- `*_128`; scalar/simd S=6.1248 N=0.1037 S*(1+2N)=7.3951 S*(1-2N)=4.8545 simd faster; entry overlap
  scalar m=71.17 N=0.0394 [70.69,76.30]; simd m=11.62 N=0.1037 [11.50,13.91]; entry m=11.61 N=0.0935 [11.58,13.75]
  per-pass scalar/simd 5.4853 6.1470 6.1248
- `*_512`; scalar/simd S=6.1710 N=0.1239 S*(1+2N)=7.7006 S*(1-2N)=4.6413 simd faster; entry overlap
  scalar m=284.05 N=0.0749 [281.76,324.30]; simd m=46.03 N=0.1239 [45.72,57.13]; entry m=45.96 N=0.0564 [45.75,50.93]
  per-pass scalar/simd 5.6765 6.1627 6.1710

### Crossover, layout, and SVF

For crossover, every separating case favors the declared form and every entry
interval overlaps it. Silence cases remain inside noise on four Apple cases
and three Linux cases; no crossover case reverses the declared choice. For
example, `3band_128` has scalar/simd median ratio 2.6988 on Apple and 0.2491
on Linux. This supports retaining the existing cells, without claiming a
strict winner for silence.

Layout has cases favoring different forms on each host. Linux SVF route rows
favor scalar while entry still follows the declared Simd cell. Apple SVF
process lowpass at 128 frames remains inside noise. These observations are
retained in the status and timing tables below; they do not justify changing
these cells under the accepted scope. A paired run with another selected SVF
cell remains outside this cohort.

### Status of every measured kernel

| kernel | host | declared | cases | match | inside noise | adverse | entry only | selected absent |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| ratio_ramp | mac | scalar | 2 | 2 | 0 | 0 | 0 | 0 |
| ratio_ramp | linux | simd | 2 | 2 | 0 | 0 | 0 | 0 |
| crossover | mac | simd | 12 | 8 | 4 | 0 | 0 | 0 |
| crossover | linux | scalar | 12 | 9 | 3 | 0 | 0 | 0 |
| layout_interleave | mac | platform | 6 | 1 | 2 | 3 | 0 | 0 |
| layout_interleave | linux | scalar | 6 | 3 | 1 | 2 | 0 | 0 |
| layout_deinterleave_major | mac | platform | 6 | 1 | 3 | 2 | 0 | 0 |
| layout_deinterleave_major | linux | scalar | 6 | 3 | 2 | 1 | 0 | 0 |
| layout_deinterleave | mac | platform | 2 | 0 | 2 | 0 | 0 | 0 |
| layout_deinterleave | linux | scalar | 2 | 0 | 2 | 0 | 0 | 0 |
| layout_downmix | mac | simd | 6 | 3 | 1 | 2 | 0 | 0 |
| layout_downmix | linux | simd | 6 | 2 | 2 | 2 | 0 | 0 |
| svf_fixed | mac | scalar | 4 | 4 | 0 | 0 | 0 | 0 |
| svf_fixed | linux | simd | 4 | 0 | 0 | 4 | 0 | 0 |
| svf_process | mac | scalar | 4 | 3 | 1 | 0 | 0 | 0 |
| svf_process | linux | simd | 4 | 0 | 0 | 4 | 0 | 0 |
| svf_gains | mac | platform | 2 | 2 | 0 | 0 | 0 | 0 |
| svf_gains | linux | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| parameter_hold | mac | simd | 3 | 1 | 2 | 0 | 0 | 0 |
| parameter_hold | linux | simd | 3 | 0 | 3 | 0 | 0 | 0 |
| parameter_linear | mac | simd | 3 | 1 | 2 | 0 | 0 | 0 |
| parameter_linear | linux | simd | 3 | 0 | 3 | 0 | 0 | 0 |
| parameter_cubic | mac | simd | 3 | 3 | 0 | 0 | 0 | 0 |
| parameter_cubic | linux | simd | 3 | 1 | 2 | 0 | 0 | 0 |
| ramp | mac | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| ramp | linux | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| div | mac | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| div | linux | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| mul_add | mac | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| mul_add | linux | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| crossfade_linear | mac | simd | 23 | 0 | 0 | 9 | 14 | 0 |
| crossfade_linear | linux | simd | 23 | 0 | 0 | 0 | 23 | 0 |
| last_loud | mac | simd | 6 | 0 | 0 | 3 | 3 | 0 |
| last_loud | linux | simd | 6 | 0 | 0 | 3 | 3 | 0 |
| narrow_f64 | mac | platform | 2 | 1 | 0 | 1 | 0 | 0 |
| narrow_f64 | linux | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| multiply_squared_in_place | mac | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| multiply_squared_in_place | linux | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| sum_squares | mac | platform | 6 | 6 | 0 | 0 | 0 | 0 |
| sum_squares | linux | simd | 6 | 0 | 0 | 0 | 6 | 0 |
| multiply | mac | platform | 3 | 3 | 0 | 0 | 0 | 0 |
| multiply | linux | simd | 3 | 0 | 0 | 0 | 3 | 0 |
| fft_dft | mac | platform | 3 | 0 | 0 | 0 | 3 | 0 |
| fft_dft | linux | simd | 3 | 0 | 0 | 0 | 3 | 0 |
| correlate | mac | platform | 6 | 5 | 1 | 0 | 0 | 0 |
| correlate | linux | simd | 6 | 0 | 0 | 0 | 6 | 0 |
| prediction_difference | mac | simd | 6 | 0 | 0 | 0 | 6 | 0 |
| prediction_difference | linux | simd | 6 | 0 | 0 | 0 | 6 | 0 |
| biquad_cascade | mac | platform | 1 | 1 | 0 | 0 | 0 | 0 |
| biquad_cascade | linux | simd | 1 | 0 | 0 | 0 | 1 | 0 |
| cascade_process | mac | simd | 1 | 0 | 0 | 0 | 1 | 0 |
| cascade_process | linux | simd | 1 | 0 | 0 | 0 | 1 | 0 |
| all_finite | mac | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| all_finite | linux | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| first_quiet | mac | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| first_quiet | linux | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| sanitize | mac | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| sanitize | linux | simd | 2 | 0 | 0 | 0 | 2 | 0 |
| interpolate | mac | platform | 3 | 0 | 3 | 0 | 0 | 0 |
| interpolate | linux | scalar | 3 | 0 | 0 | 0 | 3 | 0 |

### Timing table

351 routed rows. Times are the published nanosecond figures, pass 1 / pass 2 / pass 3. `—` means that host's route list did not build the row. The id drops the `/case/case_` segment of the Criterion id.

| row | linux ns p1/p2/p3 | mac ns p1/p2/p3 |
| --- | --- | --- |
| `ratio_ramp/entry_128` | 13.75/11.61/11.58 | 20.48/18.79/23.44 |
| `ratio_ramp/entry_512` | 50.93/45.75/45.96 | 83.58/79.28/81.31 |
| `ratio_ramp/scalar_128` | 76.30/70.69/71.17 | 20.39/18.81/28.47 |
| `ratio_ramp/scalar_512` | 324.30/281.76/284.05 | 80.22/78.91/80.89 |
| `ratio_ramp/simd_128` | 13.91/11.50/11.62 | 30.49/30.31/31.41 |
| `ratio_ramp/simd_512` | 57.13/45.72/46.03 | 124.22/120.05/121.65 |
| `crossover_df1_svf/entry_10band_128` | 32999.81/31983.31/30967.88 | 25844.45/21057.57/20810.98 |
| `crossover_df1_svf/entry_10band_512` | 133217.52/123792.81/122827.94 | 111748.15/85777.52/85060.22 |
| `crossover_df1_svf/entry_3band_128` | 4245.18/4043.19/4070.08 | 3039.82/2813.31/2811.64 |
| `crossover_df1_svf/entry_3band_512` | 16906.99/16063.47/16349.85 | 11596.33/11533.44/11558.24 |
| `crossover_df1_svf/entry_quiet_noise_10band_128` | 33082.20/28950.46/28984.27 | 36093.66/30184.96/29888.60 |
| `crossover_df1_svf/entry_quiet_noise_10band_512` | 125606.65/114026.36/114183.28 | 171275.02/126854.61/121637.39 |
| `crossover_df1_svf/entry_quiet_noise_3band_128` | 4073.64/3454.63/3397.53 | 4337.96/4252.56/4280.88 |
| `crossover_df1_svf/entry_quiet_noise_3band_512` | 15694.88/13443.12/13361.19 | 17888.92/17446.40/17374.31 |
| `crossover_df1_svf/entry_silence_10band_128` | 5022.17/3678.94/3670.08 | 4673.77/4649.75/4613.59 |
| `crossover_df1_svf/entry_silence_10band_512` | 14030.67/11284.81/11195.60 | 15116.88/14994.11/15123.12 |
| `crossover_df1_svf/entry_silence_3band_128` | 625.16/606.17/627.71 | 840.43/806.99/815.72 |
| `crossover_df1_svf/entry_silence_3band_512` | 2297.61/2046.87/2109.74 | 3034.42/2892.10/2908.61 |
| `crossover_df1_svf/scalar_10band_128` | 33094.42/32020.16/31011.99 | 52395.46/52225.40/50663.68 |
| `crossover_df1_svf/scalar_10band_512` | 130003.03/123767.47/122875.16 | 229615.40/211812.26/211837.44 |
| `crossover_df1_svf/scalar_3band_128` | 4355.42/4018.87/4071.97 | 7915.31/7532.82/7494.62 |
| `crossover_df1_svf/scalar_3band_512` | 17202.18/16053.17/16053.56 | 30917.09/30839.81/30670.29 |
| `crossover_df1_svf/scalar_quiet_noise_10band_128` | 33681.16/29087.36/29239.47 | 52536.01/53641.05/53398.25 |
| `crossover_df1_svf/scalar_quiet_noise_10band_512` | 140701.07/115725.71/116582.66 | 238610.18/217833.78/216461.75 |
| `crossover_df1_svf/scalar_quiet_noise_3band_128` | 4168.86/3405.59/3409.79 | 7848.04/7306.29/7757.55 |
| `crossover_df1_svf/scalar_quiet_noise_3band_512` | 15622.02/13441.15/13364.46 | 32142.97/31301.26/31416.49 |
| `crossover_df1_svf/scalar_silence_10band_128` | 4502.98/3747.78/3652.02 | 4606.07/4571.02/4557.07 |
| `crossover_df1_svf/scalar_silence_10band_512` | 13317.22/11363.44/11031.72 | 15008.77/15026.57/14914.62 |
| `crossover_df1_svf/scalar_silence_3band_128` | 655.47/609.84/622.35 | 905.63/793.25/808.06 |
| `crossover_df1_svf/scalar_silence_3band_512` | 2263.33/2136.17/2065.02 | 2921.02/2851.69/2867.30 |
| `crossover_df1_svf/simd_10band_128` | 146363.77/134114.56/132470.39 | 25938.94/21067.88/21194.24 |
| `crossover_df1_svf/simd_10band_512` | 627800.66/534539.37/537523.49 | 111373.25/85042.19/86190.91 |
| `crossover_df1_svf/simd_3band_128` | 19090.80/16211.12/16348.15 | 3357.90/2789.72/2791.19 |
| `crossover_df1_svf/simd_3band_512` | 72949.01/64572.06/65254.04 | 11527.01/11510.49/11583.88 |
| `crossover_df1_svf/simd_quiet_noise_10band_128` | 224029.14/144576.96/142635.51 | 36901.99/29998.65/30033.76 |
| `crossover_df1_svf/simd_quiet_noise_10band_512` | 807583.42/572792.13/575037.00 | 167148.30/121490.21/121380.05 |
| `crossover_df1_svf/simd_quiet_noise_3band_128` | 18526.90/16906.29/16967.41 | 4408.64/4251.53/4298.41 |
| `crossover_df1_svf/simd_quiet_noise_3band_512` | 74102.70/68177.85/66669.85 | 17573.88/17381.74/17360.81 |
| `crossover_df1_svf/simd_silence_10band_128` | 5681.86/4819.64/4823.94 | 4801.63/4577.23/4627.74 |
| `crossover_df1_svf/simd_silence_10band_512` | 16276.17/12492.43/12013.63 | 15148.16/15053.97/15366.61 |
| `crossover_df1_svf/simd_silence_3band_128` | 1225.95/738.05/781.27 | 902.38/815.52/821.47 |
| `crossover_df1_svf/simd_silence_3band_512` | 2356.78/2218.93/2265.72 | 2894.29/2906.16/2916.50 |
| `layout_routes/deinterleave_entry_2ch_1024` | 100.16/75.60/78.88 | 90.25/83.06/85.27 |
| `layout_routes/deinterleave_entry_2ch_64` | 12.14/9.73/10.46 | 17.42/16.78/16.74 |
| `layout_routes/deinterleave_platform_2ch_1024` | — | 90.55/81.92/87.11 |
| `layout_routes/deinterleave_platform_2ch_64` | — | 17.39/17.07/17.05 |
| `layout_routes/deinterleave_scalar_2ch_1024` | 96.93/75.56/79.25 | 113.79/104.16/105.97 |
| `layout_routes/deinterleave_scalar_2ch_64` | 12.34/9.65/10.34 | 17.75/16.73/17.04 |
| `layout_routes/deinterleave_simd_2ch_1024` | 63.76/43.90/46.29 | 91.01/86.31/89.86 |
| `layout_routes/deinterleave_simd_2ch_64` | 7.88/7.55/8.84 | 15.38/15.24/17.07 |
| `layout_routes/downmix_entry_12ch_1024` | 1983.40/1785.53/1991.76 | 2142.07/2049.04/2156.05 |
| `layout_routes/downmix_entry_12ch_64` | 148.31/122.30/124.98 | 140.48/138.65/138.08 |
| `layout_routes/downmix_entry_2ch_1024` | 38.34/39.20/32.05 | 85.33/84.14/83.47 |
| `layout_routes/downmix_entry_2ch_64` | 9.21/5.72/6.53 | 8.78/8.41/8.69 |
| `layout_routes/downmix_entry_6ch_1024` | 1362.88/1242.16/1339.06 | 1224.09/1201.64/1185.89 |
| `layout_routes/downmix_entry_6ch_64` | 110.87/88.92/112.68 | 83.18/82.76/83.07 |
| `layout_routes/downmix_platform_12ch_1024` | — | 1512.80/1490.08/1578.02 |
| `layout_routes/downmix_platform_12ch_64` | — | 95.71/93.36/93.35 |
| `layout_routes/downmix_platform_2ch_1024` | — | 274.05/270.59/270.00 |
| `layout_routes/downmix_platform_2ch_64` | — | 19.15/19.29/19.24 |
| `layout_routes/downmix_platform_6ch_1024` | — | 1310.12/1297.07/1308.22 |
| `layout_routes/downmix_platform_6ch_64` | — | 89.99/87.14/87.34 |
| `layout_routes/downmix_scalar_12ch_1024` | 1668.23/1166.68/1202.24 | 1571.31/1489.35/1544.30 |
| `layout_routes/downmix_scalar_12ch_64` | 84.84/80.75/92.54 | 95.67/93.86/93.41 |
| `layout_routes/downmix_scalar_2ch_1024` | 615.04/586.00/708.07 | 795.40/781.32/780.05 |
| `layout_routes/downmix_scalar_2ch_64` | 60.09/43.67/45.57 | 54.93/54.93/55.45 |
| `layout_routes/downmix_scalar_6ch_1024` | 1232.41/973.72/1233.37 | 1330.89/1306.50/1310.32 |
| `layout_routes/downmix_scalar_6ch_64` | 129.16/73.23/72.95 | 90.93/86.86/86.67 |
| `layout_routes/downmix_simd_12ch_1024` | 2324.84/1784.44/1982.48 | 2175.40/2086.09/2125.39 |
| `layout_routes/downmix_simd_12ch_64` | 145.09/129.93/126.08 | 140.67/139.28/139.66 |
| `layout_routes/downmix_simd_2ch_1024` | 38.23/38.90/33.41 | 84.08/83.41/83.39 |
| `layout_routes/downmix_simd_2ch_64` | 7.47/6.47/6.55 | 8.75/8.53/8.44 |
| `layout_routes/downmix_simd_6ch_1024` | 1530.44/1276.39/1351.98 | 1224.14/1161.84/1186.29 |
| `layout_routes/downmix_simd_6ch_64` | 115.81/87.76/89.69 | 84.48/83.31/82.26 |
| `layout_routes/interleave_entry_12ch_1024` | 2488.56/2241.07/2489.65 | 1851.85/1653.50/1665.73 |
| `layout_routes/interleave_entry_12ch_64` | 130.71/124.56/171.44 | 110.89/109.81/110.10 |
| `layout_routes/interleave_entry_2ch_1024` | 141.05/127.98/122.25 | 80.72/78.47/79.11 |
| `layout_routes/interleave_entry_2ch_64` | 11.55/11.12/10.46 | 15.74/15.69/15.50 |
| `layout_routes/interleave_entry_6ch_1024` | 933.11/709.80/784.55 | 842.02/835.33/849.05 |
| `layout_routes/interleave_entry_6ch_64` | 83.13/62.83/62.87 | 57.02/56.62/56.88 |
| `layout_routes/interleave_platform_12ch_1024` | — | 1741.54/1649.89/1680.03 |
| `layout_routes/interleave_platform_12ch_64` | — | 106.48/107.14/106.48 |
| `layout_routes/interleave_platform_2ch_1024` | — | 80.32/78.21/78.35 |
| `layout_routes/interleave_platform_2ch_64` | — | 16.15/16.01/16.37 |
| `layout_routes/interleave_platform_6ch_1024` | — | 843.58/833.42/870.34 |
| `layout_routes/interleave_platform_6ch_64` | — | 56.36/56.23/56.22 |
| `layout_routes/interleave_scalar_12ch_1024` | 2482.22/2249.41/2312.51 | 1830.37/1650.61/1673.31 |
| `layout_routes/interleave_scalar_12ch_64` | 127.35/123.55/125.02 | 107.60/106.25/106.95 |
| `layout_routes/interleave_scalar_2ch_1024` | 143.17/122.75/121.37 | 107.39/104.06/104.04 |
| `layout_routes/interleave_scalar_2ch_64` | 10.82/10.17/10.73 | 13.56/13.73/13.80 |
| `layout_routes/interleave_scalar_6ch_1024` | 843.20/712.34/843.48 | 838.58/830.49/846.45 |
| `layout_routes/interleave_scalar_6ch_64` | 91.65/61.69/62.36 | 56.55/56.21/56.02 |
| `layout_routes/interleave_simd_12ch_1024` | 2678.64/2297.99/2445.37 | 2799.19/2522.14/2562.84 |
| `layout_routes/interleave_simd_12ch_64` | 216.67/178.15/205.73 | 184.94/183.31/183.52 |
| `layout_routes/interleave_simd_2ch_1024` | 56.09/39.44/39.93 | 142.76/140.42/139.71 |
| `layout_routes/interleave_simd_2ch_64` | 7.05/6.29/6.62 | 11.33/11.22/11.30 |
| `layout_routes/interleave_simd_6ch_1024` | 3599.25/2597.56/3188.17 | 3108.63/3181.65/3296.10 |
| `layout_routes/interleave_simd_6ch_64` | 312.05/174.20/179.73 | 209.43/209.93/210.22 |
| `layout_routes/split_entry_12ch_1024` | 2801.12/2327.35/2469.49 | 1341.27/1447.71/1472.17 |
| `layout_routes/split_entry_12ch_64` | 202.30/133.20/159.45 | 97.01/95.46/95.45 |
| `layout_routes/split_entry_2ch_1024` | 90.28/77.13/89.10 | 88.37/86.62/86.46 |
| `layout_routes/split_entry_2ch_64` | 13.59/11.94/11.04 | 15.90/16.04/15.72 |
| `layout_routes/split_entry_6ch_1024` | 999.22/719.88/781.86 | 696.17/663.53/708.13 |
| `layout_routes/split_entry_6ch_64` | 71.16/65.07/66.04 | 50.69/49.65/49.77 |
| `layout_routes/split_platform_12ch_1024` | — | 1347.54/1464.67/1465.25 |
| `layout_routes/split_platform_12ch_64` | — | 95.01/95.02/95.01 |
| `layout_routes/split_platform_2ch_1024` | — | 88.37/86.53/87.61 |
| `layout_routes/split_platform_2ch_64` | — | 16.16/16.78/16.90 |
| `layout_routes/split_platform_6ch_1024` | — | 690.31/649.52/681.93 |
| `layout_routes/split_platform_6ch_64` | — | 49.59/49.99/49.68 |
| `layout_routes/split_scalar_12ch_1024` | 2778.53/2326.27/2482.90 | 1326.80/1496.96/1409.07 |
| `layout_routes/split_scalar_12ch_64` | 138.11/131.92/164.52 | 96.96/95.79/96.39 |
| `layout_routes/split_scalar_2ch_1024` | 89.32/76.69/81.95 | 110.89/106.26/105.78 |
| `layout_routes/split_scalar_2ch_64` | 13.33/10.92/11.40 | 18.95/18.79/18.68 |
| `layout_routes/split_scalar_6ch_1024` | 886.84/711.19/773.92 | 686.05/656.35/696.59 |
| `layout_routes/split_scalar_6ch_64` | 70.46/64.91/65.20 | 50.92/49.95/50.14 |
| `layout_routes/split_simd_12ch_1024` | 3846.80/2847.27/3345.83 | 3465.43/3327.08/3362.08 |
| `layout_routes/split_simd_12ch_64` | 217.75/205.30/354.61 | 238.50/237.06/235.67 |
| `layout_routes/split_simd_2ch_1024` | 57.46/47.30/44.52 | 121.07/114.97/115.06 |
| `layout_routes/split_simd_2ch_64` | 10.25/8.42/9.05 | 11.59/11.39/11.38 |
| `layout_routes/split_simd_6ch_1024` | 2310.67/1912.75/2323.22 | 2298.87/2266.39/2309.73 |
| `layout_routes/split_simd_6ch_64` | 151.53/137.62/141.77 | 161.93/158.74/159.02 |
| `routes/svf/2ch_highpass_fixed_entry_128` | 2780.22/2294.01/2666.05 | 514.88/583.79/517.55 |
| `routes/svf/2ch_highpass_fixed_entry_512` | 10042.60/9093.68/11139.35 | 2073.69/2379.42/2136.90 |
| `routes/svf/2ch_highpass_fixed_scalar_128` | 731.37/596.40/638.27 | 515.55/566.17/515.98 |
| `routes/svf/2ch_highpass_fixed_scalar_512` | 2548.56/2382.28/2562.02 | 2223.18/2435.06/2091.63 |
| `routes/svf/2ch_highpass_fixed_simd_128` | 2472.90/2273.71/2543.10 | 841.39/814.09/835.13 |
| `routes/svf/2ch_highpass_fixed_simd_512` | 11172.53/9293.03/12049.07 | 3509.07/3433.75/3477.61 |
| `routes/svf/2ch_highpass_process_entry_128` | 3570.29/3203.56/3324.57 | 847.27/974.99/832.91 |
| `routes/svf/2ch_highpass_process_entry_512` | 13268.81/12509.71/15863.66 | 3273.07/3888.02/3353.18 |
| `routes/svf/2ch_highpass_process_scalar_128` | 1642.75/1490.94/1875.59 | 840.02/992.33/850.65 |
| `routes/svf/2ch_highpass_process_scalar_512` | 6398.81/5858.04/7492.02 | 3352.94/3877.85/3318.39 |
| `routes/svf/2ch_highpass_process_simd_128` | 3639.64/3174.99/3470.52 | 1165.71/1122.63/1160.61 |
| `routes/svf/2ch_highpass_process_simd_512` | 13515.18/12559.10/16017.23 | 4561.47/4528.08/4658.67 |
| `routes/svf/2ch_lowpass_fixed_entry_128` | 2511.65/2234.09/2311.31 | 534.31/532.52/535.83 |
| `routes/svf/2ch_lowpass_fixed_entry_512` | 10178.25/8955.07/10949.14 | 2203.91/2336.16/2183.68 |
| `routes/svf/2ch_lowpass_fixed_scalar_128` | 627.36/562.14/592.98 | 534.61/530.01/526.68 |
| `routes/svf/2ch_lowpass_fixed_scalar_512` | 2449.70/2246.60/2374.78 | 2175.81/2356.39/2173.20 |
| `routes/svf/2ch_lowpass_fixed_simd_128` | 2381.39/2339.14/2546.06 | 844.36/794.70/844.09 |
| `routes/svf/2ch_lowpass_fixed_simd_512` | 9635.33/8948.73/10256.32 | 3512.25/3472.14/3546.98 |
| `routes/svf/2ch_lowpass_process_entry_128` | 3453.72/3180.63/3656.73 | 854.39/971.49/812.66 |
| `routes/svf/2ch_lowpass_process_entry_512` | 13837.16/12708.43/13796.76 | 3182.29/3792.94/3239.20 |
| `routes/svf/2ch_lowpass_process_scalar_128` | 1555.54/1471.80/1473.02 | 1216.76/935.25/817.77 |
| `routes/svf/2ch_lowpass_process_scalar_512` | 6401.49/5929.01/7479.65 | 3267.31/3938.24/3271.35 |
| `routes/svf/2ch_lowpass_process_simd_128` | 3655.01/3132.21/3194.07 | 1144.92/1090.81/1146.22 |
| `routes/svf/2ch_lowpass_process_simd_512` | 13629.40/12496.48/15603.45 | 4536.93/4497.94/4502.08 |
| `routes/svf/gains_entry_128` | 941.07/854.44/942.59 | 228.50/209.82/217.16 |
| `routes/svf/gains_entry_512` | 3580.96/3326.12/4133.52 | 733.27/767.82/726.60 |
| `routes/svf/gains_platform_128` | — | 208.32/212.66/217.22 |
| `routes/svf/gains_platform_512` | — | 748.29/773.43/757.94 |
| `routes/svf/gains_simd_128` | 970.13/851.45/876.18 | 458.35/402.28/399.24 |
| `routes/svf/gains_simd_512` | 3597.64/3332.10/3923.54 | 1585.00/1558.71/1597.09 |
| `routes/window/all_finite_entry_128` | 2.93/2.57/2.70 | 4.64/4.49/4.60 |
| `routes/window/all_finite_entry_512` | 5.56/6.64/4.39 | 16.81/16.54/16.68 |
| `routes/window/all_finite_simd_128` | 5.16/2.58/2.72 | 4.73/4.55/4.62 |
| `routes/window/all_finite_simd_512` | 4.53/6.63/4.28 | 16.88/16.46/16.73 |
| `routes/window/first_quiet_entry_128` | 6.48/5.47/5.74 | 21.76/20.77/21.22 |
| `routes/window/first_quiet_entry_512` | 20.53/17.55/18.29 | 89.59/87.33/87.65 |
| `routes/window/first_quiet_simd_128` | 8.31/5.47/5.89 | 21.89/20.77/21.25 |
| `routes/window/first_quiet_simd_512` | 20.50/17.46/19.05 | 89.61/87.21/87.70 |
| `routes/window/sanitize_entry_128` | 55.16/24.34/28.74 | 27.42/23.36/22.30 |
| `routes/window/sanitize_entry_512` | 146.85/93.17/102.79 | 133.91/129.12/129.34 |
| `routes/window/sanitize_simd_128` | 63.42/24.19/27.85 | 25.60/23.25/21.86 |
| `routes/window/sanitize_simd_512` | 123.07/93.57/104.08 | 134.81/127.81/131.62 |
| `autocorrelation/correlate_entry_1024` | 2887.02/2270.53/2548.45 | 1126.27/1119.21/1109.50 |
| `autocorrelation/correlate_entry_128` | 197.66/155.57/158.04 | 81.08/79.65/80.39 |
| `autocorrelation/correlate_entry_256` | 497.78/505.83/372.89 | 231.24/228.97/227.58 |
| `autocorrelation/correlate_entry_4096` | 10711.59/9533.21/9790.90 | 4677.26/4682.38/4710.17 |
| `autocorrelation/correlate_entry_512` | 1153.17/1074.66/1081.44 | 527.72/523.71/522.07 |
| `autocorrelation/correlate_entry_64` | 7.03/5.72/6.00 | 7.01/6.81/7.28 |
| `autocorrelation/correlate_platform_1024` | — | 1119.37/1119.86/1106.56 |
| `autocorrelation/correlate_platform_128` | — | 80.23/79.34/81.03 |
| `autocorrelation/correlate_platform_256` | — | 231.00/228.36/232.21 |
| `autocorrelation/correlate_platform_4096` | — | 4741.88/4687.47/4621.96 |
| `autocorrelation/correlate_platform_512` | — | 527.13/525.13/530.62 |
| `autocorrelation/correlate_platform_64` | — | 7.28/6.64/8.12 |
| `autocorrelation/correlate_simd_1024` | 2627.05/2274.39/2519.33 | 4701.74/4645.90/4567.12 |
| `autocorrelation/correlate_simd_128` | 200.63/155.71/158.32 | 324.14/323.72/329.40 |
| `autocorrelation/correlate_simd_256` | 529.42/506.10/371.61 | 953.65/950.19/927.32 |
| `autocorrelation/correlate_simd_4096` | 10441.45/9536.01/9801.28 | 19621.32/19347.32/19206.10 |
| `autocorrelation/correlate_simd_512` | 1178.86/1068.54/1081.63 | 2187.45/2194.70/2170.44 |
| `autocorrelation/correlate_simd_64` | 8.05/5.50/6.05 | 6.89/6.62/6.74 |
| `biquad/cascade_process_entry` | 24104.52/21862.06/22196.59 | 34042.87/20019.66/20049.09 |
| `biquad/cascade_process_simd` | 23453.37/21807.10/22194.41 | 20982.08/20017.30/20001.72 |
| `biquad/route_2ch_2_entry` | 22743.45/21985.07/22042.60 | 24290.26/15010.73/17999.18 |
| `biquad/route_2ch_2_platform` | — | 14741.54/15038.00/14901.34 |
| `biquad/route_2ch_2_simd` | 23208.77/21764.08/21955.29 | 19906.75/19970.17/20083.30 |
| `crossfade_linear_entry/1ch_1024` | 324.75/192.14/186.77 | 186.47/178.30/173.53 |
| `crossfade_linear_entry/1ch_128` | 43.36/26.18/26.03 | 30.58/24.81/25.99 |
| `crossfade_linear_entry/1ch_256` | 70.13/48.84/47.58 | 49.45/47.86/44.15 |
| `crossfade_linear_entry/1ch_4096` | 1806.62/790.37/843.88 | 646.03/663.79/670.93 |
| `crossfade_linear_entry/1ch_512` | 177.31/94.80/97.11 | 94.52/92.15/107.18 |
| `crossfade_linear_entry/1ch_64` | 23.92/15.82/17.04 | 14.46/13.95/14.00 |
| `crossfade_linear_entry/2ch_1024` | 661.70/378.13/375.50 | 335.75/324.27/321.92 |
| `crossfade_linear_entry/2ch_127_tail` | 88.01/50.51/49.69 | 55.16/53.31/51.16 |
| `crossfade_linear_entry/2ch_128` | 90.52/49.43/50.06 | 52.19/47.51/43.88 |
| `crossfade_linear_entry/2ch_256` | 143.90/95.98/93.61 | 95.16/91.24/104.71 |
| `crossfade_linear_entry/2ch_4096` | 3958.05/1757.89/1759.09 | 1313.00/1289.93/1275.35 |
| `crossfade_linear_entry/2ch_4096_chunk128` | 2558.04/1826.63/1758.31 | 1313.20/1300.77/1336.22 |
| `crossfade_linear_entry/2ch_512` | 335.48/192.01/191.91 | 186.31/182.14/172.97 |
| `crossfade_linear_entry/2ch_64` | 37.25/26.36/30.12 | 29.57/24.69/25.94 |
| `crossfade_linear_entry/2ch_7` | 23.89/19.65/19.79 | 10.84/10.38/10.64 |
| `crossfade_linear_entry/2ch_7_identity` | 24.53/19.86/19.90 | 11.81/10.72/10.66 |
| `crossfade_linear_entry/6ch_1024` | 6281.96/4009.29/4172.45 | 1489.07/1472.24/1449.15 |
| `crossfade_linear_entry/6ch_127` | 651.75/510.48/524.19 | 207.10/204.97/203.09 |
| `crossfade_linear_entry/6ch_128` | 595.49/506.27/506.22 | 207.80/202.01/197.04 |
| `crossfade_linear_entry/6ch_256` | 1067.36/999.01/999.90 | 373.73/377.91/367.16 |
| `crossfade_linear_entry/6ch_4096` | 23040.62/16057.39/16495.64 | 5765.60/6308.86/5674.51 |
| `crossfade_linear_entry/6ch_512` | 2512.78/1965.75/1978.01 | 753.27/742.86/732.75 |
| `crossfade_linear_entry/6ch_64` | 309.58/260.74/304.55 | 107.18/100.74/100.29 |
| `crossfade_linear_simd/1ch_1024` | 362.47/196.82/210.84 | 170.69/172.71/169.50 |
| `crossfade_linear_simd/1ch_128` | 58.84/32.92/26.99 | 25.39/23.85/25.12 |
| `crossfade_linear_simd/1ch_256` | 98.15/50.11/51.00 | 43.86/44.77/41.79 |
| `crossfade_linear_simd/1ch_4096` | 1719.93/842.85/865.68 | 632.32/650.26/649.68 |
| `crossfade_linear_simd/1ch_512` | 186.47/102.83/100.71 | 86.37/87.16/102.26 |
| `crossfade_linear_simd/1ch_64` | 21.85/15.75/16.54 | 13.63/13.65/13.64 |
| `crossfade_linear_simd/2ch_1024` | 691.25/403.10/448.38 | 317.82/318.00/317.36 |
| `crossfade_linear_simd/2ch_127_tail` | 92.32/48.96/50.73 | 55.32/51.86/48.40 |
| `crossfade_linear_simd/2ch_128` | 132.99/54.32/51.98 | 43.21/44.10/44.00 |
| `crossfade_linear_simd/2ch_256` | 198.92/95.60/98.38 | 85.65/86.75/103.28 |
| `crossfade_linear_simd/2ch_4096` | 3419.85/1799.95/1899.63 | 1273.11/1401.43/1263.64 |
| `crossfade_linear_simd/2ch_4096_chunk128` | 3055.11/1803.88/1871.50 | 1326.72/1299.09/1284.87 |
| `crossfade_linear_simd/2ch_512` | 380.31/242.39/216.63 | 169.61/169.24/168.80 |
| `crossfade_linear_simd/2ch_64` | 41.67/26.47/27.85 | 26.17/23.91/25.35 |
| `crossfade_linear_simd/2ch_7` | 22.41/20.09/21.04 | 10.42/10.21/10.24 |
| `crossfade_linear_simd/2ch_7_identity` | 23.07/20.53/20.67 | 10.49/10.15/10.27 |
| `crossfade_linear_simd/6ch_1024` | 5144.05/4236.38/4102.34 | 1457.75/1450.55/1451.84 |
| `crossfade_linear_simd/6ch_127` | 612.17/509.69/520.47 | 201.15/201.68/199.84 |
| `crossfade_linear_simd/6ch_128` | 1164.46/511.51/522.29 | 192.28/194.23/194.21 |
| `crossfade_linear_simd/6ch_256` | 1829.98/1044.51/1006.50 | 362.66/370.92/366.87 |
| `crossfade_linear_simd/6ch_4096` | 21580.84/16551.07/16669.74 | 5672.80/5737.95/5665.88 |
| `crossfade_linear_simd/6ch_512` | 2900.49/3173.75/2383.63 | 720.08/731.49/730.01 |
| `crossfade_linear_simd/6ch_64` | 469.28/296.59/274.89 | 99.24/98.68/99.28 |
| `curve_cubic/entry_128` | 71.43/47.46/54.12 | 108.65/112.37/107.75 |
| `curve_cubic/entry_13` | 13.12/8.51/8.47 | 14.07/13.15/13.15 |
| `curve_cubic/entry_512` | 401.88/188.13/208.04 | 435.32/449.54/430.15 |
| `curve_cubic/scalar_128` | 212.74/175.49/176.93 | 181.59/181.48/181.46 |
| `curve_cubic/scalar_13` | 22.54/16.49/16.32 | 18.66/17.34/17.10 |
| `curve_cubic/scalar_512` | 830.47/683.52/688.74 | 721.57/711.49/705.23 |
| `curve_cubic/simd_128` | 92.49/47.60/51.90 | 109.27/110.14/106.90 |
| `curve_cubic/simd_13` | 10.85/7.89/8.09 | 13.43/13.07/12.84 |
| `curve_cubic/simd_512` | 377.88/186.62/201.46 | 429.51/450.22/419.57 |
| `curve_hold/entry_128` | 97.63/47.44/59.05 | 30.06/33.60/29.62 |
| `curve_hold/entry_13` | 11.97/6.46/7.34 | 4.36/3.95/3.82 |
| `curve_hold/entry_512` | 302.37/205.08/218.75 | 113.20/123.13/115.33 |
| `curve_hold/scalar_128` | 74.47/49.02/52.50 | 27.96/33.89/28.44 |
| `curve_hold/scalar_13` | 10.40/5.86/6.45 | 5.02/4.73/4.67 |
| `curve_hold/scalar_512` | 317.21/198.75/221.19 | 112.01/116.32/108.66 |
| `curve_hold/simd_128` | 80.97/47.44/54.63 | 28.14/33.86/27.55 |
| `curve_hold/simd_13` | 8.15/6.42/7.02 | 4.31/3.49/3.54 |
| `curve_hold/simd_512` | 334.96/234.64/203.47 | 113.87/119.54/108.48 |
| `curve_linear/entry_128` | 72.14/48.67/54.13 | 35.66/41.15/35.55 |
| `curve_linear/entry_13` | 8.69/7.15/7.97 | 5.82/4.84/5.20 |
| `curve_linear/entry_512` | 370.44/190.43/197.45 | 141.90/149.96/133.55 |
| `curve_linear/scalar_128` | 71.06/53.95/60.15 | 36.07/40.53/33.46 |
| `curve_linear/scalar_13` | 11.32/7.33/8.01 | 6.51/5.85/6.37 |
| `curve_linear/scalar_512` | 349.47/218.65/222.99 | 132.81/144.08/127.82 |
| `curve_linear/simd_128` | 67.85/47.15/56.44 | 33.56/38.87/32.11 |
| `curve_linear/simd_13` | 9.13/7.46/7.25 | 5.07/4.59/4.80 |
| `curve_linear/simd_512` | 310.53/183.81/197.63 | 130.33/144.32/126.21 |
| `div/entry_128` | 62.22/26.54/28.00 | 26.73/23.91/23.45 |
| `div/entry_512` | 158.16/96.38/99.32 | 137.68/134.88/144.46 |
| `div/simd_128` | 53.08/26.36/28.20 | 25.91/23.55/23.16 |
| `div/simd_512` | 157.11/95.25/101.59 | 135.68/133.18/144.35 |
| `interp/route_entry_0_5` | 8629.44/6907.57/7017.52 | 4703.01/4608.12/4609.16 |
| `interp/route_entry_1_001` | 4779.40/3925.80/3964.59 | 2282.54/2307.71/2310.75 |
| `interp/route_entry_2` | 1759.22/1503.33/1521.11 | 1136.39/1127.14/1130.42 |
| `interp/route_platform_0_5` | — | 4706.07/4531.51/4610.26 |
| `interp/route_platform_1_001` | — | 2283.28/2304.88/2313.34 |
| `interp/route_platform_2` | — | 1130.83/1129.87/1121.36 |
| `interp/route_scalar_0_5` | 9059.39/7052.86/7110.10 | 4721.76/4611.39/4609.42 |
| `interp/route_scalar_1_001` | 4403.30/3953.64/3947.33 | 2284.24/2309.08/2306.51 |
| `interp/route_scalar_2` | 2426.50/1500.54/1524.17 | 1127.57/1139.00/1141.38 |
| `last_loud/last_route_entry_128` | 1.14/1.03/0.99 | 0.88/0.78/0.81 |
| `last_loud/last_route_entry_4096` | 1.11/1.00/0.99 | 0.79/0.77/0.80 |
| `last_loud/last_route_entry_512` | 1.14/1.01/0.93 | 0.88/0.80/0.79 |
| `last_loud/last_route_simd_128` | 4.03/3.26/3.20 | 1.93/1.79/1.80 |
| `last_loud/last_route_simd_4096` | 3.61/3.14/3.16 | 1.80/1.97/1.78 |
| `last_loud/last_route_simd_512` | 3.50/3.50/3.18 | 1.94/2.98/1.80 |
| `last_loud/silent_route_entry_128` | 4.80/5.21/4.27 | 10.66/10.47/10.46 |
| `last_loud/silent_route_entry_4096` | 93.24/80.85/82.75 | 334.04/410.73/337.60 |
| `last_loud/silent_route_entry_512` | 14.18/12.86/12.71 | 47.32/46.30/46.21 |
| `last_loud/silent_route_simd_128` | 4.48/4.49/4.04 | 10.64/10.34/10.25 |
| `last_loud/silent_route_simd_4096` | 96.46/80.13/82.92 | 342.13/425.73/337.31 |
| `last_loud/silent_route_simd_512` | 13.66/12.52/14.20 | 47.24/46.17/46.08 |
| `mul_add/entry_128` | 38.22/28.53/27.84 | 29.89/29.05/28.96 |
| `mul_add/entry_512` | 140.97/120.15/98.34 | 140.96/142.81/143.04 |
| `mul_add/simd_128` | 41.48/30.86/27.33 | 30.34/28.79/28.61 |
| `mul_add/simd_512` | 175.70/106.68/99.13 | 141.17/141.33/142.60 |
| `multiply_squared_in_place/route_entry_128` | 53.47/24.89/26.44 | 32.00/28.44/28.09 |
| `multiply_squared_in_place/route_entry_512` | 218.06/95.60/101.62 | 145.87/137.91/136.06 |
| `multiply_squared_in_place/route_simd_128` | 41.22/24.59/27.08 | 32.65/27.91/27.71 |
| `multiply_squared_in_place/route_simd_512` | 157.46/96.37/102.97 | 142.86/134.90/133.97 |
| `narrow_f64/route_entry_128` | 100.78/52.71/53.18 | 11.91/12.26/12.43 |
| `narrow_f64/route_entry_512` | 231.13/185.24/185.80 | 27.04/26.25/26.61 |
| `narrow_f64/route_platform_128` | — | 11.39/11.29/11.17 |
| `narrow_f64/route_platform_512` | — | 27.64/26.37/26.37 |
| `narrow_f64/route_simd_128` | 87.80/52.78/53.29 | 79.55/78.66/79.51 |
| `narrow_f64/route_simd_512` | 217.11/187.88/187.48 | 302.74/298.05/299.24 |
| `prediction_difference/route_entry_1` | 51.58/46.60/46.69 | 30.43/30.31/30.20 |
| `prediction_difference/route_entry_1024` | 607.59/543.34/513.08 | 1433.84/1424.36/1545.90 |
| `prediction_difference/route_entry_17` | 56.58/51.11/51.69 | 53.74/52.86/53.55 |
| `prediction_difference/route_entry_3` | 50.74/46.59/46.68 | 31.87/31.77/32.11 |
| `prediction_difference/route_entry_513` | 326.93/336.30/303.77 | 755.17/755.40/1555.29 |
| `prediction_difference/route_entry_64` | 53.32/42.19/41.10 | 100.77/100.66/100.40 |
| `prediction_difference/route_simd_1` | 51.41/46.57/46.63 | 30.36/30.35/30.25 |
| `prediction_difference/route_simd_1024` | 624.49/559.46/512.81 | 1429.49/1428.28/3254.97 |
| `prediction_difference/route_simd_17` | 55.30/50.79/51.41 | 58.94/53.07/53.44 |
| `prediction_difference/route_simd_3` | 52.11/46.59/46.60 | 32.00/31.83/32.07 |
| `prediction_difference/route_simd_513` | 337.85/334.66/303.50 | 756.00/753.25/828.24 |
| `prediction_difference/route_simd_64` | 55.56/41.39/40.67 | 101.14/99.76/100.66 |
| `ramp/entry_128` | 19.19/15.45/15.75 | 20.76/21.08/20.54 |
| `ramp/entry_512` | 76.94/76.18/71.20 | 129.61/127.71/127.46 |
| `ramp/simd_128` | 19.24/15.47/15.78 | 20.94/20.55/20.60 |
| `ramp/simd_512` | 77.47/76.33/71.27 | 129.33/127.26/128.23 |
| `spectrum/multiply_entry_1024` | 41.80/23.81/32.18 | 51.48/51.77/52.57 |
| `spectrum/multiply_entry_3072` | 87.54/60.41/61.79 | 149.86/149.05/149.93 |
| `spectrum/multiply_entry_4096` | 130.21/106.66/126.13 | 203.28/200.03/199.31 |
| `spectrum/multiply_platform_1024` | — | 51.51/52.09/52.09 |
| `spectrum/multiply_platform_3072` | — | 148.68/149.10/149.16 |
| `spectrum/multiply_platform_4096` | — | 201.06/201.19/199.97 |
| `spectrum/multiply_simd_1024` | 42.23/23.89/32.39 | 78.48/78.63/80.79 |
| `spectrum/multiply_simd_3072` | 98.84/59.53/61.47 | 213.44/209.43/209.27 |
| `spectrum/multiply_simd_4096` | 136.71/108.25/126.19 | 277.93/276.31/276.74 |
| `spectrum/route_entry_1024` | 600.22/563.28/570.04 | 704.59/726.82/723.63 |
| `spectrum/route_entry_3072` | 2168.38/2015.13/2007.82 | 1752.00/1817.45/1813.85 |
| `spectrum/route_entry_4096` | 2895.72/2682.41/2623.28 | 2451.58/2506.18/2701.46 |
| `spectrum/route_platform_1024` | — | 705.75/728.36/715.47 |
| `spectrum/route_platform_3072` | — | 1733.33/1812.02/1756.86 |
| `spectrum/route_platform_4096` | — | 2407.45/2426.93/2517.24 |
| `spectrum/route_simd_1024` | 665.59/566.80/561.82 | — |
| `spectrum/route_simd_3072` | 2388.06/2005.17/2012.79 | — |
| `spectrum/route_simd_4096` | 2913.84/2658.23/2615.47 | — |
| `vector/sum_squares_entry_1024` | 22.29/19.81/20.58 | 27.56/26.88/27.23 |
| `vector/sum_squares_entry_128` | 3.93/3.48/3.89 | 3.98/3.83/3.92 |
| `vector/sum_squares_entry_256` | 7.25/4.47/5.70 | 7.67/7.19/7.46 |
| `vector/sum_squares_entry_4096` | 150.88/139.75/144.33 | 118.83/113.32/114.22 |
| `vector/sum_squares_entry_512` | 11.27/9.31/8.64 | 14.36/13.23/13.70 |
| `vector/sum_squares_entry_64` | 3.18/3.08/3.78 | 3.27/2.96/2.95 |
| `vector/sum_squares_platform_1024` | — | 28.22/26.78/27.33 |
| `vector/sum_squares_platform_128` | — | 4.96/4.01/3.98 |
| `vector/sum_squares_platform_256` | — | 7.64/7.25/7.67 |
| `vector/sum_squares_platform_4096` | — | 117.87/113.35/114.77 |
| `vector/sum_squares_platform_512` | — | 14.23/13.23/13.54 |
| `vector/sum_squares_platform_64` | — | 3.15/3.01/3.23 |
| `vector/sum_squares_simd_1024` | 21.74/19.93/21.34 | 152.00/145.70/147.90 |
| `vector/sum_squares_simd_128` | 3.88/3.49/3.75 | 11.14/9.76/10.20 |
| `vector/sum_squares_simd_256` | 6.04/4.46/6.04 | 26.28/24.93/25.05 |
| `vector/sum_squares_simd_4096` | 151.33/139.35/143.90 | 831.65/804.97/817.50 |
| `vector/sum_squares_simd_512` | 11.02/9.22/9.27 | 71.19/69.39/70.50 |
| `vector/sum_squares_simd_64` | 3.35/3.10/3.74 | 5.67/5.45/5.57 |
