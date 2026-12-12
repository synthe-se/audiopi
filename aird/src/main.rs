//! aird: an AirPlay 2 audio receiver for audiopi (Raspberry Pi 1 + HiFiBerry Amp2).
//!
//! ```text
//! aird [run] [--name NAME] [--iface IFACE] [--key PATH] [--card N] [-v]
//! aird tone [HZ] [SECONDS] [--card N]
//! ```
//!
//! One static binary: mDNS, RTSP, pairing, PTP, decoding and the ALSA output are all here.

#![cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "the audio output is Linux-only; other hosts build to run the tests")
)]

mod airplay;
mod audio;
mod clock;
mod identity;
mod log;
mod net;
mod sync;

use std::path::PathBuf;
use std::process::ExitCode;

struct Options {
    name: String,
    /// None: the default route's
    iface: Option<String>,
    key: PathBuf,
    card: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self { name: "audiopi".into(), iface: None, key: PathBuf::from("/var/lib/aird/key"), card: 0 }
    }
}

const USAGE: &str = "usage: aird [run] [--name NAME] [--iface IFACE] [--key PATH] [--card N] [-v]
       aird tone [HZ] [SECONDS] [--card N]";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1).peekable();
    let tone = args.next_if(|a| a == "tone").is_some();
    if !tone {
        args.next_if(|a| a == "run");
    }
    let mut opts = Options::default();
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = |what: &str| args.next().ok_or_else(|| format!("{arg} needs {what}"));
        let r = match arg.as_str() {
            "--name" => value("a name").map(|v| opts.name = v),
            "--iface" => value("an interface").map(|v| opts.iface = Some(v)),
            "--key" => value("a path").map(|v| opts.key = v.into()),
            "--card" => value("a card number")
                .and_then(|v| v.parse().map_err(|_| format!("bad card number {v:?}")))
                .map(|v| opts.card = v),
            "-v" | "--verbose" => {
                log::set_verbose(true);
                Ok(())
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            _ if tone && !arg.starts_with('-') => {
                positional.push(arg);
                Ok(())
            }
            _ => Err(format!("unknown argument {arg:?}")),
        };
        if let Err(e) = r {
            eprintln!("aird: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    }

    let result = if tone {
        let hz = positional.first().and_then(|s| s.parse().ok()).unwrap_or(440.0);
        let secs = positional.get(1).and_then(|s| s.parse().ok()).unwrap_or(2.0);
        audio::tone(opts.card, hz, secs)
    } else {
        airplay::run(&opts.name, opts.iface.as_deref(), &opts.key, opts.card)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("aird: {e}");
            ExitCode::FAILURE
        }
    }
}
