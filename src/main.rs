#[cfg(not(target_os = "linux"))]
compile_error!("Aivor Vision v1 requires Linux");

mod capture;
mod emergency;
mod fixture;
mod keysyms;
mod server;
mod state;
mod wire;

use std::{
    io::{self, BufRead, Read},
    path::PathBuf,
};

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("aivor-vision: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<()> {
    let usage = || {
        io::Error::other(
            "usage: aivor-vision --socket PATH [--x11 DISPLAY WINDOW_XID] [--enable-actuation]",
        )
    };
    // Drive 1.1a: an order-independent, off-by-default flag. Its mere presence never
    // grants actuation to any session by itself — it only allows authorize_actuation to
    // succeed at all (see server::Service::actuation_enabled). Extracted before the
    // positional --socket/--x11 parsing below so its position in argv doesn't matter.
    let mut args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let enable_actuation =
        if let Some(position) = args.iter().position(|a| a == "--enable-actuation") {
            args.remove(position);
            true
        } else {
            false
        };
    let mut args = args.into_iter();
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--socket")) {
        return Err(usage());
    }
    let path = PathBuf::from(args.next().ok_or_else(usage)?);
    let source = match args.next() {
        None => None,
        Some(flag) if flag == "--x11" => {
            let display = args
                .next()
                .and_then(|v| v.into_string().ok())
                .ok_or_else(usage)?;
            let window = args
                .next()
                .and_then(|v| v.into_string().ok())
                .ok_or_else(usage)?;
            let id = match window.strip_prefix("0x") {
                Some(hex) => u32::from_str_radix(hex, 16),
                None => window.parse(),
            }
            .map_err(|_| usage())?;
            if args.next().is_some() {
                return Err(usage());
            }
            Some((display, id))
        }
        _ => return Err(usage()),
    };
    // Read a newline-terminated, bounded token from an inherited pipe. Never
    // accept it as argv, environment or a path controlled by the requester.
    let mut line = Vec::new();
    io::stdin().lock().take(65).read_until(b'\n', &mut line)?;
    if line.len() != 65 || line.pop() != Some(b'\n') || !line.iter().all(u8::is_ascii_hexdigit) {
        return Err(io::Error::other(
            "stdin must supply a 64-digit hexadecimal control token followed by newline",
        ));
    }
    let mut secret = [0; 64];
    secret.copy_from_slice(&line);
    drop(line);
    // Drive 1.1c: the emergency monitor needs its OWN, independent X11 connection to the
    // same display (never sharing the backend's) — captured here, before `source` is
    // consumed building the backend, so `serve` can spawn it when actuation is enabled.
    let monitor_display = source.as_ref().map(|(display, _)| display.clone());
    let backend = match source {
        Some((display, id)) => capture::Backend::X11(Box::new(capture::X11::open(&display, id)?)),
        None => capture::Backend::Fixture,
    };
    server::serve(&path, secret, backend, enable_actuation, monitor_display)
}
