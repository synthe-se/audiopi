//! airsink: feeds an AirPlay 2 speaker with what a sound service writes to a socket.
//!
//! ```text
//! airsink --pcm PATH --control PATH [--volume DB]
//! ```
//!
//! PATH is a socket to make, or `android:NAME`, a listening socket that Android's init made
//! for the service, with its owner, before it started it (`socket NAME stream+listen ...`).

use airsink::{Shared, Speaker, control, pcm};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixListener;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

const USAGE: &str = "usage: airsink --pcm PATH|android:NAME --control PATH|android:NAME [--volume DB]";

fn listener(place: &str) -> std::io::Result<UnixListener> {
    if let Some(name) = place.strip_prefix("android:") {
        // init says where it left the socket in the environment
        let fd = std::env::var(format!("ANDROID_SOCKET_{name}"))
            .ok()
            .and_then(|fd| fd.parse().ok())
            .ok_or_else(|| std::io::Error::other(format!("init made no socket {name:?} for this service")))?;
        // SAFETY: init opened this descriptor for this process alone, and nothing else here owns it.
        return Ok(unsafe { UnixListener::from_raw_fd(fd) });
    }
    // One left by a run that was killed would refuse the name
    let _ = std::fs::remove_file(place);
    UnixListener::bind(place)
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (mut pcm_at, mut control_at, mut volume_db) = (None, None, -15.0_f32);
    while let Some(arg) = args.next() {
        let value = args.next();
        match (arg.as_str(), value) {
            ("--pcm", Some(v)) => pcm_at = Some(v),
            ("--control", Some(v)) => control_at = Some(v),
            ("--volume", Some(v)) if v.parse::<f32>().is_ok_and(|db| (-30.0..=0.0).contains(&db)) => {
                volume_db = v.parse().unwrap_or(volume_db);
            }
            _ => {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let (Some(pcm_at), Some(control_at)) = (pcm_at, control_at) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let (pcm_socket, control_socket) = match (listener(&pcm_at), listener(&control_at)) {
        (Ok(p), Ok(c)) => (p, c),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("airsink: {e}");
            return ExitCode::FAILURE;
        }
    };
    let shared: Shared = Arc::new(Mutex::new(Speaker::default()));

    let for_control = Arc::clone(&shared);
    std::thread::spawn(move || {
        for stream in control_socket.incoming().flatten() {
            let shared = Arc::clone(&for_control);
            // Each its own thread: opening a speaker takes seconds, and a question must not wait for it
            std::thread::spawn(move || {
                if let Err(e) = control::serve(&shared, stream, volume_db) {
                    eprintln!("airsink: control: {e}");
                }
            });
        }
    });

    // One writer at a time, as a sound card has: the next one waits for this one to close
    for stream in pcm_socket.incoming().flatten() {
        match pcm::serve(&shared, stream, true) {
            Ok(served) => eprintln!("airsink: {} packets played, {} dropped", served.played, served.dropped),
            Err(e) => eprintln!("airsink: pcm: {e}"),
        }
    }
    ExitCode::SUCCESS
}
