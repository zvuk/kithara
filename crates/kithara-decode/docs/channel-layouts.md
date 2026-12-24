# Decoded channel layouts

`AudioSpec::layout` describes PCM, independently of container counts. Symphonia
uses WAVE order and normalizes custom labels during conversion. Discrete,
ambisonic, or unrepresentable roles retain native order as
`ChannelLayout::unspecified(count)`. FDK reads actual decoded types and
sub-indices and validates WAVE output order.

Apple queries negotiated AudioConverter labels, expands tags and bitmaps, and
requests canonical order. Unavailable layouts stay unspecified. FormatList
source tags establish no PCM roles.

Android validates output mask and count on every format event. Positional masks
follow AudioFormat bit order. FLAC retains its defined mono and stereo
assignments when the output mask is absent. Other absent, index, or unsupported
roles stay unspecified.

Malformed declarations are typed errors. Native order requires device
conformance. Host mapping tests do not qualify device support.

WebCodecs AudioData has count, rate, and format without roles. It writes
unspecified layouts even for six or eight channels, without guessing from
counts or containers.

Same-count layout changes are format changes. Rate-only SRC retains layout and
flushes prior-format PCM before the next format. PCM offers copy signal-owned
metadata.

See the [kithara-decode README](../README.md) and
[crate contracts](https://github.com/zvuk/kithara/wiki/kithara-decode).
