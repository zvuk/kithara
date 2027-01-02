set working-directory := "../../.."

[positional-arguments]
paired base head="":
    just perf bench run --bench-target kithara-dsp:kernels:spectrum,routes --bench-filter '^(pcm_half_gain_(i16|f32|f64)/|typed_gain_(i16|f32|f64)_|typed_layout_(f32|i16|f64)/case/case_.*_split_)' --bench-base-ref "$1" --bench-ref "$2"
    just perf bench run --bench-target kithara-dsp:vector_fade:routes --bench-filter '^typed_gain/f32_(float|typed)_entry/' --bench-base-ref "$1" --bench-ref "$2"

[positional-arguments]
candidate head="":
    just perf bench run --bench-target kithara-dsp:kernels:spectrum,routes --bench-filter '^(pcm_half_gain_|typed_gain_|typed_layout)' --bench-base-ref "" --bench-ref "$1"
    just perf bench run --bench-target kithara-dsp:vector_fade:routes --bench-filter '^typed_gain/' --bench-base-ref "" --bench-ref "$1"
