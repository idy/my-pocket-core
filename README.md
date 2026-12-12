# My Pocket Core

Shared pure-Rust core library for [My Pocket Vocabulary](https://github.com/idy/my-pocket-vocabulary) and [My Pocket Library](https://github.com/idy/my-pocket-library). Zero UI or raylib dependencies.

## Modules

| Module | Purpose |
| --- | --- |
| `catalog` | `pocket-dir.json` v1 sync from `https://pocketlibrary.cc/<project>/pocket-dir.json`, SHA-256 verified downloads, streaming `.tar.gz` pack unpacking, atomic `.pocket-previous` settling, disk-space checks, and background `Downloads` worker queue |
| `lib.rs` | Profile `save_dir()`, `library_root()` / `ensure_library_root()`, Unix timestamps, and cross-platform atomic `replace_file()` (Windows `MoveFileExW` / Unix `rename`) |
| `power` | Gizlet OS `/run/gizlet/power.sock` hold & event client |
| `volume` | Non-blocking background-thread ALSA `amixer` volume control with tap coalescing |
| `natural` | Case-insensitive natural ordering (`2` before `10`) |
| `images` | JPEG/PNG decoding, scaling (`load`, `load_cover`, `fit_within`), and atomic `save_png` |

## Usage

Depend on a pinned git tag:

```toml
[dependencies]
my-pocket-core = { git = "https://github.com/idy/my-pocket-core", tag = "v0.2.0" }

[dev-dependencies]
my-pocket-core = { git = "https://github.com/idy/my-pocket-core", tag = "v0.2.0", features = ["test-file-urls"] }
```

Production builds allow HTTP(S) downloads in process. The Gizlet download service requires HTTPS. `file://` URLs are gated behind `#[cfg(any(test, feature = "test-file-urls"))]` for local tests.

### Shared libraries

Keep settings, progress and history under `save_dir()`. Use the exact resolved catalogue URL to choose the content base before opening the library or starting downloads. For Vocabulary use `Some("lingo")` and `my-pocket-vocabulary` in the following example.

```rust
use my_pocket_core::{catalog, content_dir, ensure_library_root, save_dir};

let save = save_dir();
let subdir = None;
let official = url == catalog::default_catalog_url("my-pocket-library");
let content = content_dir(&save, subdir, official)?;
let root = ensure_library_root(&content, subdir)?;
let downloads = catalog::Downloads::start_for_root::<DirExtra, catalog::Empty>(policy, &root);
```

`shared_dir()` reads the optional `GIZLET_SHARED_DIR`. Official libraries and public caches use that base when available. Custom catalogues and older launchers use the profile directory. Migration checks `.pocket-sync.json` before moving anything from the profile. Unverified data stays private. A first library moves by rename. Later profiles add missing content while preserving conflicting editions. On Gizlet OS the broker performs the initial move via `gizlet shared migrate` and reports any staged import so an interrupted merge can resume.

### Downloads

On Linux with `GIZLET_BROKER` and a shared app library, the worker checks `gizlet download capabilities --json` through `GIZLET_CLI` or `gizlet` on `PATH`. Protocol v1 accepts file, episode bundle and collection archive requests on stdin. A persistent `download watch --json` observer restores active and queued work on launch and reconnects on interruption. `Downloads::status()` reads in-memory progress and drains new failures. Accepted jobs continue after the app exits.

Catalogue sync, private libraries, desktop platforms and launchers without v1 use the local worker. After a submission error the client reports the failure without starting a second download. Both backends write the same `.pocket-installed` stamp.

## Develop

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --all-targets --features test-file-urls -- -D warnings
```

## License

MIT, see [LICENSE](LICENSE).
