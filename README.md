# bithead

Bitcoin block-header sync over the P2P protocol, written in Rust. The core
library and CLI depend only on `sha2`; the optional GUI uses `eframe`/`egui_plot`.

Supported networks: **mainnet**, **testnet3**, **testnet4**, **signet**.

## Install

From crates.io (once published):

```sh
cargo install bithead                       # CLI and GUI binaries
cargo install bithead --no-default-features # CLI only, no GUI dependencies
```

The GUI needs the usual X11/Wayland development libraries on Linux (for
example `libxkbcommon-dev`, `libwayland-dev`, `libx11-dev` on Debian/Ubuntu).
Prebuilt binaries for Linux x86_64 (built on Debian 13, glibc 2.41), macOS and
Windows x86_64 are attached to each GitHub release.

From source:

```sh
git clone https://github.com/valerio-vaccaro/bithead.git
cd bithead
cargo build --release
```

## Usage

```sh
cargo build --release
./target/release/bithead --network testnet4            # sync, then follow new blocks
./target/release/bithead -n signet --exit-on-sync      # sync and exit
./target/release/bithead -n mainnet -c 127.0.0.1       # use only a specific peer
```

### GUI

```sh
cargo run --release --bin bithead-gui
```

A desktop app (egui) to sync and explore headers:

- sync starts automatically once the header store has loaded; choose a
  network, data dir, max peers (default `8`, settable higher), and Sound /
  Speech announcements (two checkboxes), then **Stop/Start sync** with a
  live progress bar, peer info and log. Connections use the DNS seeds.
- **Header** tab: look up a block by height or hash (or `tip`) and see its hash,
  confirmations, prev/next links, merkle root, time, version and BIP9 bits, nBits,
  target, difficulty, nonce, cumulative chain work and raw 80-byte header
- **Peers** tab: every node seen this run, connected ones first, with its
  address, status (connecting, syncing, synced or disconnected), client
  version (for example `/Satoshi:28.0/`), protocol version, advertised height,
  headers received from it, connection age, last-seen time and disconnect error.
  A node that serves a valid branch splitting 10 or more blocks below our tip
  is marked **not correct (fork)** in red and ignored for the rest of the run,
  but only when at least 2 other connected nodes support our chain at our tip;
  its slot is then given to another node
- **TxOutProof** tab (before Charts): paste a `txoutproof` hex (for example
  from Bitcoin Core `gettxoutproof`) to see it split by field in different
  colours (transaction count, hashes, flag bits), the partial Merkle tree
  rebuilt node by node, the transactions it proves included, and a verdict
  from checking the recomputed Merkle root against the current chain
- **Charts** tab: difficulty (linear or log scale; click a point to open that
  block), block interval, hashrate, retarget change, cumulative work and
  blocks per day, with a grey vertical line at 1 January of each year and the
  hashrate legend on top of its chart. Zoom works on the x-axis only — left-drag
  a rectangle to zoom into that area (toggleable; otherwise left-drag pans and
  right-drag zooms) — while the y-axis scales automatically to the data visible
  in the selected area. Double-click or **Reset zoom** to return. **Export CSV**
  writes `difficulty.csv`, `block_interval.csv`, `hashrate.csv`,
  `retarget.csv`, `cumulative_work.csv`, `blocks_per_day.csv` and `years.csv`
  to `<datadir>/<network>-charts/`
- the latest 100 headers in a side list; **Follow tip** keeps the view on new blocks

The GUI is behind the default `gui` feature. To build only the CLI without the
GUI dependencies: `cargo build --release --no-default-features`.

### CLI options

| Option | Description |
|---|---|
| `-n, --network` | `mainnet`, `testnet3` (`testnet`), `testnet4`, `signet` (default `mainnet`) |
| `-d, --datadir` | storage directory (default `~/.bithead`) |
| `-c, --connect` | `HOST[:PORT]`, repeatable; disables DNS seeding |
| `-x, --exit-on-sync` | exit once the peer has no more headers |
| `--peers <N>`, `--max-peers <N>` | max peers connected in parallel (default `8`, not a ceiling; with `-c`, at most one per given host) |
| `--threads <N>` | worker threads for the startup check and batch hashing (default: CPU cores) |

Sync holds `--peers` nodes open at once. They race on the same tip, so the
fastest node's batch wins and slower copies are skipped as duplicates. Hashing
runs outside the chain lock on `--threads` workers, so peers do not serialize
behind each other. The startup check also parses, hashes and validates on all
workers; only the cumulative-work sum and the hash index stay sequential.
Writes are flushed to disk every 32768 headers, when sync completes and on
shutdown, instead of an `fsync` per 2000-header batch; a crash loses at most
that unflushed tail, which the next startup check discards.

### Block announcements

`--notify` (default `both`) plays a chime and/or speaks "new block at height N"
in the `--lang` language. Audio goes through `pw-play`, `paplay` or `aplay`.
For speech the most natural voice available is used:

1. [Piper](https://github.com/rhasspy/piper) neural voices: install `piper` and
   put a voice (`it_IT-paola-medium.onnx` + `.onnx.json`, etc.) in
   `~/.local/share/piper/voices`, or point `BITHEAD_PIPER_VOICE` to a model
   file or directory
2. `pico2wave` (en, it, es, fr, de)
3. `espeak-ng` / `espeak` (slowed down for clarity)
4. `spd-say` (speech-dispatcher), or `say` on macOS

The voice in use is logged when sync starts.

Headers are written as raw 80-byte records to `<datadir>/<network>/headers.dat`
(header at height `h` lives at offset `h * 80`). On startup the file is fully
re-validated; a corrupt tail is discarded.

## What is validated

Ported from Bitcoin Core's `CheckBlockHeader` / `ContextualCheckBlockHeader` /
`GetNextWorkRequired`:

- proof of work against `nBits`, and `nBits` within the network's PoW limit
- difficulty retargeting every 2016 blocks (including Core's off-by-one window)
- testnet3/testnet4 20-minute minimum-difficulty rule and the walk-back rule
- testnet4 BIP94: retarget from the first block of the period, and the
  time-warp rule on period boundaries
- timestamp > median-time-past of the last 11 blocks, and < now + 2h
- minimum block version after BIP34/BIP66/BIP65 activation
- best chain = most cumulative work; reorgs are handled

Not checked (impossible from headers alone): signet block signatures, transaction
contents. There are no checkpoints, so a malicious peer could feed a long low-work
fork during initial sync; it will be replaced once an honest peer serves more work.

## Layout

- `src/bin/bithead-gui.rs` – desktop GUI
- `src/node.rs` – peer discovery (DNS seeds / manual) and the multi-peer sync loop
- `src/p2p.rs` – message framing and `version`/`verack`/`ping`/`pong`/`getheaders`/`headers`/`inv`/`sendheaders`
- `src/peer.rs` – blocking TCP connection
- `src/sync.rs` – handshake and per-peer sync loop
- `src/chain.rs` – validation, best-chain selection, storage
- `src/params.rs` – per-network constants (magic, port, DNS seeds, genesis, PoW limit)
- `src/uint.rs`, `src/hash.rs`, `src/header.rs`, `src/encode.rs` – primitives
