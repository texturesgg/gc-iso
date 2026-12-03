# gc-iso C99 / C++17 ABI

Drop-in C99 / C++17 bindings (`gc_iso.h`) providing the Dolphin SDK `DVD*`
async/sync runtime, case-insensitive FST with runtime file overlays, and
thread-safe synchronous disc I/O (`gc_dvd_*`) across `.iso`/`.gcm` and
compressed disc images (`.ciso`, `.gcz`, `.rvz`, `.wia`, `.wbfs`).

## Build from source

```sh
cargo build --release --locked -p gc-iso-c
```

To build without `nod` / compressed disc dependencies (raw `.iso`/`.gcm` only):

```sh
cargo build --release --locked -p gc-iso-c --no-default-features
```

Produces `target/release/libgc_iso.{a,so,dylib}` (or `gc_iso.{lib,dll}` on
Windows) alongside `include/gc_iso.h`.
