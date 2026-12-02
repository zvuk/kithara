# kithara-effects-tests

Integration tests for the effects domain: what an equaliser or a limiter does
to audible output when a real player and host drive it. Isolated effect
behaviour is a unit test inside `kithara-effects`, not here.

## Usage

```sh
just test run --lane=effects --narrow='package(kithara-effects-tests)'
```
