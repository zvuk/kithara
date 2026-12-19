pub(crate) const MPEG_HEADER_LEN: usize = 4;
pub(crate) const XING_PREFIX_LEN: usize = 16;
pub(crate) const XING_FRAMES_ONLY_LEN: usize = 12;
pub(crate) const LAME_EXT_LEN: usize = 36;
pub(crate) const XING_FLAG_FRAMES: u32 = 0x0000_0001;
pub(crate) const XING_FLAG_BYTES: u32 = 0x0000_0002;
pub(crate) const MPEG1_LAYER3_KBPS: [u32; 15] = [
    0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
];
pub(crate) const MPEG2_LAYER3_KBPS: [u32; 15] =
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
