mod record;

pub use record::{TRACE_SCHEMA_VERSION, TraceRecord, TraceRecordKind, TraceSource, TraceWriter};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
