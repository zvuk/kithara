#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Intake {
    Full,
    Continuing,
    Anywhere,
}

#[derive(Clone, Copy)]
pub(crate) enum Opens {
    Run,
    Extends,
}

pub(crate) struct BeatSlotOutput {
    pub(crate) artifact: crate::BeatArtifact,
    pub(crate) observations: crate::PercussionObservations,
    pub(crate) unanalysed: Vec<std::ops::Range<u64>>,
}
