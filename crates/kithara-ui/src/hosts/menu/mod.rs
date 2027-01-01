mod consts;
mod ink;
mod paint;
mod state;

pub(crate) use paint::MenuPresenter;
pub(crate) use state::{MenuHit, MenuOutcome, MenuState};

#[cfg(test)]
mod tests;
