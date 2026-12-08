# Channel layout fixtures

`layout-{1,2,6,8}.flac` are 12000 lossless frames at 48000 Hz, authored in mono,
stereo, WAVE 5.1 and WAVE 7.1 order. Channel c contains the constant signed-16
sample `1024 * (c + 1)`. Values are distinct and exactly representable as f32.

Generated once with ffmpeg@8 from s16le using `-ar 48000 -ac N -c:a flac`
and explicit `-channel_layout mono|stereo|5.1|7.1`; tests need no runtime encoder.

`layout-6.aac` uses six channel-specific sine signals at 160, 240, 320, 80, 400
and 480 Hz in the same WAVE 5.1 order. It contains 24000 authored frames at
48000 Hz, amplitude 5000 in s16le, encoded with ffmpeg@8
`-c:a aac -b:a 512k -f adts`. The native FDK test verifies each channel's dominant frequency after
warm-up, independently of its reported layout.

`kithara-fdk/tests/fixtures/layout-8-wide.aac` adds 560/640 Hz in WAVE-wide slots,
remapped for ffmpeg cfg7 by `channelmap=map=6|7|2|3|4|5|0|1:channel_layout=7.1`
and AAC 768k/ADTS encoded. The production decoder disables native downmix. Tests assert eight WAVE
slots/types/sub-indices and channel-specific signals through the decoder factory.
The front-wide roles remain explicitly unspecified in the public layout.

`layout-{1,2,6,8}.wav` freeze the existing PCM test inputs: 4096 frames,
WAVEEXT masks 4, 3, 0x3f and 0x63f, with the same per-channel signed-16 values.
