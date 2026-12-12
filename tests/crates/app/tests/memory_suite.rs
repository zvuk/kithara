#![forbid(unsafe_code)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod memory_budget;

#[global_allocator]
static HEAP: kithara_test_utils::memory::Counting = kithara_test_utils::memory::Counting;
