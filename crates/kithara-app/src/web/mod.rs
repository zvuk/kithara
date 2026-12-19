//! Browser root. Runs the audio host and pump on the main thread, the engine
//! in a Web Worker, and the studio on a canvas.

mod page;
mod worker;

pub use page::run;
