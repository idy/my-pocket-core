# My Pocket Core

Shared pure-Rust core crate for `idy/my-pocket-vocabulary` and `idy/my-pocket-library`.

## Scope

- Keep this crate free of raylib, UI, GStreamer, PDFium, and platform media bridges.
- Official catalogues from `https://pocketlibrary.cc/<project>/pocket-dir.json` use `content_dir` and `library_root` to store downloads under `$GIZLET_SHARED_DIR/library/...` when available. Custom catalogues, unverified legacy data, and profile state stay private under `$GIZLET_SAVE_DIR`. Do not re-add TF2 mountinfo scanning or arbitrary local library paths.
- On brokered Gizlet OS, migrate through `gizlet shared migrate` and submit shared downloads through `gizlet download` off the UI thread. Keep sync and the desktop/legacy fallback in-process. Never retry a submitted job through the local backend after an IPC error. Both backends must use `catalog::episode_stamp`.
- Keep `file://` URL support strictly gated behind `#[cfg(any(test, feature = "test-file-urls"))]` so production binaries never accept local filesystem URLs.
- Keep `Cargo.lock` committed so CI's `--locked` checks stay reproducible.

## Checks

Run before every commit:

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```
