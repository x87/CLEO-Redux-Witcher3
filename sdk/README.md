# CLEO Redux SDK

`cleo_redux64.lib` is a [pre-built](https://github.com/cleolibrary/CLEO-Redux/tree/master/SDK) import library for `cleo_redux64.asi`. Use the crate [cleo_redux_sdk](https://crates.io/crates/cleo_redux_sdk) for Rust bindings and add the following configuration in config.toml for the linker to discover this file:

```toml
[target.x86_64-pc-windows-msvc]
rustflags = [
    "-C", "target-feature=+crt-static",
    "-L", "sdk",
]
```
