//! airsend: an AirPlay 2 sender, for now from the command line.
//!
//! ```text
//! airsend HOST[:PORT] [--file FILE.wav | --tone HZ] [--seconds N] [--volume DB] [--latency MS] [--name NAME] [-v]
//! ```
//!
//! HOST is a receiver: `audiopi.local`, an address, a Mac with AirPlay Receiver on.

use airsend::session::{self, DEFAULT_LATENCY, RATE, Session};
use airsend::{alac, source};
use std::net::{SocketAddr, ToSocketAddrs};
use std::process::ExitCode;
use std::time::{Duration, Instant};

const USAGE: &str = "usage: airsend HOST[:PORT] [--file FILE.wav | --tone HZ] [--seconds N] [--volume DB] [--latency MS] [--name NAME] [-v]";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut host = None;
    let (mut file, mut tone, mut secs) = (None, 440.0_f32, 10_u32);
    let mut opts = session::Options { name: "airsend".into(), volume_db: -15.0, latency: DEFAULT_LATENCY };
    let mut verbose = false;
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        let r: Result<(), String> = match arg.as_str() {
            "--file" => value().map(|v| file = Some(v)),
            "--tone" => value().and_then(|v| v.parse().map_err(|_| "bad --tone".into())).map(|v| tone = v),
            "--seconds" => {
                value().and_then(|v| v.parse().map_err(|_| "bad --seconds".into())).map(|v| secs = v)
            }
            "--volume" => {
                value().and_then(|v| v.parse().map_err(|_| "bad --volume".into())).map(|v| opts.volume_db = v)
            }
            "--name" => value().map(|v| opts.name = v),
            "--latency" => value()
                .and_then(|v| v.parse::<u32>().map_err(|_| "bad --latency".into()))
                .map(|ms| opts.latency = ms.saturating_mul(RATE) / 1000),
            "-v" | "--verbose" => {
                verbose = true;
                Ok(())
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            _ if host.is_none() && !arg.starts_with('-') => {
                host = Some(arg);
                Ok(())
            }
            _ => Err(format!("unknown argument {arg:?}")),
        };
        if let Err(e) = r {
            eprintln!("airsend: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    }
    let Some(host) = host else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let target = if host.contains(':') { host } else { format!("{host}:7000") };
    let addr: Option<SocketAddr> =
        target.to_socket_addrs().ok().and_then(|mut a| a.find(SocketAddr::is_ipv4).or_else(|| a.next()));
    let Some(addr) = addr else {
        eprintln!("airsend: cannot resolve {target}");
        return ExitCode::FAILURE;
    };
    let source: Box<dyn source::Source> = match file {
        Some(path) => match source::Wav::open(path.as_ref()) {
            Ok(w) => Box::new(w),
            Err(e) => {
                eprintln!("airsend: {path}: {e}");
                return ExitCode::FAILURE;
            }
        },
        None => Box::new(source::Tone::new(tone, secs)),
    };
    match play(addr, source, &opts, verbose) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("airsend: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Streams `source` in real time: a packet's worth at a time, paced on the wall clock.
fn play(
    addr: SocketAddr,
    mut source: Box<dyn source::Source>,
    opts: &session::Options,
    verbose: bool,
) -> std::io::Result<()> {
    let mut session = Session::open(addr, opts)?;
    if verbose {
        let r = &session.receiver;
        eprintln!("airsend: {} ({}), features {:#x}: streaming", r.name, r.model, r.features);
    }
    let start = Instant::now();
    let mut sent = 0u64;
    let mut pcm = vec![0i16; alac::FRAMES * 2];
    loop {
        let n = source.fill(&mut pcm)?;
        if n == 0 {
            break;
        }
        session.push(&pcm[..n])?;
        sent += (n / 2) as u64;
        let due = start + Duration::from_nanos(sent * 1_000_000_000 / u64::from(RATE));
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
    if verbose {
        let ms = |frames: u64| frames * 1000 / u64::from(RATE);
        eprintln!("airsend: {} ms sent, {} ms still to play", ms(sent), ms(u64::from(opts.latency)));
    }
    session.finish()
}
