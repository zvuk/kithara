pub(crate) const MASTER_OUTPUT_RING_CAP: usize = 16;

pub(crate) const QR_MAX_BYTES: usize = 78;
pub(crate) const QR_MAX_CODEWORDS: usize = 100;
pub(crate) const QR_MAX_ECC: usize = 20;
pub(crate) const QR_FORMAT_MASK0_L: u16 = 0x77c4;
pub(crate) const QR_VERSIONS: [(usize, usize, usize, usize); 4] = [
    (21, 19, 7, 17),
    (25, 34, 10, 32),
    (29, 55, 15, 53),
    (33, 80, 20, 78),
];
