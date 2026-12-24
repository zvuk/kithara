# Android ELF runtime fixtures

Built with NDK 29.0.14206865, API 24 clang (`main.c` + empty `libtest-contract.rlib`; `context.so` adds `bridge.c` with `-shared`, `executable.so` keeps `-pie`).

```sh
llvm-ar rc libtest-contract.rlib
aarch64-linux-android24-clang -fPIC -c android/native-test/native/bridge.c -o bridge.o
aarch64-linux-android24-clang main.c libtest-contract.rlib -shared bridge.o -o context.so
aarch64-linux-android24-clang main.c libtest-contract.rlib -pie -o executable.so
```
