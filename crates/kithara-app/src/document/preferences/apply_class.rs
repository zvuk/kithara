/// When a preference takes effect in the running app.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ApplyClass {
    Now,
    NextStart,
}
