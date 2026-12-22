# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.0.3] - 2026-12-22

### Added

- Windows x86_64 release binaries (`.zip`), with the C runtime linked
  statically; CI also tests on Windows

### Changed

- Linux release binaries are built on Debian 13 (glibc 2.41), and the release
  fails if they need a newer glibc
- The GUI no longer opens a console window on Windows in release builds

## [0.0.2] - 2026-12-11

### Added

- GUI TxOutProof tab (before Charts): decomposes a `txoutproof` hex input
  by field in different colours, rebuilds its partial Merkle tree, lists
  the proven transactions, and validates the recomputed Merkle root
  against the current chain. Full `merkleblock` inputs (header + proof)
  are accepted too, with the header checked against the proof.

### Changed

- Default data directory is now `~/.bithead` (a `.bithead` folder in the
  home directory) instead of `./data`, unless `-d`/`--datadir` is given.
  The GUI follows the same default and also accepts `-d`/`--datadir`.
- The maximum number of simultaneous peers is now settable above the
  default of 8 (`--max-peers`, alias of `--peers`, in the CLI and a
  "Max peers" field in the GUI), up to a 256-peer safety cap instead of
  the previous silent 64-peer clamp. The GUI window now shows "BitHead".
- Removed the GUI "Connect to" field (the GUI now always uses the DNS
  seeds) and replaced the announcement mode dropdown with separate Sound
  and Speech checkboxes.
- Tab contents now stretch over all available space: chart size follows
  the window, and the Header, Peers and TxOutProof tables span the full
  width. The TxOutProof field also accepts paste (Ctrl+V) without first
  clicking into it, via a Paste button and paste-event handling.

### Security

- Upgraded the GUI stack (eframe 0.33 to 0.38, egui_plot 0.34 to 0.39) to
  drop the unmaintained `ttf-parser` crate (RUSTSEC-2026-0192) in favour of
  `skrifa`. The lockfile now has no known vulnerabilities.
- Added `#![forbid(unsafe_code)]` to all three crates and a RustSec
  dependency-audit job to CI.

## [0.0.1] - 2026-12-10

### Added

- Bitcoin block-header sync over the P2P protocol for mainnet, testnet3,
  testnet4 and signet, with full header validation ported from Bitcoin Core
  (proof of work, difficulty retargeting, testnet minimum-difficulty and
  BIP94 rules, median-time-past and version rules) and best-chain selection
  by cumulative work, including reorgs.
- Parallel sync from up to 8 peers at once (`--peers`), with header hashing
  spread over all CPU cores (`--threads`), and a parallel startup check of
  the stored headers.
- Peers that serve a branch splitting 10 or more blocks below the tip are
  marked as following a fork and ignored, when at least 2 other peers support
  the best chain.
- CLI (`bithead`) with `--network`, `--datadir`, `--connect`, `--exit-on-sync`,
  `--peers`, `--threads`, and spoken or chime block announcements (`--notify`,
  `--lang`).
- Desktop GUI (`bithead-gui`) that starts syncing on launch, with a header
  explorer, a Peers tab listing every connected node's client version,
  protocol, status and height, and a Charts tab (difficulty, block interval,
  hashrate, retarget change, cumulative work, blocks per day) with yearly
  separators, x-axis area zoom with automatic y scaling, and CSV export.
- Headers stored as raw 80-byte records in `<datadir>/<network>/headers.dat`,
  fully re-validated on startup; a corrupt tail is discarded.

[Unreleased]: https://github.com/valerio-vaccaro/bithead/compare/0.0.3...HEAD
[0.0.3]: https://github.com/valerio-vaccaro/bithead/compare/0.0.2...0.0.3
[0.0.2]: https://github.com/valerio-vaccaro/bithead/compare/0.0.1...0.0.2
[0.0.1]: https://github.com/valerio-vaccaro/bithead/releases/tag/0.0.1
