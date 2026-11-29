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
    let demand = AnalysisDemand::default();
    let beat: BeatAnalysisConfig<NoResamplerBackend> = BeatAnalysisConfig::default();
    let _ = (demand, beat);
}
```
