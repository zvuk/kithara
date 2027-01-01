set shell := ["bash", "-euo", "pipefail", "-c"]
set working-directory := "../.."

# Run all migrated session workloads through the canonical benchmark entrypoint.
[default]
run:
    just perf bench run --bench-target kithara-integration-tests:session_perf

# Scalar/block PCM primitive benchmarks (float, signed/unsigned int, I24).
sample-math:
    just perf bench run --bench-target kithara-sample:sample_math

# Signal consumer seam benchmark (InterleavedView -> typed SampleSlice -> raw DSP handoff).
sample-path:
    just perf bench run --bench-target kithara-signal:sample_path

# Materialized audio pages: resident lookup, forward and reverse copy, pin and
# evict churn, typed conversion reuse and disk spill with prefetch.
audio-cache:
    just perf bench run --bench-target kithara-audio-cache:audio_cache

# Cached against uncached decode: re-read, reverse-in-window, seek-back and
# streaming write-through overhead.
materialized-audio:
    just perf bench run --bench-target kithara-integration-tests:materialized_audio

# Materialized Host metronome callback against per-frame click synthesis,
# both measured through the offline engine.
materialized-metronome:
    just perf bench run --bench-target kithara-integration-tests:materialized_metronome

# Random-phase STFT overlap-add spectral sustain benchmarks (N = 2048/4096/8192, hop = N/2 and N/4).
spectral-sustain:
    just perf bench run --bench-target kithara-dsp:spectral_sustain:spectrum

# Sampler voice mixing: voice count, block size, and read mode.
sampler-voices:
    just perf bench run --bench-target kithara-sampler:voices

# Per-widget frame time on both UI hosts, immediate and retained.
frames:
    just perf bench run --bench-target kithara-ui:frame_perf:iced,masonry,perf

# Whole-page frame time on both hosts: the control page and the bucket sweep.
pages:
    just perf bench run --bench-target kithara-ui-gallery:page_perf:masonry,perf --bench-filter 'gallery_(buttons|clock|table|stress)'

# Frame time on the pages that move on their own: posed objects, a sprite sheet
# and an artwork.
motion:
    just perf bench run --bench-target kithara-ui-gallery:page_perf:masonry,perf --bench-filter 'gallery_(objects|motion|sprites|lottie|scene)'

# Cost per wheel event against cost per frame, swept over wheels per frame.
scroll:
    just perf bench run --bench-target kithara-ui-gallery:page_perf:masonry,perf --bench-filter 'gallery_(pivot|library2|tree|table_long)|perf_scroll_vis'

# Cost per pointer move against cost per frame, with a fader held under the hand.
drag:
    just perf bench run --bench-target kithara-ui-gallery:page_perf:masonry,perf --bench-filter 'gallery_faders'

# The visualiser and document-shader passes, free and fenced (own scenario).
native:
    just perf bench run --bench-target kithara-ui-gallery:page_perf:masonry,perf --bench-filter 'gallery_(vis|shader)'

[positional-arguments]
suite *ARGS:
    just _xtask perf "$@"

# Collect both clocks and profile each measured offender on a prepared runner.
[positional-arguments]
census BACKEND OUTPUT SUITE="workspace":
    #!/usr/bin/env bash
    set -euo pipefail
    backend="$1"
    output="$2"
    suite="$3"
    if [[ "$output" != /* ]]; then
      echo "census output must be an absolute path" >&2
      exit 2
    fi
    export KITHARA_HANG_DUMP_DIR="$output/hang"
    export KITHARA_HANG_PREKILL_SECS=110
    target_root="${CARGO_TARGET_DIR:-$PWD/target}/perf-census"
    selection=(--test-threads=3)
    if [[ "$suite" == integration-regressions ]]; then
      selection+=(--ignore-default-filter)
    fi
    for mode in on off; do
      lane="flash-$mode-$backend"
      run_id="run-$$-$mode"
      checks=()
      if [[ "$mode" == on ]]; then
        checks+=(--no-block)
        if [[ "$suite" == apple ]]; then
          checks+=(--features kithara-app/system-log)
        fi
      fi
      just perf suite matrix --data-dir "$output" --target-root "$target_root" \
        --run-id "$run_id" --repeats 3 --suite-lane "$suite" --profile ci \
        --lane "$lane" ${checks[@]+"${checks[@]}"} -- "${selection[@]}"
      just perf suite slow --data-dir "$output" --run-id "$run_id"
      just perf suite profile --data-dir "$output" --target-root "$target_root" \
        --run-id "$run_id" --lane "$lane"
      just perf suite report --data-dir "$output" --run-id "$run_id" --lane "$lane"
    done

[positional-arguments]
compare *ARGS:
    just _xtask perf-compare "$@"

# Linux: just perf bench dispatch linux --bench-target kithara-dsp:kernels:spectrum --bench-filter '<filter>' --bench-ref '<branch>' --bench-base-ref main
# Mac: just perf bench dispatch macos --bench-target kithara-dsp:kernels:spectrum --bench-filter '<filter>' --bench-ref '<branch>' --bench-base-ref main
[positional-arguments]
bench MODE="build" *ARGS:
    just _xtask perf bench "$@"

memory:
    @echo "=== Tier 1: Pool-native budget tests ==="
    cargo test -p kithara-bufpool --test bufpool memory_budget
    @echo ""
    @echo "=== Tier 2: Allocation regression tests ==="
    cargo test -p kithara-bufpool --test bufpool alloc_regression -- --test-threads=1
    @echo ""
    @echo "=== Tier 3: Audio hot path zero-alloc ==="
    cargo test -p kithara-audio-tests --test audio_heavy alloc_free_hotpath -- --test-threads=1
    @echo ""
    @echo "=== Tier 4: RSS budget (HLS playback) ==="
    cargo test -p kithara-integration-tests --features perf --test memory_rss -- --test-threads=1
    @echo ""
    @echo "All memory checks passed."
