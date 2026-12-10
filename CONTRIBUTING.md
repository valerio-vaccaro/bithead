# Contributing

## Building and testing

```sh
cargo build --release                    # CLI and GUI
cargo build --release --no-default-features   # CLI only, no GUI dependencies
cargo test --release                     # full test suite
cargo fmt --all                          # format before committing
cargo clippy --all-targets               # keep it warning-free
```

The core library and CLI depend only on `sha2`. The GUI (`eframe`/`egui_plot`)
is behind the default `gui` feature; on Linux it needs the usual X11/Wayland
development libraries (for example `libxkbcommon-dev`, `libwayland-dev`,
`libx11-dev` on Debian/Ubuntu).

## Guidelines

- Keep the dependency footprint small; the sync core must stay usable without
  the GUI.
- Add a test for every behavior change, in the module it touches.
- Update `CHANGELOG.md` under `Unreleased` for user-visible changes.
- Validation logic follows Bitcoin Core's `CheckBlockHeader`,
  `ContextualCheckBlockHeader` and `GetNextWorkRequired`; say in the commit
  message when a change intentionally diverges from Core.

## Releasing

1. Update `version` in `Cargo.toml` and move the `Unreleased` changelog
   entries into a new version section with the release date.
2. Check the package: `cargo package --list` and `cargo publish --dry-run`.
3. Commit, then tag: `git tag X.Y.Z` (no `v` prefix, for example `0.0.1`) and push the tag. The release workflow
   builds the binaries and creates the GitHub release.
4. Publish the crate: `cargo publish`.
