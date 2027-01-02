set working-directory := "../../.."

[positional-arguments]
checkpoints base head="":
    just perf bench run --bench-target kithara-dsp:kernels:spectrum,routes --bench-filter '^(pcm_half_gain_|typed_layout/)' --bench-base-ref "$1" --bench-ref "$2"
    just perf bench run --bench-target kithara-dsp:vector_fade:routes --bench-filter '^typed_gain/' --bench-base-ref "$1" --bench-ref "$2"
