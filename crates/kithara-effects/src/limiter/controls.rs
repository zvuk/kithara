use super::Ceiling;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LimiterControls {
    pub from: usize,
    pub ceiling: Ceiling,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LowestGain {
    Continued(f32),
    Restarted(f32),
}
