#![forbid(unsafe_code)]

use mimalloc::MiMalloc as BenchAllocator;

const ALLOCATOR_POLICY: &str = "mimalloc";

include!("../session_perf.rs");
