# Security policy

## Supported versions

Only the latest release is supported with security fixes.

## Reporting a vulnerability

Please do not open a public issue for a security problem. Report it privately
to the maintainers through the repository's security advisory page
("Security" tab, "Report a vulnerability") once the project is hosted, or by
email to the address in the crate's maintainer profile.

Include the affected version, the network (mainnet, testnet3, testnet4 or
signet), and a way to reproduce the problem: a header, a peer address, or the
exact sequence of messages. Problems that need a malicious peer are in scope:
header validation follows Bitcoin Core, so a peer must never be able to make
bithead accept an invalid chain, corrupt the header store, or crash the node.

## Scope notes

bithead validates block headers only. It does not validate transactions or
signet block signatures, and it uses no checkpoints: during initial sync a
malicious peer could feed a long low-work fork, which is replaced once an
honest peer serves more work. See the README for the exact rules checked.
