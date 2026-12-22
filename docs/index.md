# BitHead

Bitcoin block-header sync over the P2P protocol, written in Rust. BitHead
connects to Bitcoin nodes, downloads block headers, validates them with the
same rules as Bitcoin Core (proof of work, difficulty retargets, timestamp
and version rules), stores them locally, and follows new blocks as they
arrive. It ships as a command-line tool (`bithead`) and a desktop GUI
(`bithead-gui`).

Supported networks: **mainnet**, **testnet3**, **testnet4**, **signet**.

The core library and CLI depend only on `sha2`; the optional GUI uses
`eframe`/`egui_plot`.

## Install

### Prebuilt release binaries

Every [GitHub release](https://github.com/valerio-vaccaro/bithead/releases)
attaches archives for Linux x86_64 (built on Debian 13, glibc 2.41), macOS and
Windows x86_64 (a `.zip`), each
containing the `bithead` and `bithead-gui` binaries plus the README,
changelog and license. Download the archive for your platform, verify its
checksum, extract it, and put the two binaries somewhere on your `PATH`:

```sh
tar -xzf bithead-0.0.3-linux-x86_64.tar.gz
sha256sum -c bithead-0.0.3-linux-x86_64.tar.gz.sha256
mkdir -p ~/.local/bin
cp bithead-0.0.3-linux-x86_64/bithead bithead-0.0.3-linux-x86_64/bithead-gui ~/.local/bin/
```

### From crates.io

Once published:

```sh
cargo install bithead                       # CLI and GUI binaries
cargo install bithead --no-default-features # CLI only, no GUI dependencies
```

### From source

Requires Rust 1.85 or newer. On Linux the GUI needs the usual X11/Wayland
development libraries (for example `libxkbcommon-dev`, `libwayland-dev`,
`libx11-dev`, `libxcb1-dev` on Debian/Ubuntu):

```sh
git clone https://github.com/valerio-vaccaro/bithead.git
cd bithead
cargo build --release
```

This produces `target/release/bithead` and `target/release/bithead-gui`.
To build only the CLI without the GUI dependencies:
`cargo build --release --no-default-features`.

## Quick start

```sh
./target/release/bithead --network testnet4            # sync, then follow new blocks
./target/release/bithead -n signet --exit-on-sync      # sync and exit
./target/release/bithead -n mainnet -c 127.0.0.1       # use only a specific peer
cargo run --release --bin bithead-gui                  # launch the GUI
```

Headers are stored in the data directory — `~/.bithead` by default, or the
directory given with `-d`/`--datadir` — as raw 80-byte records in
`<datadir>/<network>/headers.dat` (the header at height `h` lives at offset
`h * 80`). On startup the file is fully re-validated; a corrupt tail is
discarded.

## The interface

Launch `bithead-gui` and sync starts automatically once the header store
has loaded. The window is laid out as follows:

- **Top bar** — network selector; data directory (default `~/.bithead`);
  **Max peers**, the maximum number of nodes connected at once (default 8,
  settable higher, up to a 256-peer safety cap); **Sound** and **Speech**
  checkboxes for new-block announcements, with a language selector for
  speech; and the **Stop sync** / **Start sync** button. Connections use the
  network's DNS seeds. The BitHead name and version are shown at the top
  left.
- **Status row** — sync phase, current height and tip time, connected
  node count, and a progress bar while catching up.
- **Log panel** — scrolling log of connections, sync progress and warnings.
- **Latest headers list** — the most recent 100 headers; **Follow tip**
  keeps the header view on the newest block.

![Header tab](screenshots/01-header.png)

### Header tab

Look up a block by height, by its hash, or by typing `tip`, then use
**Prev**/**Next** to walk the chain. The details show the block hash (with a
copy button), confirmations, previous and next block links, Merkle root,
time, version and BIP9 signalling bits, nBits, target, difficulty, nonce,
cumulative chain work, and the raw 80-byte header (with a copy button).

### TxOutProof tab

Paste a `txoutproof` hex string — for example from Bitcoin Core's
`gettxoutproof` RPC — or a full `merkleblock` (header plus proof), by
clicking the field and pressing Ctrl+V, or with the **Paste** button, then
press **Parse and validate**. The **Fill genesis example** button loads a
valid proof for the current network's genesis block.

The proof is decomposed in colour so each part is easy to follow:

- **Transaction count** (blue) — total transactions in the block.
- **Hashes** (amber) — the Merkle nodes supplied by the prover.
- **Flag bits** (violet) — one bit per visited tree node: 1 means "expand
  this subtree", 0 means "take the next supplied hash".

Below that, the partial Merkle tree is rebuilt node by node:

- **Matched tx** (green) — a transaction proven included in the block.
- **Supplied hash** (amber) — a hash taken directly from the proof.
- **Internal node** (blue) — a hash recomputed from its children.

The **Validation calculation** section then shows every recomputation,
`sha256d(left || right) = result`, children first (hover a shortened hash
to see it in full), followed by the root comparison: computed root versus
the header root and versus the matching block in the current chain.
Finally you get the list of proven transactions and a verdict — VALID when
the recomputed Merkle root equals a header in your current chain, with the
block height and confirmation count, or an explanation of why not (wrong
network, malformed proof, block not synced yet, and so on).

![TxOutProof tab](screenshots/02-txoutproof.png)

### Charts tab

Estimated from the stored headers: difficulty (linear or log₁₀ scale), average
block interval, estimated hashrate, retarget change, cumulative work and
blocks per day. Grey vertical lines mark 1 January of each year. Charts
fill the available window space and share their x-axis (height).

- Left-drag a rectangle to zoom into that area on the x-axis (uncheck
  **Left-drag zooms into an area** to pan instead; right-drag then zooms).
  The y-axis always rescales to the visible data. Double-click or
  **Reset zoom** to return.
- Click a point on the difficulty chart to open that block.
- **Export CSV** writes `difficulty.csv`, `block_interval.csv`,
  `hashrate.csv`, `retarget.csv`, `cumulative_work.csv`,
  `blocks_per_day.csv` and `years.csv` to `<datadir>/<network>-charts/`.

![Charts tab](screenshots/03-charts.png)

![Charts tab, lower charts](screenshots/04-charts-lower.png)

### Peers tab

Every node seen this run, connected ones first: address, status
(connecting, syncing, synced, disconnected), client version (for example
`/Satoshi:28.0/`), protocol version, advertised height, headers received,
connection age, last-seen time and disconnect error. A node that serves a
valid branch splitting 10 or more blocks below our tip is marked
**not correct (fork)** in red and ignored for the rest of the run, but only
when at least 2 other connected nodes support our chain at our tip; its
slot is then given to another node.

![Peers tab](screenshots/05-peers.png)

## CLI options

The `bithead` command-line tool takes the same choices as the GUI:

| Option | Description |
|---|---|
| `-n, --network` | `mainnet`, `testnet3` (`testnet`), `testnet4`, `signet` (default `mainnet`) |
| `-d, --datadir` | storage directory (default `~/.bithead`) |
| `-c, --connect` | `HOST[:PORT]`, repeatable; disables DNS seeding |
| `-x, --exit-on-sync` | exit once the peer has no more headers |
| `--peers <N>`, `--max-peers <N>` | max peers connected in parallel (default `8`, not a ceiling; with `-c`, at most one per given host) |
| `--threads <N>` | worker threads for the startup check and batch hashing (default: CPU cores) |
| `--notify <MODE>` | new-block announcements: `off`, `sound`, `speech`, `both` (default `both`) |
| `--lang <CODE>` | language for spoken announcements: `en`, `it`, `es`, `fr`, `de`, `pt`, `ru`, `zh`, `ja`, `hu` |

The GUI accepts `-d/--datadir`, `--peers/--max-peers`, `--tab` and
`--txproof` on the command line as well, and `--screenshot <path.png>`
(with `--screenshot-delay` and `--screenshot-scroll`) saves a PNG of the
window after loading and exits.

Sync holds up to the configured number of peers open at once. They race on
the same tip, so the fastest node's batch wins and slower copies are
skipped as duplicates. Hashing runs outside the chain lock on
`--threads` workers, so peers do not serialize behind each other. Writes
are flushed to disk every 32768 headers, when sync completes and on
shutdown, instead of an `fsync` per batch; a crash loses at most that
unflushed tail, which the next startup check discards.

For speech, the most natural voice available is used automatically (Piper,
then pico2wave, espeak-ng/espeak, or speech-dispatcher/`say`). Sound goes
through `pw-play`, `paplay` or `aplay`. See the main
[README](https://github.com/valerio-vaccaro/bithead/blob/main/README.md#block-announcements)
for details.

## What is validated

Ported from Bitcoin Core's `CheckBlockHeader` / `ContextualCheckBlockHeader`
/ `GetNextWorkRequired`:

- proof of work against `nBits`, and `nBits` within the network's PoW limit
- difficulty retargeting every 2016 blocks (including Core's off-by-one window)
- testnet3/testnet4 20-minute minimum-difficulty rule and the walk-back rule
- testnet4 BIP94: retarget from the first block of the period, and the
  time-warp rule on period boundaries
- timestamp greater than median-time-past of the last 11 blocks, and less
  than now + 2h
- minimum block version after BIP34/BIP66/BIP65 activation
- best chain = most cumulative work; reorganizations are handled

Not checked (impossible from headers alone): signet block signatures,
transaction contents. There are no checkpoints, so a malicious peer could
feed a long low-work fork during initial sync; it will be replaced once an
honest peer serves more work.

## Source and contributions

Source, issues and releases live at
<https://github.com/valerio-vaccaro/bithead>. See
[CONTRIBUTING.md](https://github.com/valerio-vaccaro/bithead/blob/main/CONTRIBUTING.md)
for how to build, test and contribute. The project is released under the
MIT license; see [LICENSE-MIT](https://github.com/valerio-vaccaro/bithead/blob/main/LICENSE-MIT).
