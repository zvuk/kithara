# kithara-dsp-tests

Integration tests check `kithara-dsp` kernels against scalar helpers owned by
other crates. Kernels matching `kithara-signal` are tested here because
`kithara-dsp` cannot import it. Kernel-to-oracle parity inside the crate stays
in `kithara-dsp` tests. The `dsp` lane runs both.

## Usage

```sh
just test run --lane=dsp --narrow='package(kithara-dsp-tests)'
```
