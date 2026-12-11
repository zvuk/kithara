#[cfg(all(target_os = "macos", feature = "usdt", not(miri)))]
#[allow(
    clippy::undocumented_unsafe_blocks,
    reason = "Inline-asm `unsafe` blocks expanded by `usdt::provider!` are out of our control."
)]
#[::usdt::provider(provider = "kithara")]
mod prov {
    pub(super) fn probe_0(_operation: u64) {}
    pub(super) fn probe_1(_operation: u64, _a0: u64) {}
    pub(super) fn probe_2(_operation: u64, _a0: u64, _a1: u64) {}
    pub(super) fn probe_3(_operation: u64, _a0: u64, _a1: u64, _a2: u64) {}
    pub(super) fn probe_4(_operation: u64, _a0: u64, _a1: u64, _a2: u64, _a3: u64) {}
    pub(super) fn probe_5(_operation: u64, _a0: u64, _a1: u64, _a2: u64, _a3: u64, _a4: u64) {}
}

pub fn fire_0(operation: u64) {
    imp::fire_0(operation);
}

pub fn fire_1(operation: u64, a0: u64) {
    imp::fire_1(operation, a0);
}

pub fn fire_2(operation: u64, a0: u64, a1: u64) {
    imp::fire_2(operation, a0, a1);
}

pub fn fire_3(operation: u64, a0: u64, a1: u64, a2: u64) {
    imp::fire_3(operation, a0, a1, a2);
}

pub fn fire_4(operation: u64, a0: u64, a1: u64, a2: u64, a3: u64) {
    imp::fire_4(operation, a0, a1, a2, a3);
}

pub fn fire_5(operation: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64) {
    imp::fire_5(operation, a0, a1, a2, a3, a4);
}

#[cfg(all(target_os = "macos", feature = "usdt", not(miri)))]
mod imp {
    use super::prov;

    #[expect(
        clippy::cast_possible_truncation,
        clippy::items_after_statements,
        reason = "USDT probe macros from the external `usdt` crate emit `u64 as usize` casts and per-call `static` items in the same scope; both shapes are fixed by upstream."
    )]
    pub(super) fn fire_0(operation: u64) {
        let _ = operation;
        prov::probe_0!(|| operation);
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::items_after_statements,
        reason = "USDT probe macros from the external `usdt` crate emit `u64 as usize` casts and per-call `static` items in the same scope; both shapes are fixed by upstream."
    )]
    pub(super) fn fire_1(operation: u64, a0: u64) {
        let _ = (operation, a0);
        prov::probe_1!(|| (operation, a0));
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::items_after_statements,
        reason = "USDT probe macros from the external `usdt` crate emit `u64 as usize` casts and per-call `static` items in the same scope; both shapes are fixed by upstream."
    )]
    pub(super) fn fire_2(operation: u64, a0: u64, a1: u64) {
        let _ = (operation, a0, a1);
        prov::probe_2!(|| (operation, a0, a1));
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::items_after_statements,
        reason = "USDT probe macros from the external `usdt` crate emit `u64 as usize` casts and per-call `static` items in the same scope; both shapes are fixed by upstream."
    )]
    pub(super) fn fire_3(operation: u64, a0: u64, a1: u64, a2: u64) {
        let _ = (operation, a0, a1, a2);
        prov::probe_3!(|| (operation, a0, a1, a2));
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::items_after_statements,
        reason = "USDT probe macros from the external `usdt` crate emit `u64 as usize` casts and per-call `static` items in the same scope; both shapes are fixed by upstream."
    )]
    pub(super) fn fire_4(operation: u64, a0: u64, a1: u64, a2: u64, a3: u64) {
        let _ = (operation, a0, a1, a2, a3);
        prov::probe_4!(|| (operation, a0, a1, a2, a3));
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::items_after_statements,
        reason = "USDT probe macros from the external `usdt` crate emit `u64 as usize` casts and per-call `static` items in the same scope; both shapes are fixed by upstream."
    )]
    pub(super) fn fire_5(operation: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64) {
        let _ = (operation, a0, a1, a2, a3, a4);
        prov::probe_5!(|| (operation, a0, a1, a2, a3, a4));
    }
}

#[cfg(any(not(target_os = "macos"), not(feature = "usdt"), miri))]
mod imp {
    pub(super) fn fire_0(operation: u64) {
        let _ = operation;
    }

    pub(super) fn fire_1(operation: u64, a0: u64) {
        let _ = (operation, a0);
    }

    pub(super) fn fire_2(operation: u64, a0: u64, a1: u64) {
        let _ = (operation, a0, a1);
    }

    pub(super) fn fire_3(operation: u64, a0: u64, a1: u64, a2: u64) {
        let _ = (operation, a0, a1, a2);
    }

    pub(super) fn fire_4(operation: u64, a0: u64, a1: u64, a2: u64, a3: u64) {
        let _ = (operation, a0, a1, a2, a3);
    }

    pub(super) fn fire_5(operation: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64) {
        let _ = (operation, a0, a1, a2, a3, a4);
    }
}
