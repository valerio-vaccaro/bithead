//! Bitcoin block-header sync over the P2P protocol.
#![forbid(unsafe_code)]

pub mod announce;
pub mod chain;
pub mod encode;
pub mod hash;
pub mod header;
pub mod node;
pub mod p2p;
pub mod params;
pub mod peer;
pub mod sync;
pub mod txoutproof;
pub mod uint;

use std::ffi::OsString;
use std::path::PathBuf;

/// Default directory for downloaded header data when no `--datadir`
/// argument is given: a `.bithead` folder in the user's home directory
/// (`$HOME/.bithead`, or `$USERPROFILE/.bithead` where `HOME` is unset).
/// Falls back to a relative `.bithead` folder if no home is known.
pub fn default_datadir() -> PathBuf {
    datadir_in_home(
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .or_else(|| std::env::var_os("USERPROFILE")),
    )
}

fn datadir_in_home(home: Option<OsString>) -> PathBuf {
    match home {
        Some(h) if !h.is_empty() => PathBuf::from(h).join(".bithead"),
        _ => PathBuf::from(".bithead"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_datadir_is_bithead_in_home() {
        assert_eq!(
            datadir_in_home(Some(OsString::from("/home/tester"))),
            PathBuf::from("/home/tester/.bithead")
        );
    }

    #[test]
    fn default_datadir_without_home_is_relative_bithead() {
        assert_eq!(datadir_in_home(None), PathBuf::from(".bithead"));
        assert_eq!(
            datadir_in_home(Some(OsString::new())),
            PathBuf::from(".bithead")
        );
    }
}
