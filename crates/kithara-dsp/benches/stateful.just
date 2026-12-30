set working-directory := "../../.."

[positional-arguments]
checkpoints base head="":
    just perf bench run --bench-target kithara-dsp:biquad_planes --bench-filter '^biquad_planes_typed/' --bench-base-ref "$1" --bench-ref "$2"
    just perf bench run --bench-target kithara-dsp:delay --bench-filter '^delay_typed/' --bench-base-ref "$1" --bench-ref "$2"
