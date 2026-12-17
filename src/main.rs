#[cfg(not(target_os = "linux"))]
compile_error!("Aivor Vision v1 requires Linux");

mod fixture;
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
    let mut args = std::env::args_os().skip(1);
    let path = match (args.next(), args.next(), args.next()) {
        (Some(flag), Some(path), None) if flag == "--socket" => PathBuf::from(path),
        _ => {
            return Err(io::Error::other(
                "usage: aivor-vision --socket /absolute/private/vision.sock",
            ));
        }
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
    server::serve(&path, secret)
}
