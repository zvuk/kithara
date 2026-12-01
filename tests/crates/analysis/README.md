# kithara-analysis-tests

Integration tests for the public `kithara::analysis` facade live in
[`tests`](tests). The package isolates realtime analysis contracts in their own
test binary so unrelated test changes can reuse its compiled artifact.

## Usage

```rust
use kithara::{
    analysis::{AnalysisDemand, BeatAnalysisConfig},
    resampler::NoResamplerBackend,
};

#[kithara::test(native)]
fn readme_analysis_example() {
    let demand = AnalysisDemand::WAVEFORM | AnalysisDemand::BEAT;
    assert!(demand.waveform());
    assert!(demand.beat());
    assert!(!demand.key());

    let beat: BeatAnalysisConfig<NoResamplerBackend> = BeatAnalysisConfig::default();
    assert!(beat.target_rate > 0 && beat.block_frames > 0);
    assert!(beat.cache_tag().is_some_and(|tag| !tag.is_empty()));
}
```
