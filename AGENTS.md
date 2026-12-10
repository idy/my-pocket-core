# My Pocket Core

Shared pure-Rust core crate for `idy/my-pocket-vocabulary` and `idy/my-pocket-library`.

## Scope

- Keep this crate free of raylib, UI, GStreamer, PDFium, and platform media bridges.
- Online catalogues come from `https://pocketlibrary.cc/<project>/pocket-dir.json` and store downloaded content inside `$GIZLET_SAVE_DIR/library/...`. Do not re-add TF2 mountinfo scanning or arbitrary local library paths here unless explicitly planned.
- Keep `file://` URL support strictly gated behind `#[cfg(any(test, feature = "test-file-urls"))]` so production binaries never accept local filesystem URLs.
- Keep `Cargo.lock` committed so CI's `--locked` checks stay reproducible.

## Checks

Run before every commit:

```sh
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```
