# kithara-host-tests

Host mixing, mix-tap, deck FX, deck membership, underrun, and offline recording tests that need a rendered session live in [`tests`](tests).

Host ownership contracts that need no rendering are crate tests in `kithara-host`.

## Usage

```sh
just test run --lane=host --narrow='package(kithara-host-tests)'
```

## Sampler host acceptance

Change `lsq-sampler-host-clock` serves L-AUDIO and L-ORIGINAL at one revision. Base: `5f6bbb259f7b`.

### Output observation

`HostedSampler::snapshot` gives the applied output range, rate and epoch, the command interval, delivery lead, horizon and graph delay in frames. A command names the epoch it was prepared against. A stale epoch is refused.

### Lifecycle

`SamplerError` reports typed refusals: `Retired`, `Unavailable`, `Interrupted`, `Epoch`, `MissedDeadline`. Pause, resume and stop report applied state. Kithara owns device and session transitions. The consumer owns resume policy.

### Validation

Group commands: `just test run -p kithara-host-tests --flash=off --net-backend=none`, `just test rtsan sampler_host`, `just fmt check`, `just lint fast`.

`just test rtsan sampler_host` selects from source: three `sampler_host` cases, one `sampler_host_routes` case, one `sampler_host_artifact` case, and two `kithara-host` cases named `sampler_host_...`. The default RTSan filter omits `sampler_host`. An explicit run is required.

Local checks at this revision: `rustfmt --check` and `git diff --check` only. CI owns builds and runs.

### Target evidence

| Target | Route | Build | Controlled proof | Device run |
| --- | --- | --- | --- | --- |
| Desktop macOS, Linux | Null pacer, offline render | CI lanes | oracle in `sampler_host`, Null route in `sampler_host_routes` | none |
| Desktop macOS, Linux | Platform device | backend through `kithara-integration-tests` | ignored probe `default_device_route_starts_the_sampler_or_reports_no_device` | none |
| Browser wasm32 | WebAudio only. Null is refused. | crate not in browser lanes | none | none |
| iOS | Platform device | crate not in the iOS lane | none | none |
| Android | Null pacer, platform device | Android lane builds the crate | `null_route_advances_the_registered_sampler_without_a_device` with `platform = all` | pending CI |

Ignored cases run on request only: `just test run -p kithara-host-tests --test host --run-ignored=only -E 'test(=NAME)'` with NAME set to `sampler_host_routes::default_device_route_starts_the_sampler_or_reports_no_device` or `sampler_host_artifact::record_sampler_host_listening_fixture`. The device probe starts no voice. After a typed geometry refusal it prepares the bank again at the required rate. It reports typed unavailability when no default output exists.

### Listening fixture

`record_sampler_host_listening_fixture` is ignored. Build it with `KITHARA_IMPLEMENTATION_REVISION` set to the revision. It needs `KITHARA_AUDIO_ARTIFACT_DIR` and `KITHARA_SAMPLER_BANK_SAMPLE`. The sample must span 14,464 frames or more. It publishes only when the build revision equals the checkout revision.

It writes `output.wav` and `manifest.json`. The manifest holds input SHA-256, native rate and channels, and each command with note, requested frame, applied frame and sequence. It also holds output rate and channels, block size, epoch, delivery lead, horizon, graph delay, implementation revision, and human listening as pending. Starts also carry gain and release length.

The original LSQ bank is not in this repository. That render is pending.

`manifest_and_pcm_oracle_agree_for_the_synthetic_bank` runs the same program on the synthetic bank. It checks exact PCM against the independent oracle, exact partition invariance, that each applied frame equals its requested frame, and selected summary fields. It does not read the serialized manifest.
