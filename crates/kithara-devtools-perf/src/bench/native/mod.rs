mod admission;
mod analysis;
mod declaration;
mod runner;
#[cfg(test)]
mod tests;

pub(super) use runner::run;
