# gc-iso

Standalone MIT-licensed Rust + C99/C++17 library for reading and patching GameCube (`.iso`/`.gcm`) and compressed GameCube/Wii disc images (`.ciso`, `.gcz`, `.rvz`, `.wia`, `.wbfs`), with a case-insensitive runtime FST + file overlay tree and full Dolphin SDK `DVD*` C99 async ABI.

## Features

| Feature | Default | Dependencies | What it provides |
|---|---|---|---|
| *(default)* | yes | `thiserror` only (zero C deps) | `Disc`, `DiscHeader`, `FstEntry`, `replace_file` — 100% backwards-compatible with `gc-iso 0.2.x` |
| `dvd` | no | pure Rust (zero extra deps) | `OverlayFst`, `DvdDisc`, `open_disc`, `DiskId`, `OverlaySpec`, thread-safe `read_file_sync`, `list_files`, `apply_overlays`, `dol_bytes` on raw `.iso`/`.gcm` |
| `compressed` | no | `nod` (crates.io, implies `dvd`) | `CompressedDisc` & unified `DiscReader` for `.ciso`, `.gcz`, `.rvz`, `.wia`, `.wbfs`, `.iso`, `.gcm`, and Wii discs |
| `c-api` | no | pure Rust (implies `dvd`) | Full Dolphin SDK `DVD*` C99 async/sync ABI + `gc_dvd_*` host API, `C_HEADER`, and `export_c_api!()` macro |

## Quick start

### Raw GCM/ISO reading & in-place file replacement (default, zero C deps)

```rust,no_run
let mut disc = gc_iso::Disc::open("melee.iso")?;
assert_eq!(disc.header().game_id, "GALE01");
let costume = disc.read("PlFcNr.dat")?;

gc_iso::replace_file("melee.iso", "PlFcNr.dat", &costume)?;
# Ok::<(), gc_iso::Error>(())
```

### Runtime FST with file overlays & thread-safe sync reads (`dvd` / `compressed`)

```rust,no_run
# #[cfg(feature = "dvd")]
# fn example() -> gc_iso::Result<()> {
use std::path::PathBuf;
use gc_iso::{OverlaySpec, open_disc};

let disc = open_disc("melee.rvz")?; // .iso/.gcm with `dvd`; compressed formats with `compressed`
disc.apply_overlays(&[OverlaySpec {
    disc_path: "/PlFxNr.dat".into(),
    host_path: PathBuf::from("mods/fox.dat"),
    size: 262_144,
}]);

let files = disc.list_files();
let bytes = disc.read_file_sync("/plfxnr.dat")?;
let dol = disc.dol_bytes();
# let _ = (files, bytes, dol);
# Ok(())
# }
```

### C99 / C++17 ABI (`bindings/c` or `export_c_api!()`)

Include [`include/gc_iso.h`](include/gc_iso.h) and link `libgc_iso` (or invoke `gc_iso::export_c_api!()` from your Rust host's single `staticlib`). All boolean values in `gc_iso.h` use explicit `int` (`0`/`1`) so hosts compiled with `-Dbool=int` never hit ABI mismatches, and all async callbacks (`DVDReadAsyncPrio`, `DVDCancelAsync`, `DVDCancelAllAsync`, `DVDReadDiskID`, `DVDInquiryAsync`, etc.) are deferred cleanly to `gc_dvd_deliver()`.

## License

MIT — see [LICENSE](LICENSE).
