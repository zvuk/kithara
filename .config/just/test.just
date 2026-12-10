set shell := ["bash", "-euo", "pipefail", "-c"]
set working-directory := "../.."

# Check test utilities outside workspace feature unification.
test-utils:
    just _xtask test-utils

# Run workspace tests via the xtask/nextest harness. Use `just test run ...`

# when passing lane selectors, package filters, or nextest expressions.
[default]
[positional-arguments]
run *ARGS:
    just _xtask test "$@"

# Compare complete nextest inventories through package and binary renames.
[positional-arguments]
census *ARGS:
    just _xtask test-census "$@"

[positional-arguments]
affected *ARGS:
    just _xtask affected "$@"

all:
    just test
    just test run --lane=doc

# Run browser tests through the wasm owner in xtask.
[positional-arguments]
wasm *ARGS:
    just _xtask wasm test "$@"

# Render the same active no-SYNC scenarios into listening artifacts, the Host
# metronome over a sine deck through a tempo ride, then the Warp scenarios on
# Richie Hawtin - The Tunnel; the metronome capture comes from the Host output
# tap, clicks included. Recorders that only write artifacts
# are ignored in ordinary CI so filesystem work cannot consume their
# behavioral-test deadlines.
[positional-arguments]
audio-artifacts OUTPUT:
    #!/usr/bin/env bash
    set -euo pipefail
    output="{{ OUTPUT }}"
    if [[ "$output" != /* ]]; then
      echo "audio artifact output must be an absolute path" >&2
      exit 2
    fi
    KITHARA_AUDIO_ARTIFACT_DIR="$output" \
      just test run -p kithara-warp-tests --test warp_playback \
        --run-ignored=only \
        -E 'test(/no_sync_passthrough::record_no_sync_(unity_playback|active_keylock)_artifacts/)'
    KITHARA_AUDIO_ARTIFACT_DIR="$output" \
      just test run -p kithara-host-real-media-tests --test host \
        --run-ignored=all \
        -E 'test(=no_sync_real_media::matrix::record_no_sync_real_media_artifacts)'
    KITHARA_AUDIO_ARTIFACT_DIR="$output" \
      just test run -p kithara-host-metronome-tests --test host \
        -E 'test(=metronome::the_metronome_clicks_on_every_host_beat_over_a_deck_through_a_tempo_ride)'
    KITHARA_AUDIO_ARTIFACT_DIR="$output" \
      just test run --flash=off -p kithara-host-tests --test host \
        -E 'test(/^mix_tap::eq_programs::(platform_[a-z_]+_)?multiband_eq_cut_layout_swap_and_reset_reach_audible_output$/)'
    KITHARA_AUDIO_ARTIFACT_DIR="$output" \
      just test run -p kithara-warp-tests --test warp \
        -E 'test(=region::rendered_clicks_follow_the_integral_of_the_tempo_ramp_signalsmith) | test(/^real_track::/)'

    KITHARA_AUDIO_ARTIFACT_DIR="$output" \
      just test run -p kithara-sync-tests --test sync \
        -E 'test(/^sync_listening::record_sync_listening_wavs_/) | test(=sync_product_matrix::queue::one_queue_crossfades_five_music_tracks_and_retargets_host_during_overlap) | test(=sync_product_matrix::queue::one_queue_crossfades_five_real_tracks_through_four_public_next_requests)'
    KITHARA_AUDIO_ARTIFACT_DIR="$output" \
      just test run -p kithara-queue-tests --test queue \
        -E 'test(/^next_crossfade_hands_over_transport::(platform_[a-z_]+_)?a_next_press_hands_the_transport_to_the_track_it_crossfades_in_/)'

# Every UI test target, followed by both hosts drawing the same gallery and
# shipped studio pages, and the gallery built the other way it ships. This is
# the UI pipeline's single entrypoint; the general workspace lane deliberately
# excludes the same tests.
#
# The frame and page harnesses live behind their own feature, so the lane above
# does not compile them and the censuses inside them - one row per control the
# document can name, one per gallery page - were checked by hand or not at all.
# They run here as their own lane. Nothing in them judges a duration: what they
# assert is that a run did the thing it claims to measure, so the numbers stay
# a report and the censuses become a gate.
#
# The memory budget runs in that lane too, in its own binary and on its one
# thread: the graphics device counts bytes for the whole process, so a reading
# taken while another test draws is a reading of that test. One thread is what
# makes each stage a difference this test alone caused.
#
# The last step builds the gallery's suite with the toolkit's default features
# - iced alone, no retained host - and runs it there. Everything above is one
# feature set, so a page, a walk or a census that only holds when both hosts
# are compiled in would pass all of it and fail the first consumer who takes
# the toolkit without masonry.
ui:
    #!/usr/bin/env bash
    set -euo pipefail
    dir="$PWD/target/parity"
    rm -rf "$dir/scenario"
    KITHARA_UI_SCENARIO_CAPTURE="$dir/scenario" just test run --lane=ui
    just test run --lane=ui-doc
    just test run --lane=ui-perf
    just test parity --dir "$dir"
    cargo test -p kithara-ui-gallery --test gallery --profile test-release

# The picture parity programme on its own. `just test ui` runs it after the UI
# lanes; run it alone to re-check a drawing change without paying for the
# suites again.
#
# One binary takes both sets, so a difference between them is a difference
# between the hosts rather than between two builds of the same documents. Both
# rasterise on a graphics device, neither opens a window. `parity-budget.txt`
# prices each page, and a page over its price - or missing from a set - ends
# this non-zero.
#
# One control is then photographed on its own, because the retained host is the
# only one that can find a control by its document path and nothing else here
# asks it to. A page that stops drawing that control ends this non-zero rather
# than leaving the shortest capture path untested.
#
# The steps are xtask's, not this file's: which sets are taken, in which order,
# and what each is priced against is logic, and logic in a recipe body is logic
# nothing can test.
[positional-arguments]
parity *ARGS:
    just _xtask parity "$@"

# The same pages through a real window, which is the only one of the three
# captures that needs a display. Its job is to say whether the headless iced
# set draws what a window draws, so compare it against a set photographed at
# the geometry this one recorded in `frame.txt`.
ui-window DIR="target/parity/window":
    cargo run -p kithara-ui-gallery --bin gallery -- --shoot {{ DIR }} --windowed

# Cobertura and LCOV reports from one instrumented test run.
coverage:
    #!/usr/bin/env bash
    set -uo pipefail
    OUTPUT_DIR="${COVERAGE_OUTPUT_DIR:-./coverage}"
    # The floor the report is failed under. The number lives only here: the CI
    # lane inherits it, because a second copy is one edit away from gating a
    # local run and CI at different bars.
    COVERAGE_MIN="${COVERAGE_MIN:-80}"
    IGNORE_REGEX='(tests/|examples/|benches/|xtask/)'
    COBERTURA="$OUTPUT_DIR/cobertura.xml"
    LCOV="$OUTPUT_DIR/lcov.info"
    # `llvm-cov report` sums the coverage map of every object file left in the
    # build directory, and one built at another commit carries no counters: the
    # file it names enters the denominator a second time with every line
    # missed, and a file that commit still had enters as a whole missed row. A
    # build directory shared across runs therefore measures its own history —
    # the `#431` module-file renames alone added 43769 lines, 43248 of them
    # missed, and dropped the reported figure from 84.41% to 64.25% overnight.
    # Reporting from a directory holding only this run keeps the answer about
    # this commit, and keeps the instrumented build out of the caller's
    # ordinary one.
    COVERAGE_TARGET="${CARGO_TARGET_DIR:-target}/llvm-cov-run"
    rm -rf "$COVERAGE_TARGET"
    export CARGO_TARGET_DIR="$COVERAGE_TARGET"
    mkdir -p "$OUTPUT_DIR"
    rm -f "$COBERTURA" "$LCOV"
    test_rc=0
    cargo llvm-cov nextest --no-report \
      --workspace --exclude kithara-fuzz \
      --features flash \
      --cargo-profile test-release || test_rc=$?
    cargo llvm-cov nextest --no-report \
      -p kithara-ui \
      --features kithara-ui/capture \
      --cargo-profile test-release \
      --ignore-default-filter || test_rc=$?
    cargo llvm-cov nextest --no-report \
      -p kithara-app \
      --features kithara-app/backend-cpal \
      --cargo-profile test-release \
      --ignore-default-filter \
      -E 'package(kithara-app) & test(/^gui::/)' || test_rc=$?
    report_rc=0
    cargo llvm-cov report \
      --profile test-release \
      --cobertura \
      --output-path "$COBERTURA" \
      --ignore-filename-regex "$IGNORE_REGEX" || report_rc=$?
    # The first report merges every raw profile into one `.profdata`; the
    # reports after it would each merge them again, because `cargo llvm-cov
    # report` re-runs `llvm-profdata merge` whenever any `*.profraw` is left
    # (cargo-llvm-cov 0.8.7 reuses the merged profile only once the raw files
    # are gone). Dropping the raw files after the merge - the one operation
    # `clean --profraw-only` exists for - leaves the merge standing for the
    # reports below while the suite's counters stay in it. Only after a first
    # report that succeeded: one that failed never wrote the merge, and its
    # raw profiles are the only counters the reports below still have.
    if (( report_rc == 0 )); then
      cargo llvm-cov clean --profraw-only || true
    fi
    cargo llvm-cov report \
      --profile test-release \
      --lcov \
      --output-path "$LCOV" \
      --ignore-filename-regex "$IGNORE_REGEX" || report_rc=$?
    cargo llvm-cov report \
      --profile test-release \
      --summary-only \
      --ignore-filename-regex "$IGNORE_REGEX" \
      --fail-under-lines "$COVERAGE_MIN" || report_rc=$?
    echo "==> coverage report written to $COBERTURA"
    echo "==> LCOV report written to $LCOV"
    echo "==> line coverage threshold: $COVERAGE_MIN%"
    if (( test_rc != 0 )); then
      exit "$test_rc"
    fi
    exit "$report_rc"

# Show lines not executed by any test.
uncovered:
    cargo llvm-cov clean --workspace
    cargo llvm-cov nextest --no-report --workspace --exclude kithara-fuzz \
      --features kithara-audio/rodio \
      --cargo-profile test-release --no-fail-fast || true
    cargo llvm-cov report \
      --ignore-filename-regex '(tests/|examples/|benches/)' \
      --show-missing-lines

# Focused mutation testing. Only suites declared in mutation-suites.toml are accepted.
[positional-arguments]
mutants *ARGS:
    just _xtask mutants "$@"

[positional-arguments]
loom-checkpoint FILE *ARGS:
    #!/bin/sh
    set -eu
    file=$1
    shift
    LOOM_CHECKPOINT_FILE="$file" exec just test run --loom=on "$@"

[positional-arguments]
loom-isolate FILE *ARGS:
    #!/bin/sh
    set -eu
    file=$1
    shift
    LOOM_CHECKPOINT_INTERVAL=1 LOOM_CHECKPOINT_FILE="$file" exec just test run --loom=on "$@"

[positional-arguments]
loom-debug FILE *ARGS:
    #!/bin/sh
    set -eu
    file=$1
    shift
    LOOM_LOG=trace LOOM_LOCATION=1 LOOM_CHECKPOINT_INTERVAL=1 LOOM_CHECKPOINT_FILE="$file" exec just test run --loom=on --no-capture "$@"

# Interpret the crates that carry shared state under Miri.
#
# Miri cannot enter a C library, and every `unsafe` block that matters here is
# an FFI call into one, so the selection is the crates that hold atomics and
# forbid `unsafe` themselves. What it can still answer is whether their memory
# ordering is sound and whether a dependency reaches undefined behaviour.
#
# Flashless on purpose. Under `flash` the platform's `Mutex`, `RwLock` and
# `Condvar` are flash's own, so the lane would interpret the harness instead of
# the primitives it is here to check. The cost is the handful of tests whose
# assertion is a wall-clock interval; they say so at their own `cfg_attr`.
# Every campaign libFuzzer target in `tests/fuzz`, or only the named ones, each
# for SECONDS of wall time under the policy declared in `tests/fuzz/Cargo.toml`.
# Invocation records, outcomes, and crashing inputs stay under
# `tests/fuzz/artifacts/<target>/`.
[positional-arguments]
fuzz *ARGS:
    just _xtask fuzz "$@"

[positional-arguments]
miri *ARGS:
    just _xtask miri -- "$@"

# Two backends answer to the same annotations, chosen by KITHARA_RTSAN_BACKEND:
#
#   instrumented (default) — the pinned nightly marks the checked entry points
#     through `sanitize(realtime = "nonblocking")` and links the runtime from
#     `-Zsanitizer=realtime`. Plain `nightly` is whatever the host last
#     downloaded, so the pin is what the image names.
#   standalone — any toolchain, the one the caller chose; the mark is a
#     runtime guard and the runtime comes from the `rtsan-standalone` crate. Its build script gates on the presence
#     of RTSAN_ENABLE (the value is never read, so `0` also enables it) and
#     downloads the library with curl unless RTSAN_LIB_PATH names a staged one.
#     That path must keep the library's canonical file name or the link fails.
#
# Either way a symbolizer is required rather than hoped for: a stack of bare
# addresses is the one part of a sanitizer report nobody can reconstruct
# afterwards, because the binary goes with the container. The stress run of
# 2026-08-15 found a real violation fifty times over and could not say where
# any of them was. `llvm-symbolizer` is a system package, not a rustup
# component — `llvm-tools-preview` does not ship it. On Darwin the sanitizer
# runtime falls back to `atos` from the command line tools, so there it needs
# nothing else.
#
# Both run under nextest: a violation aborts the process, and one process per
# test is what turns that abort into a named failure plus JUnit instead of a
# bare exit code for the whole suite.
_rtsan TARGETS FEATURES FILTER SUPPRESSIONS="":
    #!/usr/bin/env bash
    set -euo pipefail
    target="$(rustc -vV | sed -n 's/^host: //p')"
    backend="${KITHARA_RTSAN_BACKEND:-instrumented}"
    # A sanitized binary that dies on a signal reports only the signal number
    # through the harness above it — nextest saw one lane die on SIGSEGV while
    # merely listing its tests, and the log named neither the frame nor the
    # library. The runtime prints a symbolized stack for the signal it catches.
    options="symbolize=1:handle_segv=1:handle_abort=1:print_stacktrace=1"
    if symbolizer="$(command -v llvm-symbolizer)"; then
        options="$options:external_symbolizer_path=$symbolizer"
    elif ! { [ "$(uname -s)" = Darwin ] && command -v atos >/dev/null; }; then
        echo "rtsan: no symbolizer, so a violation would be reported against a" >&2
        echo "rtsan: binary that no longer exists by the time anyone reads it." >&2
        echo "rtsan:   Debian/Ubuntu: apt-get install -y llvm" >&2
        echo "rtsan:   macOS:         install the Xcode command line tools" >&2
        exit 1
    fi
    if [ -n "{{ SUPPRESSIONS }}" ]; then
        options="$options:suppressions=$(pwd)/{{ SUPPRESSIONS }}"
    fi
    case "$backend" in
    instrumented)
        toolchain="+${KITHARA_NIGHTLY_TOOLCHAIN:-nightly}"
        flags="-Zsanitizer=realtime --cfg rtsan"
        ;;
    standalone)
        toolchain=""
        flags="--cfg rtsan --cfg rtsan_standalone"
        export RTSAN_ENABLE=1
        # The image stages the runtime and names its directory; the file keeps
        # the name the linker asks for, so derive it from the target rather
        # than storing a second copy of that name in the image. With neither
        # variable set the crate fetches its own — right for a developer host,
        # and what staging exists to avoid in CI.
        if [ -z "${RTSAN_LIB_PATH:-}" ] && [ -n "${KITHARA_RTSAN_LIB_DIR:-}" ]; then
            case "$target" in
            x86_64-unknown-linux-gnu) library=libclang_rt.rtsan_linux_x86_64.a ;;
            aarch64-unknown-linux-gnu) library=libclang_rt.rtsan_linux_aarch64.a ;;
            *-apple-darwin) library=libclang_rt.rtsan_osx_dynamic.dylib ;;
            *)
                echo "rtsan: no staged runtime name for target '$target'" >&2
                exit 1
                ;;
            esac
            export RTSAN_LIB_PATH="$KITHARA_RTSAN_LIB_DIR/$library"
            if [ ! -f "$RTSAN_LIB_PATH" ]; then
                echo "rtsan: staged runtime missing at $RTSAN_LIB_PATH" >&2
                exit 1
            fi
        fi
        ;;
    *)
        echo "rtsan: unknown backend '$backend' (instrumented | standalone)" >&2
        exit 1
        ;;
    esac
    # A run hands its repeat count here instead of launching this recipe once
    # per repeat: nextest owns the repetition, so the suite is built once and
    # every repeat lands in one report that names the test it belongs to. Unset —
    # a gate, or a developer — runs the selection once.
    repeats=""
    if [ -n "${KITHARA_STRESS_REPEATS:-}" ]; then
        repeats="--stress-count ${KITHARA_STRESS_REPEATS}"
    fi
    # The panic hook may run before the checked poll unwinds. Its symbolizer
    # opens the binary under RTSan, masking the original no_block panic.
    # RTSan prints its own symbolized violation stacks through the options above.
    RTSAN_OPTIONS="$options" \
    RUST_BACKTRACE=0 \
    RUSTFLAGS="$flags" \
    RUSTDOCFLAGS="$flags" \
        cargo ${toolchain:+"$toolchain"} nextest run --profile rtsan \
        {{ TARGETS }} \
        --features {{ FEATURES }} \
        --target "$target" $repeats {{ FILTER }}

rtsan-async FILTER="no_block": (_rtsan "-p kithara-harness-tests --test suite_light" "no-block" FILTER ".config/rtsan/async-suppressions.txt")

# `rt_metrics` drives `process()` directly: decode error, underrun, eviction,
# and the on-core seek re-base. `mix_tap` drives the post-limiter PCM sink.
# `metronome` drives the Host click inserted after the limiter.
# `analysis_offer_is_realtime_safe` puts the analysis offer where a decode tick
# makes it. The lib case checks construction and drop of real stream terminal errors.
# Render filter tests apply commands and EOF to resident PCM inside a checked RT entry.
# `slot_output_automation` renders curved slot gain programs inside that entry, and
# `deck_fx_observes_the_slot_gain_program` reaches the same path through the public Host.
rtsan FILTER="offline_harness rt_metrics mix_tap fx_programs metronome rt::processor::tests::filter slot_output_automation deck_fx_observes_the_slot_gain_program analysis_offer_is_realtime_safe real_stream_terminal_error_construction_and_drop_are_rt_safe shared_root_callback": (_rtsan "-p kithara-host -p kithara-play -p kithara-render -p kithara-harness-tests -p kithara-host-tests -p kithara-host-metronome-tests -p kithara-analysis-tests --lib --test play --test suite_light --test host --test analysis" "kithara-play/apple-fused-src,kithara-host-tests/apple-fused-src,kithara-host-metronome-tests/apple-fused-src" FILTER)

rtsan-file FILTER="phase_continuity": (_rtsan "-p kithara-decode-tests --test decode_heavy" "apple-fused-src" FILTER)

rtsan-hls FILTER="phase_continuity": (_rtsan "-p kithara-hls-tests --test hls_stress" "apple-fused-src" FILTER)

# Explicitly scoped RTSan admission for the native outer audio callback boundary
# and enabled raw USDT emitter (no permit masking). Unsupported platforms or
# disabled emitters fail explicitly rather than falling back to tracing. After the
# RTSan positive and negative controls, each positive case runs again under
# `dtrace` against the same RTSan binary, and its event log must hold exactly the
# expected complete begin/end intervals: a registered but disabled emitter, or a
# host where `dtrace` cannot attach, records nothing and fails.
rtsan-callback-tail:
    #!/usr/bin/env bash
    set -euo pipefail
    [ "$(uname -s)" = "Darwin" ] || { echo "rtsan-callback-tail: requires macOS + USDT" >&2; exit 1; }
    target="$(rustc -vV | sed -n 's/^host: //p')"
    backend="${KITHARA_RTSAN_BACKEND:-instrumented}"
    if [ "$backend" = instrumented ]; then
        toolchain="+${KITHARA_NIGHTLY_TOOLCHAIN:-nightly}"
        flags="-Zsanitizer=realtime --cfg rtsan"
    else
        toolchain=""
        flags="--cfg rtsan --cfg rtsan_standalone"
        export RTSAN_ENABLE=1
    fi
    command -v llvm-symbolizer >/dev/null 2>&1 || command -v atos >/dev/null 2>&1 || { echo "missing symbolizer" >&2; exit 1; }
    work="$(mktemp -d)"
    build_json="$work/build.json"; neg_log="$work/negative.log"
    trap 'rm -rf "$work"' EXIT
    RUSTFLAGS="$flags" RUSTDOCFLAGS="$flags" cargo ${toolchain:+"$toolchain"} test --no-run --message-format=json -p kithara-host --lib --features kithara-host/usdt --target "$target" >"$build_json"
    binary="$(python3 -c 'import json, sys; print(next((m["executable"] for line in open(sys.argv[1]) if line.startswith("{") for m in [json.loads(line)] if m.get("reason") == "compiler-artifact" and m.get("target", {}).get("name") == "kithara_host" and m.get("profile", {}).get("test") and m.get("executable")), ""))' "$build_json")"
    [ -n "$binary" ] && [ -f "$binary" ] && otool -l "$binary" | grep -q "sectname __dof_kithara" || { echo "missing __dof_kithara DOF section" >&2; exit 1; }
    inventory="$(RUSTFLAGS="$flags" RUSTDOCFLAGS="$flags" cargo ${toolchain:+"$toolchain"} nextest list --profile rtsan -p kithara-host --lib --features kithara-host/usdt --target "$target" --run-ignored=all)"
    for t in f32_output_callback_and_enabled_raw_emitter_are_rt_safe_without_permit converted_output_callback_covers_whole_invocation_and_is_rt_safe_without_permit enabled_raw_emitter_retains_underflow_inference_and_event_clock_controls deliberate_forbidden_allocation_in_callback_fixture_aborts_under_rtsan; do
        printf '%s\n' "$inventory" | grep -Fq "session::native_engine::cpal::tests::$t" || { echo "missing test: $t" >&2; exit 1; }
    done
    just test _rtsan "-p kithara-host --lib" "kithara-host/usdt" \
        "f32_output_callback_and_enabled_raw_emitter_are_rt_safe_without_permit converted_output_callback_covers_whole_invocation_and_is_rt_safe_without_permit enabled_raw_emitter_retains_underflow_inference_and_event_clock_controls"
    set +e
    just test _rtsan "-p kithara-host --lib" "kithara-host/usdt" "--run-ignored=only deliberate_forbidden_allocation_in_callback_fixture_aborts_under_rtsan" >"$neg_log" 2>&1
    neg_rc=$?; set -e; cat "$neg_log"
    [ "$neg_rc" -ne 0 ] && grep -q "ERROR: RealtimeSanitizer" "$neg_log" || { echo "negative RTSan control did not abort" >&2; exit 1; }
    command -v dtrace >/dev/null 2>&1 || { echo "rtsan-callback-tail: dtrace is required to admit the enabled emitter" >&2; exit 1; }
    script="$(just _xtask perf callback-tail script)"
    cases="f32_output_callback_and_enabled_raw_emitter_are_rt_safe_without_permit:3 converted_output_callback_covers_whole_invocation_and_is_rt_safe_without_permit:1 enabled_raw_emitter_retains_underflow_inference_and_event_clock_controls:1"
    for entry in $cases; do
        name="${entry%%:*}"; intervals="${entry##*:}"
        events="$work/$name.events"; run_log="$work/$name.log"; diag_log="$work/$name.dtrace.log"
        dtrace -q -o "$events" -n "$script" -c "$binary --exact session::native_engine::cpal::tests::$name --nocapture" >"$run_log" 2>"$diag_log" || { cat "$run_log" "$diag_log" >&2; echo "dtrace could not attach: enabled emitter unavailable for $name" >&2; exit 1; }
        grep -q "test result: ok. 1 passed" "$run_log" || { cat "$run_log" "$diag_log" >&2; echo "enabled run of $name did not pass under RTSan" >&2; exit 1; }
        just _xtask perf callback-tail verify-events --log "$events" --diagnostics "$diag_log" --intervals "$intervals"
    done
