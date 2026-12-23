use std::{
    fs::{self, DirBuilder},
    io,
    mem::{MaybeUninit, size_of},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use crate::{
    capture::{Backend, Region},
    state::{Role, State, Ticket},
    wire::{self, Incoming},
};

const MAX_CONNECTIONS: usize = 5;
const MAX_OBSERVERS: usize = MAX_CONNECTIONS - 1;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

struct Service {
    state: Arc<Mutex<State>>,
    backend: Arc<Mutex<Backend>>,
    backend_name: &'static str,
    connections: AtomicUsize,
    observers: AtomicUsize,
    // Drive 1.1a: the off-by-default boot switch (see main.rs's --enable-actuation).
    // Checked ONLY by authorize_actuation — every other actuation-plane read (the
    // capabilities.actuationAuthorized field, revoke_actuation) is unconditional, because
    // revoking must always be safe and capabilities must always truthfully reflect
    // whatever this session's own ticket state already is. There is no physical actuation
    // backend yet in this entry, so actuationSupported in capabilities() stays `false`
    // regardless of this flag — this flag only gates whether a grant can be ISSUED, not
    // whether one would do anything if issued.
    actuation_enabled: bool,
    #[cfg(test)]
    capture_gate: Mutex<Option<CaptureGate>>,
}

impl Service {
    fn new(backend: Backend, actuation_enabled: bool) -> Self {
        Self {
            state: Arc::default(),
            backend_name: backend.name(),
            backend: Arc::new(Mutex::new(backend)),
            connections: AtomicUsize::new(0),
            observers: AtomicUsize::new(0),
            actuation_enabled,
            #[cfg(test)]
            capture_gate: Mutex::new(None),
        }
    }
}

#[cfg(test)]
type CaptureGate = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

struct Slot<'a>(&'a AtomicUsize);

impl<'a> Slot<'a> {
    fn acquire(counter: &'a AtomicUsize, limit: usize) -> Option<Self> {
        counter
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < limit).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(counter))
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct SocketPath {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        if let Ok(meta) = self.path.symlink_metadata()
            && meta.file_type().is_socket()
            && meta.dev() == self.dev
            && meta.ino() == self.ino
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub fn serve(
    path: &Path,
    secret: [u8; 64],
    backend: Backend,
    actuation_enabled: bool,
) -> io::Result<()> {
    let (listener, _socket_path) = listen(path)?;
    let service = Arc::new(Service::new(backend, actuation_enabled));
    let secret = Arc::new(secret);
    loop {
        service.state.lock().unwrap().expire(Instant::now());
        match listener.accept() {
            Ok((socket, _)) => {
                match peer_uid(&socket) {
                    Ok(uid) if uid == owner_uid() => {}
                    _ => continue,
                }
                let service = Arc::clone(&service);
                let secret = Arc::clone(&secret);
                // Reserve before spawning. The guard handles thread startup failure.
                if service
                    .connections
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                        (n < MAX_CONNECTIONS).then_some(n + 1)
                    })
                    .is_err()
                {
                    let _ = wire::send(
                        &socket,
                        &wire::encode(&failure(&Value::Null, None, "BUSY"))?,
                    );
                    continue;
                }
                let release = Arc::clone(&service);
                if thread::Builder::new()
                    .name("vision-ipc".into())
                    .spawn(move || {
                        let _slot = Slot(&service.connections);
                        let _ = session(socket, &service, &secret);
                    })
                    .is_err()
                {
                    release.connections.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(25))
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn listen(path: &Path) -> io::Result<(UnixListener, SocketPath)> {
    let parent = path
        .parent()
        .filter(|p| p.is_absolute() && p.parent().is_some())
        .ok_or_else(|| io::Error::other("socket needs an absolute path in a private directory"))?;
    // A private leaf is insufficient if an untrusted ancestor can rename it.
    for ancestor in parent.ancestors().skip(1) {
        let meta = ancestor.symlink_metadata()?;
        let owner = meta.uid();
        let writable = meta.mode() & 0o022 != 0;
        let protected_shared_dir = owner == 0 && meta.mode() & libc::S_ISVTX != 0;
        if !meta.is_dir()
            || (owner != 0 && owner != owner_uid())
            || (writable && !protected_shared_dir)
        {
            return Err(io::Error::other(
                "socket ancestors must be trusted directories",
            ));
        }
    }
    match DirBuilder::new().mode(0o700).create(parent) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let meta = parent.symlink_metadata()?;
    if !meta.is_dir()
        || parent.canonicalize()? != parent
        || meta.uid() != owner_uid()
        || meta.mode() & 0o7777 != 0o700
    {
        return Err(io::Error::other(
            "socket parent must be an owned mode 0700 directory without symlinks",
        ));
    }
    let listener = UnixListener::bind(path)?;
    let meta = path.symlink_metadata()?;
    let guard = SocketPath {
        path: path.into(),
        dev: meta.dev(),
        ino: meta.ino(),
    };
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok((listener, guard))
}

fn owner_uid() -> u32 {
    // No arguments or borrowed memory.
    unsafe { libc::geteuid() }
}

fn peer_uid(socket: &UnixStream) -> io::Result<u32> {
    let mut peer = MaybeUninit::<libc::ucred>::uninit();
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // getsockopt receives the size of the initialized allocation.
    let status = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            peer.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    if len as usize != size_of::<libc::ucred>() {
        return Err(io::Error::other("unexpected peer credential size"));
    }
    Ok(unsafe { peer.assume_init() }.uid)
}

fn session(mut socket: UnixStream, service: &Service, secret: &[u8; 64]) -> io::Result<()> {
    let Some(hello) = next(&mut socket, wire::IO_TIMEOUT, None)? else {
        return Ok(());
    };
    let id = request_id(&hello);
    if hello["version"].as_u64() != Some(1) {
        return wire::write(&socket, &failure(&id, None, "VERSION_UNSUPPORTED"));
    }
    let Some(role) = role(&hello, secret) else {
        return wire::write(&socket, &failure(&id, None, "UNAUTHORIZED"));
    };
    drop(hello);
    let _observer = if role == Role::Observer {
        let Some(slot) = Slot::acquire(&service.observers, MAX_OBSERVERS) else {
            return wire::write(&socket, &failure(&id, None, "BUSY"));
        };
        Some(slot)
    } else {
        None
    };
    let session_id = service.state.lock().unwrap().open(role)?;
    let result = run_session(&mut socket, service, role, &session_id, &id);
    let _ = socket.shutdown(Shutdown::Both);
    service.state.lock().unwrap().close(&session_id);
    result
}

fn next(
    socket: &mut UnixStream,
    timeout: Duration,
    session_id: Option<&str>,
) -> io::Result<Option<Value>> {
    match wire::read(socket, timeout)? {
        Incoming::Closed => Ok(None),
        Incoming::Json(value) => Ok(Some(value)),
        Incoming::BadFrame => {
            wire::write(socket, &failure(&Value::Null, session_id, "BAD_FRAME"))?;
            Ok(None)
        }
    }
}

fn object(value: &Value, fields: &[&str]) -> bool {
    value.as_object().is_some_and(|obj| {
        obj.len() == fields.len() && fields.iter().all(|key| obj.contains_key(*key))
    })
}

fn request_id(value: &Value) -> Value {
    value["id"]
        .as_str()
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
        .map_or(Value::Null, |id| json!(id))
}

fn role(hello: &Value, secret: &[u8; 64]) -> Option<Role> {
    if request_id(hello).is_null() || !object(hello, &["version", "id", "hello"]) {
        return None;
    }
    let hello = &hello["hello"];
    match hello["role"].as_str()? {
        "observer" if object(hello, &["role"]) => Some(Role::Observer),
        "control" if object(hello, &["role", "token"]) => {
            let token: &[u8; 64] = hello["token"].as_str()?.as_bytes().try_into().ok()?;
            bool::from(token.ct_eq(secret)).then_some(Role::Control)
        }
        _ => None,
    }
}

fn failure(id: &Value, session_id: Option<&str>, code: &str) -> Value {
    let (message, retryable) = match code {
        "VERSION_UNSUPPORTED" => ("Expected IPC version 1.", false),
        "BAD_FRAME" => ("Invalid length prefix or JSON.", false),
        "BAD_REQUEST" => ("Invalid fields or operation.", false),
        "UNAUTHORIZED" => ("This connection cannot use that role or operation.", false),
        "CAPTURE_UNAVAILABLE" => (
            "The selected window is unavailable or has not repainted.",
            true,
        ),
        "CAPTURE_NOT_AUTHORIZED" => ("Capture requires an active grant on this session.", false),
        // Drive 1.1a: never retryable — the service was started without
        // --enable-actuation, so no amount of retrying authorize_actuation will ever
        // succeed against this process. A client must not loop on this error.
        "ACTUATION_DISABLED" => (
            "Actuation is disabled on this service instance (started without --enable-actuation).",
            false,
        ),
        "SESSION_UNAVAILABLE" => ("Observer session unavailable.", false),
        "FRAME_UNAVAILABLE" => ("Frame unavailable in this session.", false),
        "LIMIT_EXCEEDED" => ("Resource quota reached.", false),
        "BUSY" => ("Service is busy.", true),
        "TIMEOUT" => ("Observation deadline reached.", true),
        _ => ("Internal service error.", false),
    };
    json!({ "version": 1, "id": id, "sessionId": session_id, "ok": false,
        "error": { "code": code, "message": message, "retryable": retryable } })
}

fn success(id: &Value, session_id: &str, result: Value) -> Value {
    json!({ "version": 1, "id": id, "sessionId": session_id, "ok": true, "result": result })
}

fn run_session(
    socket: &mut UnixStream,
    service: &Service,
    role: Role,
    sid: &str,
    hello_id: &Value,
) -> io::Result<()> {
    wire::write(
        socket,
        &success(hello_id, sid, json!({ "backend": service.backend_name })),
    )?;
    while let Some(request) = next(socket, IDLE_TIMEOUT, Some(sid))? {
        let id = request_id(&request);
        let version = request["version"].as_u64();
        if version != Some(1) {
            wire::write(socket, &failure(&id, Some(sid), "VERSION_UNSUPPORTED"))?;
            continue;
        }
        let params = &request["params"];
        if id.is_null() || !params.is_object() {
            wire::write(socket, &failure(&id, Some(sid), "BAD_REQUEST"))?;
            continue;
        }
        if object(&request, &["version", "id", "control", "params"]) {
            let result = control(service, role, request["control"].as_str(), params);
            reply(socket, &id, sid, result)?;
            continue;
        }
        if !object(&request, &["version", "id", "op", "params"]) {
            wire::write(socket, &failure(&id, Some(sid), "BAD_REQUEST"))?;
            continue;
        }
        match request["op"].as_str() {
            Some("health") if object(params, &[]) => {
                reply(
                    socket,
                    &id,
                    sid,
                    Ok(json!({ "available": true, "serviceVersion": env!("CARGO_PKG_VERSION") })),
                )?;
            }
            Some("capabilities") if object(params, &[]) => {
                let (authorized, act_authorized) = {
                    let state = service.state.lock().unwrap();
                    (state.ticket(sid).is_some(), state.act_ticket(sid).is_some())
                };
                reply(
                    socket,
                    &id,
                    sid,
                    // Drive 1.1a: actuationAuthorized now truthfully reflects this
                    // session's own actuation ticket (independent of captureAuthorized —
                    // see state.rs's capture_and_actuation_grants_are_fully_independent).
                    // actuationSupported stays `false` unconditionally: a grant existing
                    // is an authorization, not a guarantee that any backend could act on
                    // it — there is no physical actuation backend in this entry at all
                    // (see Service::actuation_enabled's doc comment). A client must never
                    // read actuationAuthorized: true as "actuation is available."
                    Ok(json!({ "available": true, "backend": service.backend_name,
                    "captureSupported": true, "captureAuthorized": authorized,
                    "actuationSupported": false, "actuationAuthorized": act_authorized })),
                )?;
            }
            Some("observe") if object(params, &[]) => match observe(service, sid, socket) {
                Ok(media) => publish(socket, service, &id, sid, media)?,
                Err(code) => reply(socket, &id, sid, Err(code))?,
            },
            Some("inspect") if object(params, &["frameId", "region"]) => {
                match inspect(service, sid, params) {
                    Ok(media) => publish(socket, service, &id, sid, media)?,
                    Err(code) => reply(socket, &id, sid, Err(code))?,
                }
            }
            Some("release_frame") if object(params, &["frameId"]) => {
                let result = frame_id(params).map(|fid| {
                    service.state.lock().unwrap().release(sid, fid);
                    json!({})
                });
                reply(socket, &id, sid, result)?;
            }
            _ => reply(socket, &id, sid, Err("BAD_REQUEST"))?,
        }
    }
    Ok(())
}

fn control(
    service: &Service,
    role: Role,
    operation: Option<&str>,
    params: &Value,
) -> Result<Value, &'static str> {
    if role != Role::Control {
        return Err("UNAUTHORIZED");
    }
    let id = params["sessionId"]
        .as_str()
        .filter(|id| object(params, &["sessionId"]) && valid_opaque(id))
        .ok_or("BAD_REQUEST")?;
    match operation {
        Some("authorize") => {
            if !service.state.lock().unwrap().set_grant(id, true) {
                return Err("SESSION_UNAVAILABLE");
            }
            Ok(json!({ "captureAuthorized": true }))
        }
        Some("revoke") => {
            if !service.state.lock().unwrap().set_grant(id, false) {
                return Err("SESSION_UNAVAILABLE");
            }
            Ok(json!({ "captureAuthorized": false }))
        }
        // Drive 1.1a: a fully independent control op, never touching `grant` (capture).
        // Gated by the off-by-default boot flag — with it absent, this unconditionally
        // refuses rather than ever minting a real actuation ticket, regardless of how
        // many times it's called or what session it targets.
        Some("authorize_actuation") => {
            if !service.actuation_enabled {
                return Err("ACTUATION_DISABLED");
            }
            if !service.state.lock().unwrap().set_act_grant(id, true) {
                return Err("SESSION_UNAVAILABLE");
            }
            Ok(json!({ "actuationAuthorized": true }))
        }
        // Revoking is always permitted, independent of actuation_enabled — a grant that
        // somehow exists (or a no-op revoke of one that doesn't) must never be blocked
        // from being cleared.
        Some("revoke_actuation") => {
            if !service.state.lock().unwrap().set_act_grant(id, false) {
                return Err("SESSION_UNAVAILABLE");
            }
            Ok(json!({ "actuationAuthorized": false }))
        }
        _ => Err("BAD_REQUEST"),
    }
}

fn reply(
    socket: &UnixStream,
    id: &Value,
    sid: &str,
    result: Result<Value, &str>,
) -> io::Result<()> {
    wire::write(
        socket,
        &match result {
            Ok(result) => success(id, sid, result),
            Err(code) => failure(id, Some(sid), code),
        },
    )
}

fn valid_opaque(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn frame_id(value: &Value) -> Result<&str, &'static str> {
    value["frameId"]
        .as_str()
        .filter(|id| valid_opaque(id))
        .ok_or("BAD_REQUEST")
}

struct Media {
    frame_id: String,
    ticket: Ticket,
    jpeg: Vec<u8>,
    region: Region,
    fresh: bool,
    perception: Option<Value>,
}

fn peer_open(socket: &UnixStream) -> bool {
    let mut fd = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLRDHUP,
        revents: 0,
    };
    // Read readiness only. A capture worker must not consume IPC messages.
    let ready = unsafe { libc::poll(&mut fd, 1, 0) };
    ready >= 0
        && fd.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) == 0
}

fn observe(service: &Service, sid: &str, socket: &UnixStream) -> Result<Media, &'static str> {
    let ticket = service
        .state
        .lock()
        .unwrap()
        .ticket(sid)
        .ok_or("CAPTURE_NOT_AUTHORIZED")?;
    let deadline = Instant::now() + wire::IO_TIMEOUT - Duration::from_millis(150);
    #[cfg(test)]
    if let Some((entered, resume)) = service.capture_gate.lock().unwrap().take() {
        entered.send(()).unwrap();
        resume.recv_timeout(wire::IO_TIMEOUT).unwrap();
    }
    let peer = socket.try_clone().map_err(|_| "INTERNAL")?;
    let backend = Arc::clone(&service.backend);
    let state = Arc::clone(&service.state);
    let session_id = sid.to_owned();
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    // One backend operation owns the lock. A stuck display or bus cannot hold
    // the session or permit locks, and new operations fail fast as BUSY.
    thread::Builder::new()
        .name("vision-capture".into())
        .spawn(move || {
            let run = || {
                let mut backend = backend.try_lock().map_err(|_| "BUSY")?;
                let allowed = || {
                    state.lock().unwrap().ticket(&session_id) == Some(ticket)
                        && Instant::now() < deadline
                        && peer_open(&peer)
                };
                if !allowed() {
                    return Err("CAPTURE_NOT_AUTHORIZED");
                }
                let frame = backend.capture(deadline, &allowed)?;
                let region = Region {
                    x: 0,
                    y: 0,
                    width: frame.width,
                    height: frame.height,
                };
                let jpeg = encode_jpeg(region, &frame.pixels, frame.width)?;
                Ok((frame, region, jpeg))
            };
            let _ = send.send(run());
        })
        .map_err(|_| "INTERNAL")?;
    let (frame, region, jpeg) = receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| "TIMEOUT")??;
    let frame_id = service.state.lock().unwrap().insert(
        sid,
        ticket,
        frame.pixels.into(),
        [frame.width, frame.height],
        Instant::now(),
    )?;
    Ok(Media {
        frame_id,
        ticket,
        jpeg,
        region,
        fresh: true,
        perception: frame.perception,
    })
}

fn inspect(service: &Service, sid: &str, params: &Value) -> Result<Media, &'static str> {
    let frame_id = frame_id(params)?;
    let region = params["region"]
        .as_array()
        .filter(|r| r.len() == 4)
        .ok_or("BAD_REQUEST")?;
    let mut coordinates = [0; 4];
    for (out, value) in coordinates.iter_mut().zip(region) {
        *out = value.as_u64().ok_or("BAD_REQUEST")?;
    }
    let (ticket, pixels, size) = {
        let state = service.state.lock().unwrap();
        let ticket = state.ticket(sid).ok_or("CAPTURE_NOT_AUTHORIZED")?;
        let (pixels, size, _) = state
            .frame(sid, frame_id, Instant::now())
            .ok_or("FRAME_UNAVAILABLE")?;
        (ticket, pixels, size)
    };
    let region = Region::from_wire(coordinates, size[0], size[1]).ok_or("BAD_REQUEST")?;
    let jpeg = encode_jpeg(region, &pixels, size[0])?;
    Ok(Media {
        frame_id: frame_id.into(),
        ticket,
        jpeg,
        region,
        fresh: false,
        perception: None,
    })
}

fn encode_jpeg(region: Region, pixels: &[u8], width: usize) -> Result<Vec<u8>, &'static str> {
    let jpeg = region.jpeg(pixels, width).map_err(|_| "INTERNAL")?;
    if jpeg.len() > wire::MAX_MEDIA {
        return Err("LIMIT_EXCEEDED");
    }
    Ok(jpeg)
}

fn publish(
    socket: &UnixStream,
    service: &Service,
    id: &Value,
    sid: &str,
    media: Media,
) -> io::Result<()> {
    let expiry = {
        let state = service.state.lock().unwrap();
        media_expiry(&state, sid, &media)
    };
    let expiry = match expiry {
        Ok(expiry) => expiry,
        Err(code) => return reply(socket, id, sid, Err(code)),
    };
    let mut result = json!({ "mime": "image/jpeg", "byteLength": media.jpeg.len(),
        "width": media.region.width, "height": media.region.height,
        "expiresInMs": expiry.saturating_duration_since(Instant::now()).as_millis() });
    if media.fresh {
        result["frameId"] = json!(media.frame_id);
        if let Some(perception) = &media.perception {
            result["perception"] = perception.clone();
        }
    }
    let header = wire::encode(&success(id, sid, result))?;
    let deadline = Instant::now() + wire::IO_TIMEOUT;
    let mut bytes_written = 0;
    let mut rejected = None;
    let mut send = |chunk: &[u8]| {
        // Serialize revocation with each bounded, nonblocking socket write.
        // Never hold the state lock while waiting for the peer to drain.
        let state = service.state.lock().unwrap();
        if let Err(code) = media_expiry(&state, sid, &media) {
            rejected = Some(code);
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let count = wire::send(socket, chunk)?;
        bytes_written += count;
        Ok(count)
    };
    let delivery = wire::write_chunks(&header, deadline, &mut send)
        .and_then(|_| wire::write_chunks(&media.jpeg, deadline, send));
    if bytes_written == 0
        && let Some(code) = rejected
    {
        return reply(socket, id, sid, Err(code));
    }
    delivery
}

fn media_expiry(state: &State, sid: &str, media: &Media) -> Result<Instant, &'static str> {
    if state.ticket(sid) != Some(media.ticket) {
        return Err("CAPTURE_NOT_AUTHORIZED");
    }
    state
        .frame(sid, &media.frame_id, Instant::now())
        .map(|(_, _, expiry)| expiry)
        .ok_or("FRAME_UNAVAILABLE")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, sync::mpsc};

    fn exchange(peer: &mut UnixStream, request: Value) -> Value {
        peer.write_all(&wire::encode(&request).unwrap()).unwrap();
        let Incoming::Json(reply) = wire::read(peer, wire::IO_TIMEOUT).unwrap() else {
            panic!("expected response");
        };
        reply
    }

    #[test]
    fn revocation_during_observe_rejects_even_when_granted_again_before_capture_returns() {
        let service = Service::new(Backend::Fixture, false);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        *service.capture_gate.lock().unwrap() = Some((entered_tx, resume_rx));
        let (mut observer, observer_peer) = UnixStream::pair().unwrap();
        let (mut operator, operator_peer) = UnixStream::pair().unwrap();
        let secret = [b'a'; 64];
        thread::scope(|scope| {
            let client = scope.spawn(|| session(observer_peer, &service, &secret).unwrap());
            let control = scope.spawn(|| session(operator_peer, &service, &secret).unwrap());
            let hello = exchange(
                &mut observer,
                json!({"version":1,"id":"hello","hello":{"role":"observer"}}),
            );
            let sid = hello["sessionId"].as_str().unwrap();
            assert_eq!(
                exchange(
                    &mut operator,
                    json!({"version":1,"id":"hello","hello":{
                "role":"control","token":"a".repeat(64)}})
                )["ok"],
                true
            );
            let grant = |action| json!({"version":1,"id":"control","control":action,"params":{"sessionId":sid}});
            assert_eq!(exchange(&mut operator, grant("authorize"))["ok"], true);
            observer
                .write_all(
                    &wire::encode(&json!({"version":1,"id":"capture","op":"observe","params":{}}))
                        .unwrap(),
                )
                .unwrap();
            entered_rx.recv_timeout(wire::IO_TIMEOUT).unwrap();
            assert_eq!(exchange(&mut operator, grant("revoke"))["ok"], true);
            assert_eq!(exchange(&mut operator, grant("authorize"))["ok"], true);
            resume_tx.send(()).unwrap();
            let Incoming::Json(reply) = wire::read(&mut observer, wire::IO_TIMEOUT).unwrap() else {
                panic!("expected response");
            };
            assert_eq!(reply["error"]["code"], "CAPTURE_NOT_AUTHORIZED");
            assert!(reply.get("result").is_none());
            drop(observer);
            drop(operator);
            client.join().unwrap();
            control.join().unwrap();
        });
    }

    #[test]
    fn actuation_grant_is_independent_of_capture_grant_over_the_wire() {
        let service = Service::new(Backend::Fixture, true);
        let (mut observer, observer_peer) = UnixStream::pair().unwrap();
        let (mut operator, operator_peer) = UnixStream::pair().unwrap();
        let secret = [b'a'; 64];
        thread::scope(|scope| {
            let client = scope.spawn(|| session(observer_peer, &service, &secret).unwrap());
            let control = scope.spawn(|| session(operator_peer, &service, &secret).unwrap());
            let hello = exchange(
                &mut observer,
                json!({"version":1,"id":"hello","hello":{"role":"observer"}}),
            );
            let sid = hello["sessionId"].as_str().unwrap();
            assert_eq!(
                exchange(
                    &mut operator,
                    json!({"version":1,"id":"hello","hello":{"role":"control","token":"a".repeat(64)}})
                )["ok"],
                true
            );
            let control_op = |action: &str| json!({"version":1,"id":"control","control":action,"params":{"sessionId":sid}});
            let capabilities = || json!({"version":1,"id":"caps","op":"capabilities","params":{}});

            // Neither grant exists yet.
            let caps = exchange(&mut observer, capabilities())["result"].clone();
            assert_eq!(caps["captureAuthorized"], false);
            assert_eq!(caps["actuationAuthorized"], false);
            assert_eq!(
                caps["actuationSupported"], false,
                "no physical actuation backend exists in Drive 1.1a — this must never read true"
            );

            // Authorizing CAPTURE must never authorize actuation.
            assert_eq!(
                exchange(&mut operator, control_op("authorize"))["result"]["captureAuthorized"],
                true
            );
            let caps = exchange(&mut observer, capabilities())["result"].clone();
            assert_eq!(caps["captureAuthorized"], true);
            assert_eq!(caps["actuationAuthorized"], false);

            // Authorizing ACTUATION must never revoke or otherwise affect capture.
            assert_eq!(
                exchange(&mut operator, control_op("authorize_actuation"))["result"]["actuationAuthorized"],
                true
            );
            let caps = exchange(&mut observer, capabilities())["result"].clone();
            assert_eq!(caps["captureAuthorized"], true);
            assert_eq!(caps["actuationAuthorized"], true);
            assert_eq!(caps["actuationSupported"], false);

            // Revoking CAPTURE must never revoke actuation.
            assert_eq!(
                exchange(&mut operator, control_op("revoke"))["result"]["captureAuthorized"],
                false
            );
            let caps = exchange(&mut observer, capabilities())["result"].clone();
            assert_eq!(caps["captureAuthorized"], false);
            assert_eq!(
                caps["actuationAuthorized"], true,
                "revoking capture must never touch the actuation grant"
            );

            // And finally, revoking ACTUATION must never revoke (an already-revoked)
            // capture, and leaves actuation itself cleanly revoked.
            assert_eq!(
                exchange(&mut operator, control_op("revoke_actuation"))["result"]["actuationAuthorized"],
                false
            );
            let caps = exchange(&mut observer, capabilities())["result"].clone();
            assert_eq!(caps["captureAuthorized"], false);
            assert_eq!(caps["actuationAuthorized"], false);

            // Review fix: a revoke must never leave the actuation plane permanently
            // stuck off — reauthorizing after the revoke above must succeed again over
            // the real wire, landing on a fresh (internally new-generation — see
            // state::tests::revoking_and_reauthorizing_actuation_mints_a_new_ticket_...)
            // grant, not fail as if the session were somehow poisoned by its own history.
            assert_eq!(
                exchange(&mut operator, control_op("authorize_actuation"))["result"]["actuationAuthorized"],
                true
            );
            let caps = exchange(&mut observer, capabilities())["result"].clone();
            assert_eq!(caps["actuationAuthorized"], true);
            assert_eq!(
                caps["captureAuthorized"], false,
                "re-authorizing actuation must still never touch capture, which stayed revoked above"
            );

            drop(observer);
            drop(operator);
            client.join().unwrap();
            control.join().unwrap();
        });
    }

    #[test]
    fn authorize_actuation_is_unconditionally_refused_without_the_boot_flag() {
        // actuation_enabled: false — the off-by-default state every real deployment has
        // today. No sequence of calls may ever produce a real actuation grant.
        let service = Service::new(Backend::Fixture, false);
        let (mut observer, observer_peer) = UnixStream::pair().unwrap();
        let (mut operator, operator_peer) = UnixStream::pair().unwrap();
        let secret = [b'a'; 64];
        thread::scope(|scope| {
            let client = scope.spawn(|| session(observer_peer, &service, &secret).unwrap());
            let control = scope.spawn(|| session(operator_peer, &service, &secret).unwrap());
            let hello = exchange(
                &mut observer,
                json!({"version":1,"id":"hello","hello":{"role":"observer"}}),
            );
            let sid = hello["sessionId"].as_str().unwrap();
            assert_eq!(
                exchange(
                    &mut operator,
                    json!({"version":1,"id":"hello","hello":{"role":"control","token":"a".repeat(64)}})
                )["ok"],
                true
            );
            let control_op = |action: &str| json!({"version":1,"id":"control","control":action,"params":{"sessionId":sid}});

            let refusal = exchange(&mut operator, control_op("authorize_actuation"));
            assert_eq!(refusal["ok"], false);
            assert_eq!(refusal["error"]["code"], "ACTUATION_DISABLED");
            assert_eq!(refusal["error"]["retryable"], false);
            assert!(refusal.get("result").is_none());

            // Retrying repeatedly must never eventually succeed.
            for _ in 0..3 {
                assert_eq!(
                    exchange(&mut operator, control_op("authorize_actuation"))["error"]["code"],
                    "ACTUATION_DISABLED"
                );
            }

            // capabilities must report exactly what it reports for an unmodified Vision
            // service — the real Node ultra-ipc.js client hard-rejects anything else (see
            // the Node compatibility test). Confirmed here at the protocol level too.
            let caps = exchange(
                &mut observer,
                json!({"version":1,"id":"caps","op":"capabilities","params":{}}),
            )["result"]
                .clone();
            assert_eq!(caps["actuationSupported"], false);
            assert_eq!(caps["actuationAuthorized"], false);

            // Revocation is always safe, even disabled and even with nothing granted —
            // it must never itself be refused by the boot flag.
            assert_eq!(
                exchange(&mut operator, control_op("revoke_actuation"))["result"]["actuationAuthorized"],
                false
            );

            drop(observer);
            drop(operator);
            client.join().unwrap();
            control.join().unwrap();
        });
    }

    #[test]
    fn actuation_control_ops_still_require_the_control_role() {
        let service = Service::new(Backend::Fixture, true);
        let (mut observer, observer_peer) = UnixStream::pair().unwrap();
        let secret = [b'a'; 64];
        thread::scope(|scope| {
            let client = scope.spawn(|| session(observer_peer, &service, &secret).unwrap());
            let hello = exchange(
                &mut observer,
                json!({"version":1,"id":"hello","hello":{"role":"observer"}}),
            );
            let sid = hello["sessionId"].as_str().unwrap().to_owned();
            // The OBSERVER connection itself tries to use the control plane directly —
            // must be refused exactly like it already is for "authorize"/"revoke".
            let attempt = exchange(
                &mut observer,
                json!({"version":1,"id":"c1","control":"authorize_actuation","params":{"sessionId":sid}}),
            );
            assert_eq!(attempt["error"]["code"], "UNAUTHORIZED");
            drop(observer);
            client.join().unwrap();
        });
    }

    #[test]
    fn actuation_grant_is_isolated_between_sessions() {
        let service = Service::new(Backend::Fixture, true);
        let (mut observer_a, observer_a_peer) = UnixStream::pair().unwrap();
        let (mut observer_b, observer_b_peer) = UnixStream::pair().unwrap();
        let (mut operator, operator_peer) = UnixStream::pair().unwrap();
        let secret = [b'a'; 64];
        thread::scope(|scope| {
            let client_a = scope.spawn(|| session(observer_a_peer, &service, &secret).unwrap());
            let client_b = scope.spawn(|| session(observer_b_peer, &service, &secret).unwrap());
            let control = scope.spawn(|| session(operator_peer, &service, &secret).unwrap());
            let sid_a = exchange(
                &mut observer_a,
                json!({"version":1,"id":"hello","hello":{"role":"observer"}}),
            )["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            let sid_b = exchange(
                &mut observer_b,
                json!({"version":1,"id":"hello","hello":{"role":"observer"}}),
            )["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_eq!(
                exchange(
                    &mut operator,
                    json!({"version":1,"id":"hello","hello":{"role":"control","token":"a".repeat(64)}})
                )["ok"],
                true
            );

            assert_eq!(
                exchange(
                    &mut operator,
                    json!({"version":1,"id":"c1","control":"authorize_actuation","params":{"sessionId":sid_a}})
                )["result"]["actuationAuthorized"],
                true
            );

            let caps_a = exchange(
                &mut observer_a,
                json!({"version":1,"id":"caps","op":"capabilities","params":{}}),
            )["result"]["actuationAuthorized"]
                .clone();
            let caps_b = exchange(
                &mut observer_b,
                json!({"version":1,"id":"caps","op":"capabilities","params":{}}),
            )["result"]["actuationAuthorized"]
                .clone();
            assert_eq!(
                caps_a, true,
                "session A's own grant must be visible to session A"
            );
            assert_eq!(
                caps_b, false,
                "session B must never see session A's actuation grant as its own"
            );

            // Revoking A must never affect B (there is nothing to revoke on B anyway,
            // but this also proves revoke is correctly scoped by sessionId).
            assert_eq!(
                exchange(
                    &mut operator,
                    json!({"version":1,"id":"c2","control":"revoke_actuation","params":{"sessionId":sid_b}})
                )["result"]["actuationAuthorized"],
                false
            );
            let caps_a_after = exchange(
                &mut observer_a,
                json!({"version":1,"id":"caps2","op":"capabilities","params":{}}),
            )["result"]["actuationAuthorized"]
                .clone();
            assert_eq!(
                caps_a_after, true,
                "revoking an unrelated session's (never-granted) actuation ticket must never affect session A"
            );

            drop(observer_a);
            drop(observer_b);
            drop(operator);
            client_a.join().unwrap();
            client_b.join().unwrap();
            control.join().unwrap();
        });
    }
}
