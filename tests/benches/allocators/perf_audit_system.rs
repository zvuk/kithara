#![forbid(unsafe_code)]

#[cfg(feature = "bench-mimalloc")]
compile_error!("System benchmarks must be built without bench-mimalloc features");

use std::alloc::System as BenchAllocator;

const ALLOCATOR_POLICY: &str = "system";

include!("../perf_audit.rs");
