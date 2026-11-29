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
