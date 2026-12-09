use crate::{
    composed::DecoderRuntime,
    test_pools::{TestPools, pools},
};

impl DecoderRuntime<TestPools> {
    /// Test-only runtime with a crate-local typed pool region.
    pub(crate) fn for_test() -> Self {
        Self {
            pools: pools(),
            byte_len_handle: None,
            hooks: None,
        }
    }
}
