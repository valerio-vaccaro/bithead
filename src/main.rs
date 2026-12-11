#![forbid(unsafe_code)]

use bithead::announce::{self, Announcer, Language, Notify};
use bithead::chain::HeaderChain;
use bithead::params::Network;
use bithead::sync::{SyncOptions, log};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

const USAGE: &str = "\
bithead - Bitcoin block header sync over the P2P protocol

USAGE:
    bithead [OPTIONS]

OPTIONS:
    -n, --network <NET>      mainnet | testnet3 (alias: testnet) | testnet4 | signet  [default: mainnet]
    -d, --datadir <DIR>      Directory for header storage                          [default: ~/.bithead]
    -c, --connect <HOST[:PORT]>
                             Only connect to this peer (repeatable). Disables DNS seeding.
    -x, --exit-on-sync       Exit once synced instead of following new blocks
    --peers <N>, --max-peers <N>
                             Max peers connected in parallel (default 8 is not a ceiling) [default: 8]
    --threads <N>            Worker threads for check and hashing             [default: cores]
    --notify <MODE>          Announce new blocks: off | sound | speech | both  [default: both]
    --lang <CODE>            Language for the spoken announcement: en, it, es, fr, de, pt,
                             ru, zh, ja, hu  [default: en]
    -h, --help               Print this help

Headers are stored as raw 80-byte records in <DIR>/<NET>/headers.dat.
";

struct Args {
    network: Network,
    datadir: PathBuf,
    connect: Vec<String>,
    exit_on_sync: bool,
    notify: Notify,
    lang: &'static Language,
    peers: usize,
    threads: usize,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        network: Network::Mainnet,
        datadir: bithead::default_datadir(),
        connect: Vec::new(),
        exit_on_sync: false,
        notify: Notify::Both,
        lang: Language::by_code("en").unwrap(),
        peers: 0,
        threads: 0,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| it.next())
                .ok_or(format!("{} requires a value", flag))
        };
        match flag.as_str() {
            "-n" | "--network" => args.network = value()?.parse()?,
            "-d" | "--datadir" => args.datadir = PathBuf::from(value()?),
            "-c" | "--connect" => args.connect.push(value()?),
            "-x" | "--exit-on-sync" => args.exit_on_sync = true,
            "--peers" | "--max-peers" => {
                args.peers = value()?
                    .parse()
                    .map_err(|_| "--peers requires a positive number".to_string())?;
                if args.peers == 0 {
                    return Err("--peers requires a positive number".into());
                }
            }
            "--threads" => {
                args.threads = value()?
                    .parse()
                    .map_err(|_| "--threads requires a positive number".to_string())?;
                if args.threads == 0 {
                    return Err("--threads requires a positive number".into());
                }
            }
            "--notify" => args.notify = value()?.parse()?,
            "--lang" => {
                let code = value()?;
                args.lang =
                    Language::by_code(&code).ok_or(format!("unsupported language '{}'", code))?;
            }
            "-h" | "--help" => {
                print!("{}", USAGE);
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument '{}'", other)),
        }
    }
    Ok(args)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {}\n\n{}", e, USAGE);
            return ExitCode::from(2);
        }
    };

    let params = args.network.params();
    log(&format!(
        "network {} (genesis {})",
        params.network, params.genesis_hash
    ));
    let chain = match HeaderChain::open_with_threads(params, &args.datadir, args.threads) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: cannot open header store: {}", e);
            return ExitCode::FAILURE;
        }
    };
    log(&format!(
        "loaded {} header(s) from {}, tip {} at height {}",
        chain.height() + 1,
        chain.path().display(),
        chain.tip_hash(),
        chain.height()
    ));

    let chain = Arc::new(Mutex::new(chain));
    if args.notify.speech() && announce::speech_engine().is_none() {
        log(
            "warning: no speech engine found (install piper, pico2wave, espeak-ng or speech-dispatcher); announcing without speech",
        );
    } else if args.notify.speech() {
        log(&format!(
            "speech voice: {}",
            announce::describe_voice(args.lang)
        ));
    }
    let opts = SyncOptions {
        exit_on_sync: args.exit_on_sync,
        peers: args.peers,
        announce: Announcer::new(args.notify, args.lang),
        ..Default::default()
    };
    match bithead::node::run(&chain, args.connect, &opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {}", e);
            ExitCode::FAILURE
        }
    }
}
