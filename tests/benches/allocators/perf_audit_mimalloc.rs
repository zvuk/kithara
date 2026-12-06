#![forbid(unsafe_code)]

use mimalloc::MiMalloc as BenchAllocator;

const ALLOCATOR_POLICY: &str = "mimalloc";

include!("../perf_audit.rs");
