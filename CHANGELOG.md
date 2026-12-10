# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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

[Unreleased]: https://github.com/valerio-vaccaro/bithead/compare/0.0.1...HEAD
[0.0.1]: https://github.com/valerio-vaccaro/bithead/releases/tag/0.0.1
