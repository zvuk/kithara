#![forbid(unsafe_code)]

use std::alloc::System as BenchAllocator;

const ALLOCATOR_POLICY: &str = "system";

include!("../perf_audit.rs");
