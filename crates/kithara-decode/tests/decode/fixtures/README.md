# Channel layout fixtures

`layout-{1,2,6,8}.flac` are 12000 lossless frames at 48000 Hz, authored in mono,
stereo, WAVE 5.1 and WAVE 7.1 order. Channel c contains the constant signed-16
sample `1024 * (c + 1)`. Values are distinct and exactly representable as f32.

Generated with pinned ffmpeg@8 from interleaved s16le input using `-ar 48000`,
`-ac N`, explicit `-channel_layout mono|stereo|5.1|7.1`, and `-c:a flac`.
Tests decode the files through native AudioConverter and compare each channel's
samples with the independently authored values. No runtime encoder is required.

`layout-6.aac` uses six channel-specific sine signals at 160, 240, 320, 80, 400
and 480 Hz in the same WAVE 5.1 order. It contains 24000 authored frames at
48000 Hz, amplitude 5000 in s16le, encoded with ffmpeg@8
`-c:a aac -b:a 512k -f adts`. The native FDK test verifies each channel's dominant frequency after
warm-up, independently of its reported layout.
