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
my-pocket-core = { git = "https://github.com/idy/my-pocket-core", tag = "v0.1.0" }

[dev-dependencies]
my-pocket-core = { git = "https://github.com/idy/my-pocket-core", tag = "v0.1.0", features = ["test-file-urls"] }
```

Production builds only allow HTTP(S) catalogue downloads; `file://` URLs are gated behind `#[cfg(any(test, feature = "test-file-urls"))]`.

## Develop

```sh
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

## License

MIT, see [LICENSE](LICENSE).
