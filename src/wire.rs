use std::{
    io::{self, Read},
    os::{fd::AsRawFd, unix::net::UnixStream},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

pub const MAX_JSON: usize = 16 * 1024;
pub const MAX_MEDIA: usize = 4 * 1024 * 1024;
pub const IO_TIMEOUT: Duration = Duration::from_secs(3);

pub enum Incoming {
    Closed,
    BadFrame,
    Json(Value),
}

pub fn read(socket: &mut UnixStream, idle: Duration) -> io::Result<Incoming> {
    let mut prefix = [0; 4];
    socket.set_read_timeout(Some(idle))?;
    if socket.read(&mut prefix[..1])? == 0 {
        return Ok(Incoming::Closed);
    }
    let deadline = Instant::now() + IO_TIMEOUT;
    read_remaining(socket, &mut prefix[1..], deadline)?;
    let len = u32::from_be_bytes(prefix) as usize;
    if !(1..=MAX_JSON).contains(&len) {
        return Ok(Incoming::BadFrame);
    }
    let mut bytes = vec![0; len];
    read_remaining(socket, &mut bytes, deadline)?;
    Ok(match serde_json::from_slice(&bytes) {
        Ok(value) => Incoming::Json(value),
        Err(_) => Incoming::BadFrame,
    })
}

fn read_remaining(
    socket: &mut UnixStream,
    mut buf: &mut [u8],
    deadline: Instant,
) -> io::Result<()> {
    while !buf.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        socket.set_read_timeout(Some(remaining))?;
        match socket.read(buf) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => buf = &mut buf[n..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub fn encode(value: &Value) -> io::Result<Vec<u8>> {
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_JSON {
        return Err(io::Error::other("response exceeds JSON limit"));
    }
    let mut framed = (payload.len() as u32).to_be_bytes().to_vec();
    framed.extend(payload);
    Ok(framed)
}

pub fn write(socket: &UnixStream, value: &Value) -> io::Result<()> {
    write_chunks(&encode(value)?, Instant::now() + IO_TIMEOUT, |chunk| {
        send(socket, chunk)
    })
}

pub fn write_chunks(
    mut bytes: &[u8],
    deadline: Instant,
    mut send_chunk: impl FnMut(&[u8]) -> io::Result<usize>,
) -> io::Result<()> {
    while !bytes.is_empty() {
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match send_chunk(&bytes[..bytes.len().min(16 * 1024)]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub fn send(socket: &UnixStream, bytes: &[u8]) -> io::Result<usize> {
    // The slice lives for the syscall; neither flag changes the socket's mode.
    let n = unsafe {
        libc::send(
            socket.as_raw_fd(),
            bytes.as_ptr().cast(),
            bytes.len(),
            libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
        )
    };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}
