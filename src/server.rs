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
    capture::{ActuationFailure, ActuationTarget, Backend, Button, Region},
    emergency::{self, EmergencyState},
    state::{ActionLookup, ActionStatus, Role, State, Ticket},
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
    // Checked both by authorize_actuation (minting a per-session grant) and, from Drive
    // 1.1c on, by `actuation_physically_available` itself (see its own doc comment) — a
    // grant without the boot flag could never have existed in the first place, but this
    // is checked directly too rather than relying transitively on that.
    actuation_enabled: bool,
    // Drive 1.1c: the independent emergency-stop state — generation/stopped flag, monitor
    // health, and in-flight admission count. Lock-free by design (see emergency.rs's own
    // top doc comment) so nothing here can ever be blocked by a hung backend or session.
    emergency: Arc<EmergencyState>,
    // Review fix (round 3, finding 3): serializes `clear_emergency_stop`'s own destructive
    // phases (bounded backend release, revoking every grant) — never acquired by anything
    // else, so it can never block or be blocked by the stop path itself (`trigger_stop`,
    // the monitor, or `spawn_emergency_cleanup` never touch it). Without this, two
    // concurrent (or simply overlapping) `clear_emergency_stop` calls targeting the SAME
    // original episode could let the second one finish its lengthy phases AFTER the first
    // one already rearmed and a brand-new, legitimate session was authorized and started
    // actuating — forcibly releasing that new session's backend state and revoking its
    // fresh grant, even though the second call's own final CAS would correctly fail and
    // report `RECOVERY_PENDING`. The side effects before that CAS are not themselves
    // undone by it failing.
    rearm_lock: Mutex<()>,
    #[cfg(test)]
    capture_gate: Mutex<Option<CaptureGate>>,
    // Drive 1.1b: a test-only override that bypasses EVERY structural availability check
    // below (boot flag, backend kind, monitor health, stop state) in one shot — kept
    // specifically so the many existing tests that exercise dispatch/dedup/cancellation
    // logic against the cheap `Backend::Fixture` (which could never pass the real
    // `backend_is_x11` check) don't need to also stand up a real emergency monitor just
    // to reach that code. Tests that specifically exercise 1.1c's own guarantees drive
    // the real `EmergencyState` instead and leave this `false`. Production builds have no
    // way to ever make this return true; this field doesn't even exist outside
    // `cargo test`.
    #[cfg(test)]
    force_actuation_reachable: Mutex<bool>,
    // Review fix (round 3, finding 2): test-only seam letting an integration test pause a
    // REAL `authorize_actuation` call right after it takes its coherent emergency-state
    // snapshot but before it commits the grant — lets a test deterministically race a
    // concurrent stop against that exact window using the real control op, not a
    // simulation of it. Does not exist in a binary anyone could run.
    #[cfg(test)]
    authorize_actuation_gate: Mutex<Option<CaptureGate>>,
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
            emergency: Arc::new(EmergencyState::new()),
            rearm_lock: Mutex::new(()),
            #[cfg(test)]
            capture_gate: Mutex::new(None),
            #[cfg(test)]
            force_actuation_reachable: Mutex::new(false),
            #[cfg(test)]
            authorize_actuation_gate: Mutex::new(None),
        }
    }

    // Review fix (condition 3): `backend_name` is an immutable `&'static str` fixed at
    // construction (`Backend::name()`) — comparing against it answers "is this an X11
    // backend" without ever acquiring `Mutex<Backend>`. Availability checks (and the
    // defensive/recovery paths that gate on them) must never need that lock just to
    // answer a question that was already known the instant the service was built;
    // acquiring it here would make them contend with whatever the lock's own bounded
    // recovery mechanisms are doing with it.
    fn backend_is_x11(&self) -> bool {
        self.backend_name == "x11"
    }

    // Drive 1.1c, review condition 4: the WEAKER of the two gates — structural presence
    // of a real backend to release anything on, deliberately independent of the
    // emergency-stop/recovery state. Defensive, release-only operations (`act_release_all`
    // and the session-disconnect/revoke cleanup paths) use THIS gate, never the full
    // `actuation_physically_available` below: a stop or a pending recovery must never
    // itself block the one class of operation whose entire purpose is to make things
    // safer, not to actuate anything new.
    fn actuation_backend_present(&self) -> bool {
        #[cfg(test)]
        if *self.force_actuation_reachable.lock().unwrap() {
            return true;
        }
        self.actuation_enabled && self.backend_is_x11()
    }

    // Drive 1.1c: the FULL gate for anything that would send a NEW physical event
    // (act_click/act_move) or mint a new per-session grant (authorize_actuation) —
    // requires the boot flag, a real X11 backend, a healthy emergency monitor, and the
    // absence of an active stop. `#[cfg(test)]`'s `force_actuation_reachable` bypasses all
    // four at once (see its own doc comment); real 1.1c tests drive the underlying
    // `EmergencyState` directly instead and leave it `false`.
    fn actuation_physically_available(&self) -> bool {
        #[cfg(test)]
        if *self.force_actuation_reachable.lock().unwrap() {
            return true;
        }
        self.actuation_enabled
            && self.backend_is_x11()
            && self.emergency.monitor_healthy()
            && !self.emergency.is_stopped()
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
    // Drive 1.1c: `Some` exactly when the backend is X11 (see main.rs) — the display the
    // independent emergency monitor connects to on its OWN connection, never sharing the
    // backend's. The monitor is only ever spawned when BOTH this is `Some` and the boot
    // flag is set: without the flag, actuation can never become available regardless of
    // monitor health, so there is nothing for it to guard.
    monitor_display: Option<String>,
) -> io::Result<()> {
    let (listener, _socket_path) = listen(path)?;
    let service = Arc::new(Service::new(backend, actuation_enabled));
    if actuation_enabled && let Some(display) = monitor_display {
        emergency::spawn_monitor(
            display,
            Arc::clone(&service.emergency),
            Arc::clone(&service.backend),
        )?;
    }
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
    // Review fix: a session can disconnect (or otherwise stop) while it still owns a
    // physically retained button — once its session state is gone, nothing else would
    // ever call act_release_all on its behalf again. Attempted BEFORE dropping the
    // session's own state below.
    release_actuator_on_disconnect(service, &session_id);
    service.state.lock().unwrap().close(&session_id);
    result
}

// Review fix: best-effort, bounded cleanup of whatever this session's own actuator state
// still retains at disconnect time. Runs on this connection's own dedicated thread (see
// the accept loop above), so blocking it briefly costs nothing for any other session.
//
// A worker spawned by `actuate()` may still be mid-action and holding the backend lock —
// `try_lock` alone would give up immediately and silently leave a button retained
// forever, since no future call from this (now-gone) session could ever release it. So
// this retries for up to `wire::IO_TIMEOUT`, the same bound every actuation worker's own
// deadline is built from: a well-behaved worker will have released the lock by then
// either way. If the backend is still unreachable once that bound elapses, this simply
// gives up — the button stays retained under this session's id, exactly as
// `release_all`'s own contract already guarantees elsewhere (see capture/x11.rs): it is
// never declared clean without an actual confirmed release, and the owner reference is
// never lost, only left pending (there is no global kill switch yet to hand it to — see
// Drive 1.1c).
fn release_actuator_on_disconnect(service: &Service, sid: &str) {
    // Review fix (condition 4): gated on backend PRESENCE only, not full physical
    // availability — a disconnecting session's own retained button must still be
    // released even while an emergency stop or recovery is in progress.
    if !service.actuation_backend_present() {
        return;
    }
    let sid = sid.to_owned();
    bounded_backend_release(
        Arc::clone(&service.backend),
        wire::IO_TIMEOUT,
        move |backend| backend.release_all(&sid),
    );
}

// Drive 1.1c: the shared bounded-retry primitive behind every best-effort release path in
// this file (session disconnect, `revoke_actuation`, `clear_emergency_stop`, and the
// emergency monitor's own proactive cleanup in emergency.rs).
//
// Review fix (condition 5): `bound` now bounds the WHOLE operation — acquiring the lock
// AND running `release` once acquired — not merely the wait to acquire it. The actual
// work happens on a short-lived inner thread; this function's own wait on it is itself
// capped at `bound` via a channel. If the X11 round-trip inside `release` itself hangs
// (a genuinely unresponsive X server, not just a busy lock), the CALLER stops waiting
// after `bound` regardless — but the inner thread may still be blocked indefinitely in
// that case; this is an honest, documented residual limitation of blocking X11 I/O with
// no socket-level read timeout, not unique to this function (the same is already true of
// any single `send_event` call inside an actuation worker). Returns `false` whenever the
// confirmed result didn't arrive within `bound`, for either reason — never declares
// anything clean without an actual confirmation having been RECEIVED.
pub(crate) fn bounded_backend_release(
    backend: Arc<Mutex<Backend>>,
    bound: Duration,
    release: impl Fn(&mut Backend) -> bool + Send + Clone + 'static,
) -> bool {
    let deadline = Instant::now() + bound;
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let spawned = thread::Builder::new()
        .name("vision-bounded-release".into())
        .spawn(move || {
            loop {
                match backend.try_lock() {
                    Ok(mut backend) => {
                        let _ = send.send(release(&mut backend));
                        return;
                    }
                    Err(_) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => {
                        let _ = send.send(false);
                        return;
                    }
                }
            }
        });
    if spawned.is_err() {
        return false;
    }
    receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or(false)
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
        // Drive 1.1b, all not retryable as-is — each names a specific precondition a
        // client must re-establish (a fresh observation, a fresh grant, a new id) before
        // trying again, never a transient condition worth looping on blindly.
        "ACTUATION_UNSUPPORTED" => (
            "No physical actuation backend is reachable on this service instance.",
            false,
        ),
        "ACTUATION_NOT_AUTHORIZED" => {
            ("Actuation requires an active grant on this session.", false)
        }
        "TARGET_CHANGED" => (
            "The window's geometry no longer matches the referenced observation.",
            false,
        ),
        "TARGET_OCCLUDED" => (
            "Another window is currently in front at the requested point.",
            false,
        ),
        // Review fix: a query needed to determine the effective receiving window failed —
        // distinct from TARGET_OCCLUDED (which means we DID determine it, and it wasn't
        // ours). Never silently treated as "clear to proceed".
        "TARGET_UNVERIFIABLE" => (
            "The effective receiving window could not be determined.",
            false,
        ),
        // Review fix: refuses to press a button a real user already has physically down,
        // detected via the pointer's own reported state immediately before acting.
        "HELD_INPUT" => (
            "A button or modifier is already held by real input; refusing to act.",
            false,
        ),
        "ACTION_CANCELLED" => ("The action was cancelled before completing.", false),
        "ACTION_ID_CONFLICT" => (
            "This clientActionId was already used with different parameters.",
            false,
        ),
        // Drive 1.2a: the input focus could not be verified as the bound window (or a
        // descendant of it) with confidence — never sent "just in case".
        "FOCUS_UNVERIFIABLE" => (
            "The input focus could not be verified as the authorized window.",
            false,
        ),
        // Drive 1.2a: the requested key combination is rejected before any physical
        // event is sent — malformed shape, duplicate/unknown/ambiguous keys, or a known
        // global desktop shortcut excluded from this build. Never retryable as-is.
        "COMBINATION_UNSUPPORTED" => ("This key combination is not supported.", false),
        // Drive 1.2b: the requested text is rejected before any physical event is sent —
        // empty, too long, or containing a character the active keymap cannot produce
        // directly (outside the printable ASCII/Latin-1 range, or only reachable via a
        // dead-key sequence, AltGr, or a non-base keyboard group). Never retryable as-is.
        "TEXT_UNSUPPORTED" => ("This text is not supported.", false),
        // Drive 1.2b: the live keyboard state cannot be trusted for text typing — a
        // non-base keyboard group active, or Caps Lock/another modifier latched or
        // locked, any of which would silently change what a bare keypress produces.
        // Never modified or cleared by this service; the operator must change it
        // themselves. Retryable once the state changes on its own.
        "KEYBOARD_STATE_UNSUPPORTED" => (
            "The live keyboard state (layout group or a locked/latched modifier) cannot \
             be trusted for text typing.",
            true,
        ),
        // Drive 1.2b: the live keymap no longer matches the one the whole string was
        // resolved against — a `ChangeKeyboardMapping` landed mid-string even though the
        // XKB group and lock state are unchanged. Never repaired or re-resolved
        // automatically; retryable once the keymap settles.
        "KEYMAP_CHANGED" => (
            "The keyboard mapping changed while typing; the remaining characters were \
             never sent.",
            true,
        ),
        "ACTION_UNCERTAIN" => (
            "The action was interrupted after it may have taken effect; its outcome is unknown.",
            false,
        ),
        // Drive 1.1c: retryable — this specifically means "temporarily stopped", and an
        // operator clearing the stop later is exactly the kind of condition worth a
        // client retrying against, unlike the other actuation-plane codes above.
        "EMERGENCY_STOPPED" => ("Actuation is halted by an active emergency stop.", true),
        // Drive 1.1c: retryable — recovery is actively in progress (an admitted request
        // hasn't resolved yet, or a retained device hasn't confirmed its release), and
        // will very likely clear on its own shortly; blindly looping is still not
        // encouraged, but this is not a permanent condition like the one below.
        "RECOVERY_PENDING" => (
            "The emergency stop cannot be cleared yet: recovery is still in progress.",
            true,
        ),
        // Drive 1.1c: never retryable — this process's monitor is permanently down; no
        // amount of retrying `clear_emergency_stop` will ever succeed without a restart.
        "EMERGENCY_MONITOR_UNAVAILABLE" => (
            "The emergency monitor is not operational; the service must be restarted.",
            false,
        ),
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
                    (
                        state.ticket(sid).is_some(),
                        // Review fix (condition 1): epoch-aware, not a plain ticket
                        // lookup — a grant minted before an active stop must stop
                        // reporting as authorized THE INSTANT the stop happens, not only
                        // once a later rearm gets around to revoking it. No `State`
                        // mutation is needed for this to be true: the generation this
                        // grant was minted under simply no longer matches the current
                        // one the moment `trigger_stop` bumps it.
                        state
                            .act_ticket_valid_at(sid, service.emergency.generation())
                            .is_some(),
                    )
                };
                reply(
                    socket,
                    &id,
                    sid,
                    // Drive 1.1a/1.1b/1.1c: actuationAuthorized truthfully reflects this
                    // session's own actuation ticket (independent of captureAuthorized —
                    // see state.rs's capture_and_actuation_grants_are_fully_independent)
                    // AND whether an emergency stop has invalidated it since it was
                    // granted (see above). actuationSupported reads from the SAME gate
                    // every act_* op itself checks (Service::actuation_physically_available)
                    // — real only when the boot flag, a genuine X11 backend, a healthy
                    // emergency monitor, and the absence of an active stop ALL hold at
                    // once; `false` in every other case, including every build without
                    // --enable-actuation. emergencyStopped is global (not per-session) —
                    // lets a real client tell "temporarily stopped, may recover" apart
                    // from "never available in this build" without needing to attempt an
                    // action first. A grant existing is an authorization, not a guarantee
                    // anything could act on it; a client must always check
                    // actuationSupported too, never infer it from actuationAuthorized.
                    Ok(json!({ "available": true, "backend": service.backend_name,
                    "captureSupported": true, "captureAuthorized": authorized,
                    "actuationSupported": service.actuation_physically_available(),
                    "actuationAuthorized": act_authorized,
                    "emergencyStopped": service.emergency.is_stopped() })),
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
            // Drive 1.1b/1.1c: act_move/act_click refuse with ACTUATION_UNSUPPORTED or
            // EMERGENCY_STOPPED via the same gates capabilities() itself reads (see
            // Service::actuation_physically_available's own doc comment) whenever the
            // boot flag, a real X11 backend, a healthy emergency monitor, and the absence
            // of an active stop don't ALL hold at once — in every build without
            // --enable-actuation (the default), that is unconditionally every build, same
            // as before 1.1c. act_release_all uses the weaker, release-only gate (see
            // Service::actuation_backend_present) so it keeps working even during a stop
            // or pending recovery.
            Some("act_move") if object(params, &["frameId", "x", "y", "clientActionId"]) => {
                let result = act_move(service, sid, socket, params);
                reply(socket, &id, sid, result)?;
            }
            Some("act_click")
                if object(params, &["frameId", "x", "y", "button", "clientActionId"]) =>
            {
                let result = act_click(service, sid, socket, params);
                reply(socket, &id, sid, result)?;
            }
            Some("act_release_all") if object(params, &[]) => {
                let result = act_release_all(service, sid);
                reply(socket, &id, sid, result)?;
            }
            // Drive 1.2a: pulsación de una combinación de teclas — same gates as
            // act_move/act_click (see the comment above), same dedup/ticket machinery.
            Some("act_key") if object(params, &["frameId", "keys", "clientActionId"]) => {
                let result = act_key(service, sid, socket, params);
                reply(socket, &id, sid, result)?;
            }
            // Drive 1.2b: escritura de texto — same gates as act_move/act_click/act_key
            // (see the comment above), same dedup/ticket machinery.
            Some("act_type") if object(params, &["frameId", "text", "clientActionId"]) => {
                let result = act_type(service, sid, socket, params);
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
    // Drive 1.1c: the one control op that is deliberately global, never per-session — it
    // takes no `sessionId` at all (see IPC-v1.md's frozen design), so it must be handled
    // BEFORE the sessionId extraction every other control op below requires.
    if operation == Some("clear_emergency_stop") {
        return object(params, &[])
            .then(|| clear_emergency_stop(service))
            .ok_or("BAD_REQUEST")?;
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
        // many times it's called or what session it targets. Drive 1.1c: also refused
        // outright while an emergency stop is active — minting a grant that would be
        // immediately useless (and revoked again the moment a rearm happens) only
        // invites confusion.
        //
        // Review fix (round 2, condition 2 / round 3, finding 2): the grant is stamped
        // with the emergency generation observed in a SINGLE coherent snapshot (never
        // `is_stopped()` and `generation()` read as two separate atomic loads — a stop
        // landing between them could otherwise bump the generation a caller reads as if
        // it were still the pre-stop value, defeating the whole check), and — after
        // committing — that same snapshot is retaken in full. If a stop (or a stop
        // followed by a rearm) occurred anywhere in the window — detected as EITHER the
        // generation having moved OR the state now reading stopped — the grant we just
        // minted is already stale the instant it exists; reporting success anyway would
        // be a lie, so this re-check reports `EMERGENCY_STOPPED` instead, exactly as if
        // the stop had been observed a moment earlier. No unsafe state is possible either
        // way — `State::act_ticket_valid_at` would already read a generation-mismatched
        // grant as unusable — this purely makes the RESPONSE itself truthful too, and
        // guarantees an authorization concurrent with a stop can never carry over as
        // valid past a subsequent rearm (a rearm never bumps the generation on its own,
        // so a grant stamped with the CURRENT pre-stop generation would otherwise still
        // "match" after a same-generation rearm).
        Some("authorize_actuation") => {
            if !service.actuation_enabled {
                return Err("ACTUATION_DISABLED");
            }
            let (epoch, stopped) = service.emergency.snapshot();
            if stopped {
                return Err("EMERGENCY_STOPPED");
            }
            #[cfg(test)]
            if let Some((entered, resume)) = service.authorize_actuation_gate.lock().unwrap().take()
            {
                entered.send(()).unwrap();
                resume.recv_timeout(wire::IO_TIMEOUT).unwrap();
            }
            if !service
                .state
                .lock()
                .unwrap()
                .set_act_grant_at_epoch(id, epoch)
            {
                return Err("SESSION_UNAVAILABLE");
            }
            let (after_generation, after_stopped) = service.emergency.snapshot();
            if after_generation != epoch || after_stopped {
                return Err("EMERGENCY_STOPPED");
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
            // Drive 1.1c, review condition 4: revoking a session's authorization must not
            // leave anything it physically retained dangling until it happens to
            // disconnect — attempt the same best-effort, bounded release right away.
            release_actuator_on_disconnect(service, id);
            Ok(json!({ "actuationAuthorized": false }))
        }
        _ => Err("BAD_REQUEST"),
    }
}

// Drive 1.1c: rearms the emergency stop. Requires, together: the monitor itself still
// operational (never clearable otherwise — see `EmergencyState::monitor_healthy`'s own
// doc comment), no actuation request still admitted-but-unresolved (review condition 2 —
// acquiring the backend lock alone does NOT prove this), and a confirmed release of
// anything still physically retained. Revokes every session's actuation grant BEFORE
// republishing availability (review condition 5) — a rearm is never itself a grant of
// permission; every session needs a fresh, explicit `authorize_actuation` afterward.
fn clear_emergency_stop(service: &Service) -> Result<Value, &'static str> {
    if !service.emergency.monitor_healthy() {
        return Err("EMERGENCY_MONITOR_UNAVAILABLE");
    }
    let (generation, stopped) = service.emergency.snapshot();
    if !stopped {
        // Idempotent: nothing to clear, nothing to revoke — nothing happened.
        return Ok(json!({ "emergencyStopped": false }));
    }

    // Review fix (round 3, finding 3): serializes the two destructive phases below
    // across concurrent (or merely overlapping) `clear_emergency_stop` calls. Without
    // this, a second call targeting this SAME episode could finish its own lengthy
    // phases AFTER a first call already rearmed it and a brand-new session was
    // authorized and started actuating under the generation this episode shares —
    // forcibly releasing that new session's backend state and revoking its fresh grant,
    // even though this call's own final CAS below would correctly fail and report
    // `RECOVERY_PENDING` for ITS target episode. A failed CAS does not undo side effects
    // that already ran before it. Never acquired by `trigger_stop`, the monitor, or
    // `spawn_emergency_cleanup` — the stop path itself must never be blocked by this.
    let _rearm_guard = service.rearm_lock.lock().unwrap();
    let (current_generation, still_stopped) = service.emergency.snapshot();
    if current_generation != generation {
        // A newer stop has already superseded the episode this call captured above —
        // nothing below is safe to run against it. The caller should retry, which will
        // naturally target the current episode instead.
        return Err("RECOVERY_PENDING");
    }
    if !still_stopped {
        // Another call already rearmed this exact episode while this one waited for the
        // lock — whatever is running now belongs to whatever happened AFTER that rearm
        // (quite possibly a brand-new, legitimate session), and must never be touched by
        // this now-stale attempt.
        return Ok(json!({ "emergencyStopped": false }));
    }

    // Phase 1: wait for every admitted-but-unresolved action to resolve. Review
    // condition 2 — a free backend lock alone never proves this; an action can be
    // admitted (committed in the dedup table) before its worker has even started, let
    // alone taken the lock.
    let admitted_deadline = Instant::now() + wire::IO_TIMEOUT;
    loop {
        if service.emergency.admitted_count() == 0 {
            // Review fix (round 4, finding 2): `admit()` runs inside the SAME `State`
            // lock acquisition as `begin_action` (see `actuate()`'s own doc comment), but
            // this loop reads `admitted_count()` as a plain atomic, with no relationship
            // to that lock at all. A request that has already validated its ticket (while
            // HOLDING that lock) but hasn't yet reached its own `admit()` call a few
            // statements later would read as "0 admitted" here, even though it is
            // genuinely in flight. Acquiring (and immediately releasing) the SAME lock
            // here is a fence: `actuate()`'s entire critical section — ticket validation
            // through `admit()` — holds that lock for its whole span, so this blocks
            // until any such in-flight request has finished incrementing the counter.
            // Only a rearm (an operator-triggered, already-bounded-waiting operation) is
            // ever willing to block on this — `trigger_stop` and the monitor never do.
            drop(service.state.lock().unwrap());
            if service.emergency.admitted_count() == 0 {
                break;
            }
        }
        if Instant::now() >= admitted_deadline {
            return Err("RECOVERY_PENDING");
        }
        thread::sleep(Duration::from_millis(20));
    }

    // Phase 2: confirm the actuator itself is clear. Review condition 5 — delegated to
    // `bounded_backend_release` specifically so the BOUND covers the release operation
    // itself (an X11 round-trip that could itself hang), not merely the wait to acquire
    // the lock.
    //
    // Review fix (round 4, finding 1): `bounded_backend_release`'s own inner worker
    // thread can outlive THIS call's bounded wait (see its own doc comment) — if this
    // attempt times out here but that orphaned thread later acquires the backend lock
    // after a DIFFERENT, successful rearm has since happened, it must never touch
    // whatever that later episode holds. Re-checked, fresh, only once the lock is
    // actually acquired (mirrors `spawn_emergency_cleanup`'s own staleness guard, which
    // is race-free for the identical reason: a rearm needs this SAME lock to confirm).
    if !bounded_backend_release(
        Arc::clone(&service.backend),
        wire::IO_TIMEOUT,
        clear_emergency_release_closure(Arc::clone(&service.emergency), generation),
    ) {
        return Err("RECOVERY_PENDING");
    }

    // Order matters (review condition 5): grants are revoked BEFORE the generation CAS
    // below could ever make `actuation_physically_available` true again for anyone.
    service.state.lock().unwrap().revoke_all_act_grants();
    match service.emergency.try_clear(generation) {
        Ok(()) => Ok(json!({ "emergencyStopped": false })),
        // A newer stop (or a concurrent clear) raced us — the newer state always wins;
        // grants were already revoked, which is harmless.
        Err(()) => Err("RECOVERY_PENDING"),
    }
}

// Review fix (round 4, finding 1): the closure `clear_emergency_stop`'s Phase 2 hands to
// `bounded_backend_release`. Named and extracted (rather than inline) specifically so it
// can be exercised directly by a deterministic test without needing to orchestrate a real
// lock-timeout race — mirrors `spawn_emergency_cleanup`'s own staleness guard in
// emergency.rs exactly: only actually releases if the generation this call targeted is
// STILL the current one and it is STILL stopped, checked fresh, only once the backend
// lock is actually held (which is what makes this race-free against a concurrent rearm:
// completing a rearm needs this SAME lock).
fn clear_emergency_release_closure(
    emergency: Arc<EmergencyState>,
    generation: u64,
) -> impl Fn(&mut Backend) -> bool + Send + Clone + 'static {
    move |backend| {
        if emergency.generation() != generation || !emergency.is_stopped() {
            return true;
        }
        backend.emergency_release()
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
        frame.window_rect,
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
        let (pixels, size, _, _anchor) = state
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
        .map(|(_, _, expiry, _)| expiry)
        .ok_or("FRAME_UNAVAILABLE")
}

// --- Drive 1.1b: actuation dispatch ------------------------------------------------
//
// Every public entry point below starts with the exact same refusal
// (actuation_physically_available() gate) `capabilities()` itself reads — there is no
// path in this file that can make that gate pass in a real build (see its own doc
// comment). What follows exists to be exercised by this entry's own test suite against
// the real IPC wire, proving the dispatch/permission/dedup/cancellation machinery is
// correct and ready for Drive 1.1c to flip the one gate that makes it reachable.

fn valid_client_action_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn client_action_id(params: &Value) -> Result<&str, &'static str> {
    params["clientActionId"]
        .as_str()
        .filter(|id| valid_client_action_id(id))
        .ok_or("BAD_REQUEST")
}

fn params_hash(parts: &[&str]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    parts.hash(&mut hasher);
    hasher.finish()
}

fn frame_anchor(
    service: &Service,
    sid: &str,
    fid: &str,
) -> Result<([i32; 4], [usize; 2]), &'static str> {
    let (_, size, _, anchor) = service
        .state
        .lock()
        .unwrap()
        .frame(sid, fid, Instant::now())
        .ok_or("FRAME_UNAVAILABLE")?;
    // `None` only for a fixture-backed frame (or, in the future, any backend with no
    // real window) — there is no coordinate space to transform through, by
    // construction, not by an extra runtime check anyone could forget to add.
    let anchor = anchor.ok_or("ACTUATION_UNSUPPORTED")?;
    Ok((anchor, size))
}

fn parse_button(params: &Value) -> Result<Button, &'static str> {
    match params["button"].as_str() {
        Some("left") => Ok(Button::Left),
        Some("middle") => Ok(Button::Middle),
        Some("right") => Ok(Button::Right),
        _ => Err("BAD_REQUEST"),
    }
}

fn parse_point(params: &Value) -> Result<[i64; 2], &'static str> {
    let x = params["x"].as_i64().ok_or("BAD_REQUEST")?;
    let y = params["y"].as_i64().ok_or("BAD_REQUEST")?;
    Ok([x, y])
}

// Drive 1.2a: wire-level shape only (a JSON array of 1-4 strings, each within a sane
// length) — `BAD_REQUEST` for anything else. Whether the NAMES themselves are known,
// well-formed as a combination, and resolvable under the current keymap is
// `keysyms::resolve_combo`'s job, reported as `COMBINATION_UNSUPPORTED`, never this.
fn parse_keys(params: &Value) -> Result<Vec<String>, &'static str> {
    let array = params["keys"].as_array().ok_or("BAD_REQUEST")?;
    if array.is_empty() || array.len() > crate::keysyms::MAX_COMBO_LEN {
        return Err("BAD_REQUEST");
    }
    array
        .iter()
        .map(|v| {
            v.as_str()
                .filter(|s| !s.is_empty() && s.len() <= 16)
                .map(str::to_owned)
                .ok_or("BAD_REQUEST")
        })
        .collect()
}

// Drive 1.2b: wire-level shape only (a non-empty JSON string, within a generous byte
// bound so a client can't force a huge allocation before the real character-count limit
// even runs) — `BAD_REQUEST` for anything else. Whether every CHARACTER is within the
// supported range, resolvable under the current keymap, and within `MAX_TYPE_LEN` is
// `keysyms::resolve_text`'s job, reported as `TEXT_UNSUPPORTED`, never this.
fn parse_text(params: &Value) -> Result<String, &'static str> {
    params["text"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= crate::keysyms::MAX_TYPE_LEN * 4)
        .map(str::to_owned)
        .ok_or("BAD_REQUEST")
}

// The one piece of machinery act_move/act_click share: permission + dedup bookkeeping,
// a worker thread that owns the backend lock for the duration of the action (serializing
// physical events with capture and with each other, exactly like observe() already
// serializes captures), and cooperative cancellation checked before every individual
// physical event the closure sends — never only once up front.
// Checked FIRST by every actuation entry point, before anything else (frame lookup
// included) — a client must never learn more about why an action would fail (e.g. which
// specific frame/geometry problem it has) than "not authorized at all" when it isn't
// even authorized in the first place. `actuate()` re-checks this itself too when called
// directly (as the dedup/cancellation tests below do) — redundant from act_move/
// act_click's own call sites, but never wrong, and it's what keeps `actuate()` safe to
// call on its own.
// Review fix (conditions 1/2): validated against the emergency generation read FRESH at
// this exact call — never a value captured earlier and compared against itself, which
// would trivially always match and catch nothing (a grant's authorization can only ever
// go stale relative to the LIVE generation at the moment each check runs, not relative
// to whatever generation happened to be current when some EARLIER check captured it —
// `actuate`'s own re-verification and the worker's per-event check each take a fresh
// reading of their own, for exactly this reason; see their own call sites).
fn require_actuation_ready(service: &Service, sid: &str) -> Result<Ticket, &'static str> {
    // Drive 1.1c: checked before the generic availability gate specifically so a client
    // can distinguish "temporarily stopped, may recover" from "never available in this
    // build" — `actuation_physically_available` itself already folds `is_stopped` in, so
    // this is purely about reporting the more specific of the two reasons when both apply.
    if service.emergency.is_stopped() {
        return Err("EMERGENCY_STOPPED");
    }
    if !service.actuation_physically_available() {
        return Err("ACTUATION_UNSUPPORTED");
    }
    service
        .state
        .lock()
        .unwrap()
        .act_ticket_valid_at(sid, service.emergency.generation())
        .ok_or("ACTUATION_NOT_AUTHORIZED")
}

// Maps an `ActionLookup` to its outcome if one is already decided — `None` only for
// `Fresh`, meaning the caller must still admit and run a genuinely new action. Shared
// between `peek_cached_action` (checked before a new action's frame is even looked up —
// see its own doc comment) and `actuate`'s own admission, so the two can never disagree
// about what counts as "already known".
fn cached_action_result(lookup: ActionLookup) -> Option<Result<Value, &'static str>> {
    match lookup {
        ActionLookup::Fresh => None,
        ActionLookup::InFlight | ActionLookup::Known(ActionStatus::Pending, _) => Some(Err("BUSY")),
        ActionLookup::Conflict => Some(Err("ACTION_ID_CONFLICT")),
        ActionLookup::Known(ActionStatus::Succeeded, _) => Some(Ok(json!({}))),
        ActionLookup::Known(ActionStatus::Uncertain, _) => Some(Err("ACTION_UNCERTAIN")),
        ActionLookup::Known(ActionStatus::Rejected, error) => {
            Some(Err(error.unwrap_or("INTERNAL")))
        }
    }
}

// Review fix: a replay of a clientActionId whose outcome is already known (Succeeded/
// Rejected/Uncertain) must resolve from the dedup table alone — it must never be blocked
// by requiring the ORIGINAL frame it referenced to still be valid. Only a genuinely
// `Fresh` action needs a live frame, to build the target it is about to execute against.
// Called by act_move/act_click BEFORE they ever look up a frame, so a known outcome short
// circuits there and never touches frame validity at all.
fn peek_cached_action(
    service: &Service,
    sid: &str,
    client_action_id: &str,
    hash: u64,
) -> Result<Option<Result<Value, &'static str>>, &'static str> {
    let lookup = service
        .state
        .lock()
        .unwrap()
        .action_lookup(sid, client_action_id, hash)
        .ok_or("SESSION_UNAVAILABLE")?;
    Ok(cached_action_result(lookup))
}

// Bundles the pieces of a single actuation request's identity that must travel together
// end-to-end (admission through to the worker) — kept as one struct rather than more
// positional arguments to `actuate`.
struct ActionRequest<'a> {
    ticket: Ticket,
    client_action_id: &'a str,
    hash: u64,
    anchor_frame_id: Option<&'a str>,
}

fn actuate<F>(
    service: &Service,
    sid: &str,
    socket: &UnixStream,
    request: ActionRequest,
    run: F,
) -> Result<Value, &'static str>
where
    F: FnOnce(&mut Backend, &dyn Fn() -> bool) -> Result<(), ActuationFailure> + Send + 'static,
{
    let ActionRequest {
        ticket,
        client_action_id,
        hash,
        anchor_frame_id,
    } = request;
    if !service.actuation_physically_available() {
        return Err("ACTUATION_UNSUPPORTED");
    }

    // Lookup and (if Fresh) begin under the SAME lock acquisition — two concurrent
    // requests for the same clientActionId must never both observe Fresh. Also, under
    // that SAME acquisition, re-verify that `ticket` — captured once by the caller at the
    // very start of this request, before any frame lookup — is STILL the session's
    // current, USABLE actuation grant, validated against the emergency generation read
    // FRESH right here (never a value captured earlier — see `require_actuation_ready`'s
    // own doc comment for why that would catch nothing).
    //
    // Review fix (single generation end-to-end, extended for conditions 1/2): a
    // revoke+reauthorize race landing between the caller's initial admission check and
    // this point must never let the request silently adopt a different generation's
    // authorization — nor may an emergency stop that happened in that same window leave
    // a stale-but-still-matching ticket looking valid. Both are refused identically,
    // exactly as if the request had never been authorized at all.
    //
    // Review fix (round 3, finding 3): `admit()` is called HERE, still inside the SAME
    // lock acquisition that commits `begin_action`'s Pending entry — not after releasing
    // it. The dedup table and the admitted counter must become consistent atomically
    // with respect to any concurrent `clear_emergency_stop`: a version that released the
    // lock first and called `admit()` afterward left a real (if narrow) window in which
    // an action was already Pending in the dedup table but not yet reflected in
    // `admitted_count()` — exactly the kind of uncounted gap `clear_emergency_stop`'s own
    // Phase 1 exists to rule out.
    let admission;
    {
        let mut state = service.state.lock().unwrap();
        if state.act_ticket_valid_at(sid, service.emergency.generation()) != Some(ticket) {
            return Err("ACTUATION_NOT_AUTHORIZED");
        }
        let lookup = state
            .action_lookup(sid, client_action_id, hash)
            .ok_or("SESSION_UNAVAILABLE")?;
        match cached_action_result(lookup) {
            Some(result) => return result,
            None => {
                state.begin_action(sid, client_action_id, hash)?;
                // Drive 1.1c, review condition 2: covers this request from admission
                // through to the WORKER thread's actual completion — not merely until
                // `actuate()` itself returns. The timeout path below returns early while
                // the worker keeps running; moving this into the worker's own closure
                // (further down) means the count only drops once that thread genuinely
                // finishes, which is exactly what `clear_emergency_stop` needs to trust
                // before it will even attempt to confirm the backend is clear. Dropped
                // immediately (via normal early-return scope exit) if we never get as
                // far as spawning a worker at all.
                admission = service.emergency.admit();
            }
        }
    }

    let deadline = Instant::now() + wire::IO_TIMEOUT - Duration::from_millis(150);

    // Review fix: from here on, ANY early return must still resolve the Pending entry
    // just recorded above — leaving it stuck forever would make every future lookup of
    // this id report InFlight, permanently. Both of the next two steps can fail before
    // any physical event could possibly have been attempted, so Rejected is always the
    // correct, safe classification for either.
    let peer = match socket.try_clone() {
        Ok(peer) => peer,
        Err(_) => {
            service.state.lock().unwrap().finish_action(
                sid,
                client_action_id,
                ActionStatus::Rejected,
                Some("INTERNAL"),
            );
            return Err("INTERNAL");
        }
    };

    let backend = Arc::clone(&service.backend);
    let state = Arc::clone(&service.state);
    let emergency = Arc::clone(&service.emergency);
    let session_id = sid.to_owned();
    let anchor_frame_id = anchor_frame_id.map(str::to_owned);
    // Review requirement: a timeout must signal EFFECTIVE cancellation to the worker,
    // not merely abandon the wait — the channel disconnecting tells the worker nothing
    // (it never observes that). This flag is the explicit signal; the worker checks it,
    // alongside its OWN independent deadline check, the ticket, the peer, and (when this
    // action is anchored to one) that the originating frame is still live, before every
    // individual physical event.
    let cancel_requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_cancel_requested = Arc::clone(&cancel_requested);
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    let spawned = thread::Builder::new()
        .name("vision-actuate".into())
        .spawn(move || {
            // Moved in, not just referenced: see `admission`'s own doc comment above —
            // this is what makes the admitted count track the worker's REAL lifetime.
            let _admission = admission;
            let run_inner = || {
                let mut backend = backend.try_lock().map_err(|_| ActuationFailure {
                    code: "BUSY",
                    physical_effect: false,
                })?;
                let cancel = || {
                    worker_cancel_requested.load(Ordering::Acquire)
                        || Instant::now() >= deadline
                        // Drive 1.1c: an emergency stop must halt an in-flight worker
                        // immediately, exactly like any other cancellation source —
                        // lock-free, so a hung backend/session can never prevent it.
                        // Checked first so the common case never needs the state lock
                        // at all; the epoch-aware ticket check right after is defense in
                        // depth for the same guarantee (conditions 1/2), not redundant
                        // work the fast path can skip relying on alone.
                        || emergency.is_stopped()
                        || state.lock().unwrap().act_ticket_valid_at(&session_id, emergency.generation()) != Some(ticket)
                        || !peer_open(&peer)
                        || anchor_frame_id.as_deref().is_some_and(|fid| {
                            state
                                .lock()
                                .unwrap()
                                .frame(&session_id, fid, Instant::now())
                                .is_none()
                        })
                };
                run(&mut backend, &cancel)
            };
            let _ = send.send(run_inner());
        });
    if spawned.is_err() {
        service.state.lock().unwrap().finish_action(
            sid,
            client_action_id,
            ActionStatus::Rejected,
            Some("INTERNAL"),
        );
        return Err("INTERNAL");
    }

    // A result that only reaches us once we're already AT OR PAST our own deadline is
    // just as untrustworthy as a genuine `recv_timeout` expiry — the worker's own
    // independent deadline check (see its `cancel` closure below) and this dispatcher's
    // wait share the exact same `deadline` instant, so which of the two notices it first
    // is a race against OS/thread scheduling, not a meaningful distinction a client
    // should ever observe. Both are folded into the identical non-retryable outcome.
    let outcome = match receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(outcome) if Instant::now() < deadline => outcome,
        _ => {
            cancel_requested.store(true, Ordering::Release);
            // The worker is still running and will stop at its next per-event check —
            // its eventual outcome is genuinely unknown from here, so this action's
            // recorded status must be Uncertain, never silently "cancelled cleanly".
            // Review fix: the error returned to the client must itself be the
            // non-retryable ACTION_UNCERTAIN, never TIMEOUT (defined elsewhere as
            // retryable — exactly wrong for an action whose physical effect is unknown).
            service.state.lock().unwrap().finish_action(
                sid,
                client_action_id,
                ActionStatus::Uncertain,
                None,
            );
            return Err("ACTION_UNCERTAIN");
        }
    };

    let (status, error) = match &outcome {
        Ok(()) => (ActionStatus::Succeeded, None),
        Err(failure) if failure.physical_effect => (ActionStatus::Uncertain, None),
        Err(failure) => (ActionStatus::Rejected, Some(failure.code)),
    };
    service
        .state
        .lock()
        .unwrap()
        .finish_action(sid, client_action_id, status, error);

    match outcome {
        Ok(()) => Ok(json!({})),
        Err(failure) if failure.physical_effect => Err("ACTION_UNCERTAIN"),
        Err(failure) => Err(failure.code),
    }
}

fn act_move(
    service: &Service,
    sid: &str,
    socket: &UnixStream,
    params: &Value,
) -> Result<Value, &'static str> {
    // Review fix (single generation end-to-end, extended for conditions 1/2): captured
    // ONCE, here, and threaded through to `actuate()` rather than re-derived there — see
    // `actuate`'s own doc comment for why a second independent fetch would be unsafe.
    let ticket = require_actuation_ready(service, sid)?;
    let fid = frame_id(params)?;
    let [x, y] = parse_point(params)?;
    let client_action_id = client_action_id(params)?;
    let hash = params_hash(&["move", fid, &x.to_string(), &y.to_string()]);
    // Review fix: a replay of an already-known outcome must resolve here, before ever
    // requiring `fid` to still reference a live frame.
    if let Some(cached) = peek_cached_action(service, sid, client_action_id, hash)? {
        return cached;
    }
    let (anchor_rect, frame_size) = frame_anchor(service, sid, fid)?;
    let target = ActuationTarget {
        anchor_rect,
        frame_size,
        point: [x, y],
    };
    actuate(
        service,
        sid,
        socket,
        ActionRequest {
            ticket,
            client_action_id,
            hash,
            anchor_frame_id: Some(fid),
        },
        move |backend, cancel| backend.act_move(target, cancel),
    )
}

fn act_click(
    service: &Service,
    sid: &str,
    socket: &UnixStream,
    params: &Value,
) -> Result<Value, &'static str> {
    let ticket = require_actuation_ready(service, sid)?;
    let fid = frame_id(params)?;
    let [x, y] = parse_point(params)?;
    let button = parse_button(params)?;
    let client_action_id = client_action_id(params)?;
    let button_name = params["button"].as_str().unwrap_or("");
    let hash = params_hash(&["click", fid, &x.to_string(), &y.to_string(), button_name]);
    if let Some(cached) = peek_cached_action(service, sid, client_action_id, hash)? {
        return cached;
    }
    let (anchor_rect, frame_size) = frame_anchor(service, sid, fid)?;
    let target = ActuationTarget {
        anchor_rect,
        frame_size,
        point: [x, y],
    };
    let owner = sid.to_owned();
    actuate(
        service,
        sid,
        socket,
        ActionRequest {
            ticket,
            client_action_id,
            hash,
            anchor_frame_id: Some(fid),
        },
        move |backend, cancel| backend.act_click(target, button, &owner, cancel),
    )
}

// Drive 1.2a: a key combination, anchored to `frameId` exactly like act_click/act_move
// (so a stale/expired capture is caught the same way, via `frame_anchor`'s own
// liveness check) — but, unlike them, the anchor's geometry itself is never used: a
// keyboard action cares about input FOCUS (verified inside `X11::act_key`), not a
// point in space. `frame_anchor`'s `(anchor_rect, frame_size)` are intentionally
// discarded here.
fn act_key(
    service: &Service,
    sid: &str,
    socket: &UnixStream,
    params: &Value,
) -> Result<Value, &'static str> {
    let ticket = require_actuation_ready(service, sid)?;
    let fid = frame_id(params)?;
    let keys = parse_keys(params)?;
    let client_action_id = client_action_id(params)?;
    let hash = params_hash(&["key", fid, &keys.join("+")]);
    if let Some(cached) = peek_cached_action(service, sid, client_action_id, hash)? {
        return cached;
    }
    let _ = frame_anchor(service, sid, fid)?;
    let owner = sid.to_owned();
    actuate(
        service,
        sid,
        socket,
        ActionRequest {
            ticket,
            client_action_id,
            hash,
            anchor_frame_id: Some(fid),
        },
        move |backend, cancel| backend.act_key(&keys, &owner, cancel),
    )
}

// Drive 1.2b: a short string of text, anchored to `frameId` exactly like
// act_click/act_move/act_key — but, like act_key, the anchor's geometry is never used:
// typing cares about input FOCUS (verified inside `X11::act_type`), not a point in
// space. `frame_anchor`'s `(anchor_rect, frame_size)` are intentionally discarded here.
fn act_type(
    service: &Service,
    sid: &str,
    socket: &UnixStream,
    params: &Value,
) -> Result<Value, &'static str> {
    let ticket = require_actuation_ready(service, sid)?;
    let fid = frame_id(params)?;
    let text = parse_text(params)?;
    let client_action_id = client_action_id(params)?;
    let hash = params_hash(&["type", fid, &text]);
    if let Some(cached) = peek_cached_action(service, sid, client_action_id, hash)? {
        return cached;
    }
    let _ = frame_anchor(service, sid, fid)?;
    let owner = sid.to_owned();
    actuate(
        service,
        sid,
        socket,
        ActionRequest {
            ticket,
            client_action_id,
            hash,
            anchor_frame_id: Some(fid),
        },
        move |backend, cancel| backend.act_type(&text, &owner, cancel),
    )
}

// Deliberately bypasses the ticket/dedup machinery above entirely — this is the one
// actuation operation whose whole purpose is to work regardless of authorization state,
// exactly like `backend.release_all()` itself (see capture/mod.rs's doc comment). Gated
// on backend PRESENCE only (review condition 4), not full physical availability — there
// is nothing to release defensively on a service with no real backend at all, but an
// active emergency stop or pending recovery must never itself block the one operation
// whose whole purpose is making things safer, not actuating anything new.
//
// Review fix: scoped to the CALLING session's own resources only — a session can never
// release (or even learn about) anything another session is responsible for. If nothing
// is held, or whatever is held belongs to a different session, this is a safe no-op
// success, never an error and never a side channel revealing another session's state.
fn act_release_all(service: &Service, sid: &str) -> Result<Value, &'static str> {
    if !service.actuation_backend_present() {
        return Err("ACTUATION_UNSUPPORTED");
    }
    let mut backend = service.backend.try_lock().map_err(|_| "BUSY")?;
    if !backend.release_all(sid) {
        return Err("ACTION_UNCERTAIN");
    }
    Ok(json!({}))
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

    // --- Drive 1.1b: actuation dispatch — called directly, bypassing the wire/session
    // loop entirely (these are plain Rust function calls into the same module, exactly
    // like the Xvfb tests in capture/x11.rs call X11's methods directly). A bare
    // UnixStream::pair() is enough to satisfy `socket: &UnixStream` (peer_open/try_clone)
    // without needing a running session() thread on the other end.

    fn opaque_frame_id() -> String {
        "0".repeat(32)
    }

    #[test]
    fn act_ops_refuse_physical_availability_by_default_even_with_every_other_condition_met() {
        // The single most important guarantee of this entire entry: with the boot flag
        // on AND a valid actuation grant, the real dispatch path for all three
        // operations still refuses — there is no real-build path that reaches the
        // physical backend. (force_actuation_reachable, the only thing that could ever
        // flip this, defaults to false and is touched nowhere in this test.)
        let service = Service::new(Backend::Fixture, true);
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        assert!(service.state.lock().unwrap().set_act_grant(&id, true));
        let (stream, _peer) = UnixStream::pair().unwrap();

        let move_params =
            json!({"frameId": opaque_frame_id(), "x": 1, "y": 1, "clientActionId": "a1"});
        assert_eq!(
            act_move(&service, &id, &stream, &move_params),
            Err("ACTUATION_UNSUPPORTED")
        );
        let click_params = json!({"frameId": opaque_frame_id(), "x": 1, "y": 1, "button": "left", "clientActionId": "a2"});
        assert_eq!(
            act_click(&service, &id, &stream, &click_params),
            Err("ACTUATION_UNSUPPORTED")
        );
        let key_params =
            json!({"frameId": opaque_frame_id(), "keys": ["ctrl", "c"], "clientActionId": "a3"});
        assert_eq!(
            act_key(&service, &id, &stream, &key_params),
            Err("ACTUATION_UNSUPPORTED")
        );
        let type_params =
            json!({"frameId": opaque_frame_id(), "text": "hola", "clientActionId": "a4"});
        assert_eq!(
            act_type(&service, &id, &stream, &type_params),
            Err("ACTUATION_UNSUPPORTED")
        );
        assert_eq!(act_release_all(&service, &id), Err("ACTUATION_UNSUPPORTED"));
    }

    #[test]
    fn act_key_requires_an_active_actuation_ticket() {
        let service = Service::new(Backend::Fixture, true);
        *service.force_actuation_reachable.lock().unwrap() = true;
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        // Deliberately no act_grant at all.
        let (stream, _peer) = UnixStream::pair().unwrap();
        let params =
            json!({"frameId": opaque_frame_id(), "keys": ["ctrl", "c"], "clientActionId": "a1"});
        assert_eq!(
            act_key(&service, &id, &stream, &params),
            Err("ACTUATION_NOT_AUTHORIZED")
        );
    }

    // Drive 1.2a: the wire-level shape check (`parse_keys`) runs AFTER
    // `require_actuation_ready`, exactly like `parse_point`/`parse_button` for
    // act_move/act_click — reached here via a granted, reachable session so the
    // malformed `keys` array itself is what's being exercised.
    #[test]
    fn act_key_rejects_a_malformed_keys_array_at_the_wire_level() {
        let service = Service::new(Backend::Fixture, true);
        *service.force_actuation_reachable.lock().unwrap() = true;
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        assert!(service.state.lock().unwrap().set_act_grant(&id, true));
        let (stream, _peer) = UnixStream::pair().unwrap();

        let empty = json!({"frameId": opaque_frame_id(), "keys": [], "clientActionId": "a1"});
        assert_eq!(act_key(&service, &id, &stream, &empty), Err("BAD_REQUEST"));

        let too_many = json!({
            "frameId": opaque_frame_id(),
            "keys": ["ctrl", "alt", "shift", "super", "c"],
            "clientActionId": "a2",
        });
        assert_eq!(
            act_key(&service, &id, &stream, &too_many),
            Err("BAD_REQUEST")
        );

        let not_strings = json!({
            "frameId": opaque_frame_id(),
            "keys": ["ctrl", 5],
            "clientActionId": "a3",
        });
        assert_eq!(
            act_key(&service, &id, &stream, &not_strings),
            Err("BAD_REQUEST")
        );
    }

    #[test]
    fn act_type_requires_an_active_actuation_ticket() {
        let service = Service::new(Backend::Fixture, true);
        *service.force_actuation_reachable.lock().unwrap() = true;
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        // Deliberately no act_grant at all.
        let (stream, _peer) = UnixStream::pair().unwrap();
        let params = json!({"frameId": opaque_frame_id(), "text": "hola", "clientActionId": "a1"});
        assert_eq!(
            act_type(&service, &id, &stream, &params),
            Err("ACTUATION_NOT_AUTHORIZED")
        );
    }

    // Drive 1.2b: the wire-level shape check (`parse_text`) runs AFTER
    // `require_actuation_ready`, exactly like `parse_keys` for act_key — reached here via
    // a granted, reachable session so the malformed `text` itself is what's exercised.
    // Whether individual CHARACTERS are supported is `keysyms::resolve_text`'s job
    // (`TEXT_UNSUPPORTED`), never this.
    #[test]
    fn act_type_rejects_malformed_text_at_the_wire_level() {
        let service = Service::new(Backend::Fixture, true);
        *service.force_actuation_reachable.lock().unwrap() = true;
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        assert!(service.state.lock().unwrap().set_act_grant(&id, true));
        let (stream, _peer) = UnixStream::pair().unwrap();

        let empty = json!({"frameId": opaque_frame_id(), "text": "", "clientActionId": "a1"});
        assert_eq!(act_type(&service, &id, &stream, &empty), Err("BAD_REQUEST"));

        let not_a_string = json!({
            "frameId": opaque_frame_id(),
            "text": 5,
            "clientActionId": "a2",
        });
        assert_eq!(
            act_type(&service, &id, &stream, &not_a_string),
            Err("BAD_REQUEST")
        );

        let way_too_long = json!({
            "frameId": opaque_frame_id(),
            "text": "a".repeat(crate::keysyms::MAX_TYPE_LEN * 4 + 1),
            "clientActionId": "a3",
        });
        assert_eq!(
            act_type(&service, &id, &stream, &way_too_long),
            Err("BAD_REQUEST")
        );
    }

    #[test]
    fn act_move_requires_an_active_actuation_ticket() {
        let service = Service::new(Backend::Fixture, true);
        *service.force_actuation_reachable.lock().unwrap() = true;
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        // Deliberately no act_grant at all.
        let (stream, _peer) = UnixStream::pair().unwrap();
        let params = json!({"frameId": opaque_frame_id(), "x": 1, "y": 1, "clientActionId": "a1"});
        assert_eq!(
            act_move(&service, &id, &stream, &params),
            Err("ACTUATION_NOT_AUTHORIZED")
        );
    }

    #[test]
    fn revoking_actuation_blocks_further_actions_immediately() {
        let service = Service::new(Backend::Fixture, true);
        *service.force_actuation_reachable.lock().unwrap() = true;
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        assert!(service.state.lock().unwrap().set_act_grant(&id, true));
        assert!(service.state.lock().unwrap().set_act_grant(&id, false));
        let (stream, _peer) = UnixStream::pair().unwrap();
        let params = json!({"frameId": opaque_frame_id(), "x": 1, "y": 1, "clientActionId": "a1"});
        assert_eq!(
            act_move(&service, &id, &stream, &params),
            Err("ACTUATION_NOT_AUTHORIZED"),
            "a revoked actuation grant must refuse the very next action, not just future ones after some delay"
        );
    }

    #[test]
    fn a_frame_with_no_coordinate_anchor_refuses_actuation() {
        // The fixture backend's own frames always have anchor: None (capture/mod.rs) —
        // there is no real window to transform coordinates against. This is the
        // guarantee that makes "actuation reachable, backend still fixture" safe: even
        // with everything else authorized, there is nothing coherent to act on.
        let service = Service::new(Backend::Fixture, true);
        *service.force_actuation_reachable.lock().unwrap() = true;
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        assert!(service.state.lock().unwrap().set_grant(&id, true));
        assert!(service.state.lock().unwrap().set_act_grant(&id, true));
        let capture_ticket = service.state.lock().unwrap().ticket(&id).unwrap();
        let pixels: Arc<[u8]> = vec![0; crate::fixture::FRAME_BYTES].into();
        let frame_id = service
            .state
            .lock()
            .unwrap()
            .insert(
                &id,
                capture_ticket,
                pixels,
                [crate::fixture::WIDTH, crate::fixture::HEIGHT],
                None,
                Instant::now(),
            )
            .unwrap();

        let (stream, _peer) = UnixStream::pair().unwrap();
        let params = json!({"frameId": frame_id, "x": 1, "y": 1, "clientActionId": "a1"});
        assert_eq!(
            act_move(&service, &id, &stream, &params),
            Err("ACTUATION_UNSUPPORTED")
        );
    }

    #[test]
    fn an_expired_or_unknown_frame_is_refused_before_any_actuation_is_attempted() {
        let service = Service::new(Backend::Fixture, true);
        *service.force_actuation_reachable.lock().unwrap() = true;
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        assert!(service.state.lock().unwrap().set_act_grant(&id, true));
        let (stream, _peer) = UnixStream::pair().unwrap();
        // A well-formed but never-issued frame id.
        let params = json!({"frameId": opaque_frame_id(), "x": 1, "y": 1, "clientActionId": "a1"});
        assert_eq!(
            act_move(&service, &id, &stream, &params),
            Err("FRAME_UNAVAILABLE")
        );
    }

    #[test]
    fn dedup_prevents_re_execution_within_a_generation_and_rejects_replay_after_reauthorization() {
        // Review fix: a clientActionId is claimed PERMANENTLY for a session's lifetime —
        // revoking and reauthorizing actuation must never turn an old request back into a
        // replayable "fresh" one. This is the corrected behavior replacing the previous
        // (insecure) test of the same scenario.
        let service = Service::new(Backend::Fixture, true);
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        *service.force_actuation_reachable.lock().unwrap() = true;
        assert!(service.state.lock().unwrap().set_act_grant(&id, true));
        let ticket = service.state.lock().unwrap().act_ticket(&id).unwrap();
        let (stream, _peer) = UnixStream::pair().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));

        let run = |calls: Arc<AtomicUsize>| {
            move |_backend: &mut Backend, _cancel: &dyn Fn() -> bool| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        };

        assert_eq!(
            actuate(
                &service,
                &id,
                &stream,
                ActionRequest {
                    ticket,
                    client_action_id: "a1",
                    hash: 42,
                    anchor_frame_id: None,
                },
                run(Arc::clone(&calls))
            ),
            Ok(json!({}))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The identical id, same parameters hash, same generation: must return the
        // cached result without invoking the closure a second time.
        assert_eq!(
            actuate(
                &service,
                &id,
                &stream,
                ActionRequest {
                    ticket,
                    client_action_id: "a1",
                    hash: 42,
                    anchor_frame_id: None,
                },
                run(Arc::clone(&calls))
            ),
            Ok(json!({}))
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a repeated clientActionId must never re-execute"
        );

        // Revoke + reauthorize: a brand new generation. The exact same client-chosen id
        // must NOT be treated as fresh — it must still resolve to its original recorded
        // outcome, and the closure must never be invoked again.
        assert!(service.state.lock().unwrap().set_act_grant(&id, false));
        assert!(service.state.lock().unwrap().set_act_grant(&id, true));
        let new_ticket = service.state.lock().unwrap().act_ticket(&id).unwrap();

        assert_eq!(
            actuate(
                &service,
                &id,
                &stream,
                ActionRequest {
                    ticket: new_ticket,
                    client_action_id: "a1",
                    hash: 42,
                    anchor_frame_id: None,
                },
                |_: &mut Backend, _: &dyn Fn() -> bool| unreachable!(
                    "reauthorization must never turn a previously-used clientActionId back into a replayable one"
                ),
            ),
            Ok(json!({}))
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a reused clientActionId must never re-execute, even across a brand new authorization generation"
        );
    }

    #[test]
    fn a_dispatcher_timeout_marks_the_action_uncertain_and_actually_stops_the_worker() {
        // Review requirement: a timeout must signal EFFECTIVE cancellation to the
        // worker, not merely abandon the wait.
        let service = Service::new(Backend::Fixture, true);
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        *service.force_actuation_reachable.lock().unwrap() = true;
        assert!(service.state.lock().unwrap().set_act_grant(&id, true));
        let ticket = service.state.lock().unwrap().act_ticket(&id).unwrap();
        let (stream, _peer) = UnixStream::pair().unwrap();

        let worker_saw_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_cancel_for_worker = Arc::clone(&worker_saw_cancel);
        let started = Instant::now();
        let result = actuate(
            &service,
            &id,
            &stream,
            ActionRequest {
                ticket,
                client_action_id: "a1",
                hash: 7,
                anchor_frame_id: None,
            },
            move |_backend, cancel| {
                while !cancel() {
                    std::thread::sleep(Duration::from_millis(20));
                }
                saw_cancel_for_worker.store(true, Ordering::SeqCst);
                Err(ActuationFailure {
                    code: "ACTION_CANCELLED",
                    physical_effect: false,
                })
            },
        );
        let elapsed = started.elapsed();

        // Review fix: a timed-out actuation must report a non-retryable
        // ACTION_UNCERTAIN, never the (retryable, observation-only) TIMEOUT code.
        assert_eq!(result, Err("ACTION_UNCERTAIN"));
        assert!(
            elapsed < wire::IO_TIMEOUT,
            "the dispatcher must give up at its own deadline, not wait out the worker: took {elapsed:?}"
        );

        let notice_deadline = Instant::now() + Duration::from_secs(1);
        while !worker_saw_cancel.load(Ordering::SeqCst) && Instant::now() < notice_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            worker_saw_cancel.load(Ordering::SeqCst),
            "the worker must actually stop upon the dispatcher's timeout, not be left running unaware"
        );

        assert_eq!(
            service.state.lock().unwrap().action_lookup(&id, "a1", 7),
            Some(ActionLookup::Known(ActionStatus::Uncertain, None)),
            "a timed-out action's outcome is genuinely unknown — never recorded as succeeded, cleanly rejected, or silently dropped"
        );
    }

    #[test]
    fn a_rejected_action_before_any_physical_event_preserves_its_exact_error_code_on_replay() {
        let service = Service::new(Backend::Fixture, true);
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        *service.force_actuation_reachable.lock().unwrap() = true;
        assert!(service.state.lock().unwrap().set_act_grant(&id, true));
        let ticket = service.state.lock().unwrap().act_ticket(&id).unwrap();
        let (stream, _peer) = UnixStream::pair().unwrap();

        let reject = |_backend: &mut Backend, _cancel: &dyn Fn() -> bool| {
            Err(ActuationFailure {
                code: "TARGET_OCCLUDED",
                physical_effect: false,
            })
        };
        assert_eq!(
            actuate(
                &service,
                &id,
                &stream,
                ActionRequest {
                    ticket,
                    client_action_id: "a1",
                    hash: 1,
                    anchor_frame_id: None,
                },
                reject
            ),
            Err("TARGET_OCCLUDED")
        );
        // Replaying the same id+params must report the SAME specific reason, not a
        // generic failure — and, implicitly, without invoking the closure again (there
        // is no closure passed this time at all, so re-execution is structurally
        // impossible to express by accident here).
        assert_eq!(
            actuate(
                &service,
                &id,
                &stream,
                ActionRequest {
                    ticket,
                    client_action_id: "a1",
                    hash: 1,
                    anchor_frame_id: None,
                },
                |_: &mut Backend, _: &dyn Fn() -> bool| unreachable!(
                    "a Known(Rejected) lookup must short-circuit before ever calling this"
                ),
            ),
            Err("TARGET_OCCLUDED")
        );
    }

    #[test]
    fn an_uncertain_action_is_reported_consistently_and_is_never_silently_replayed() {
        let service = Service::new(Backend::Fixture, true);
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        *service.force_actuation_reachable.lock().unwrap() = true;
        assert!(service.state.lock().unwrap().set_act_grant(&id, true));
        let ticket = service.state.lock().unwrap().act_ticket(&id).unwrap();
        let (stream, _peer) = UnixStream::pair().unwrap();

        let uncertain = |_backend: &mut Backend, _cancel: &dyn Fn() -> bool| {
            Err(ActuationFailure {
                code: "INTERNAL",
                physical_effect: true,
            })
        };
        assert_eq!(
            actuate(
                &service,
                &id,
                &stream,
                ActionRequest {
                    ticket,
                    client_action_id: "a1",
                    hash: 1,
                    anchor_frame_id: None,
                },
                uncertain
            ),
            Err("ACTION_UNCERTAIN")
        );
        assert_eq!(
            actuate(
                &service,
                &id,
                &stream,
                ActionRequest {
                    ticket,
                    client_action_id: "a1",
                    hash: 1,
                    anchor_frame_id: None,
                },
                |_: &mut Backend, _: &dyn Fn() -> bool| unreachable!(
                    "an uncertain outcome must never be retried automatically"
                ),
            ),
            Err("ACTION_UNCERTAIN")
        );
    }

    #[test]
    fn reusing_a_client_action_id_with_different_parameters_is_a_conflict() {
        // Exercised at the actuate() level directly: act_move/act_click's own pre-flight
        // validation (frame lookup, param parsing) happens BEFORE actuate() is ever
        // called, so a failure there never touches the dedup table at all — by design,
        // only requests that actually reach dispatch participate in dedup. This test
        // is about THAT layer's own conflict detection, not the wrapper's validation.
        let service = Service::new(Backend::Fixture, true);
        *service.force_actuation_reachable.lock().unwrap() = true;
        let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
        assert!(service.state.lock().unwrap().set_act_grant(&id, true));
        let ticket = service.state.lock().unwrap().act_ticket(&id).unwrap();
        let (stream, _peer) = UnixStream::pair().unwrap();

        assert_eq!(
            actuate(
                &service,
                &id,
                &stream,
                ActionRequest {
                    ticket,
                    client_action_id: "shared-id",
                    hash: 1,
                    anchor_frame_id: None,
                },
                |_, _| Ok(())
            ),
            Ok(json!({}))
        );
        assert_eq!(
            actuate(
                &service,
                &id,
                &stream,
                ActionRequest {
                    ticket,
                    client_action_id: "shared-id",
                    hash: 2,
                    anchor_frame_id: None,
                },
                |_: &mut Backend, _: &dyn Fn() -> bool| unreachable!(
                    "a conflicting id+params pair must be refused before invoking the closure"
                ),
            ),
            Err("ACTION_ID_CONFLICT"),
            "the same clientActionId with a different parameter hash must never be treated as the same action"
        );
    }

    #[test]
    fn act_release_all_requires_physical_availability_but_never_a_ticket() {
        // release_all is deliberately NOT gated by an actuation ticket (see its own doc
        // comment) — only by physical availability, which in every real build is the
        // one gate nothing in this codebase can turn on. With the test-only override
        // flipped on, it must succeed with no grant at all.
        let service = Service::new(Backend::Fixture, true);
        assert_eq!(
            act_release_all(&service, "no-session"),
            Err("ACTUATION_UNSUPPORTED")
        );
        *service.force_actuation_reachable.lock().unwrap() = true;
        // No session, no grant of any kind — release_all still runs (a no-op on the
        // fixture backend, which never holds anything).
        assert_eq!(act_release_all(&service, "no-session"), Ok(json!({})));
    }

    // Review fix (disconnect cleanup): real-Xvfb regression for
    // `release_actuator_on_disconnect`. Mirrors capture::x11's own Xvfb test convention
    // (only runs under AIVOR_TEST_XVFB=1, skips cleanly otherwise) — see docs/VISION-3.md.
    mod disconnect_cleanup {
        use super::*;
        use crate::capture::X11;
        use std::{
            io::{BufRead, BufReader},
            process::{Child, ChildStdout, Command, Stdio},
        };

        fn xvfb_ready() -> Option<String> {
            if std::env::var("AIVOR_TEST_XVFB").ok().as_deref() != Some("1") {
                return None;
            }
            std::env::var("DISPLAY").ok().filter(|d| d.starts_with(':'))
        }

        struct Fixture {
            child: Child,
            stdout: BufReader<ChildStdout>,
        }

        impl Fixture {
            fn spawn() -> Self {
                let mut child = Command::new("python3")
                    .arg(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/tests/x11_click_fixture.py"
                    ))
                    .args(["420", "270"])
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("failed to spawn GTK fixture — requires python3 + PyGObject + Gtk3");
                let stdout = BufReader::new(child.stdout.take().unwrap());
                Self { child, stdout }
            }

            fn window(&mut self) -> u32 {
                let mut line = String::new();
                self.stdout
                    .read_line(&mut line)
                    .expect("fixture stdout closed unexpectedly");
                let value: Value = serde_json::from_str(line.trim()).unwrap();
                value["window"].as_u64().unwrap() as u32
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        // Presses a real button and arms a synthetic release failure (see
        // capture::x11::force_send_failure_in) so the press lands for real on the X
        // server but its own release attempt fails — leaving a genuinely retained
        // button, exactly the scenario a departing session could leave behind.
        fn leave_a_retained_button(x11: &mut X11, owner: &str) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let snapshot = x11
                .capture(deadline, &|| true)
                .expect("capture must succeed against the real fixture window");
            let target = ActuationTarget {
                anchor_rect: snapshot.window_rect.unwrap(),
                frame_size: [snapshot.width, snapshot.height],
                point: [(snapshot.width / 2) as i64, (snapshot.height / 2) as i64],
            };
            x11.force_send_failure_in(3); // Motion, Press (real), Release (synthetic failure)
            let result = x11.act_click(target, crate::capture::Button::Left, owner, &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "INTERNAL",
                    physical_effect: true
                }),
                "setup precondition: the release must have failed, leaving a real retained button"
            );
            assert!(
                x11.is_held_by(owner),
                "setup precondition: must be retained"
            );
        }

        #[test]
        fn release_actuator_on_disconnect_releases_a_button_a_departing_session_left_retained() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn();
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            leave_a_retained_button(&mut x11, "session-a");

            let service = Service::new(Backend::X11(Box::new(x11)), true);
            *service.force_actuation_reachable.lock().unwrap() = true;

            release_actuator_on_disconnect(&service, "session-a");

            let backend = service.backend.lock().unwrap();
            let Backend::X11(x11) = &*backend else {
                panic!("expected the X11 backend")
            };
            assert!(
                !x11.is_held_by("session-a"),
                "a departing session's own retained button must be released without any later act_release_all call"
            );
        }

        #[test]
        fn release_actuator_on_disconnect_waits_out_a_worker_still_holding_the_backend_lock() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn();
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            leave_a_retained_button(&mut x11, "session-a");

            let service = Service::new(Backend::X11(Box::new(x11)), true);
            *service.force_actuation_reachable.lock().unwrap() = true;

            thread::scope(|scope| {
                let locker = scope.spawn(|| {
                    let _guard = service.backend.lock().unwrap();
                    thread::sleep(Duration::from_millis(150));
                });
                // Give the locker a head start so the backend lock is actually held by
                // the time cleanup starts — this is what proves cleanup RETRIES rather
                // than giving up on the very first (necessarily failing) try_lock.
                thread::sleep(Duration::from_millis(30));

                release_actuator_on_disconnect(&service, "session-a");

                locker.join().unwrap();
            });

            let backend = service.backend.lock().unwrap();
            let Backend::X11(x11) = &*backend else {
                panic!("expected the X11 backend")
            };
            assert!(
                !x11.is_held_by("session-a"),
                "cleanup must have waited for the lock and actually released the button, not given up instantly"
            );
        }

        // Drive 1.1c, review condition 4: revoking a session's actuation grant must
        // release whatever it retains right away — a STILL-CONNECTED session must never
        // need to disconnect (or call act_release_all itself) just to get this safety
        // net; the server does it proactively as part of handling the revoke itself.
        #[test]
        fn revoke_actuation_releases_a_retained_button_without_the_session_disconnecting() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn();
            let window = fixture.window();
            let x11 = X11::open(&display, window).expect("must bind the real Xvfb window");

            let service = Service::new(Backend::X11(Box::new(x11)), true);
            *service.force_actuation_reachable.lock().unwrap() = true;
            let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
            assert!(service.state.lock().unwrap().set_act_grant(&id, true));

            {
                let mut backend = service.backend.lock().unwrap();
                let Backend::X11(x11) = &mut *backend else {
                    panic!("expected the X11 backend")
                };
                leave_a_retained_button(x11, &id);
            }

            // The control plane's revoke, NOT a disconnect — the session stays fully
            // open throughout.
            assert_eq!(
                control(
                    &service,
                    Role::Control,
                    Some("revoke_actuation"),
                    &json!({ "sessionId": id }),
                ),
                Ok(json!({ "actuationAuthorized": false }))
            );

            let backend = service.backend.lock().unwrap();
            let Backend::X11(x11) = &*backend else {
                panic!("expected the X11 backend")
            };
            assert!(
                !x11.is_held_by(&id),
                "revoking actuation must release what the still-connected session retains"
            );
        }
    }

    // Drive 1.1c: deterministic regressions for the emergency-stop subsystem's
    // interaction with the rest of the server. Pure logic (generation races, monitor
    // health, admission bookkeeping) runs on `Backend::Fixture` via `force_actuation_reachable`
    // — no X server needed, and these always run. The one scenario that genuinely needs a
    // real, physical in-flight actuation (review condition 7's integration test) runs
    // under real Xvfb — see `mid_flight_stop` below, gated like every other Xvfb test in
    // this project.
    mod emergency_tests {
        use super::*;

        #[test]
        fn clear_emergency_stop_requires_the_monitor_to_be_healthy() {
            let service = Service::new(Backend::Fixture, true);
            service.emergency.trigger_stop();
            assert_eq!(
                clear_emergency_stop(&service),
                Err("EMERGENCY_MONITOR_UNAVAILABLE")
            );
        }

        #[test]
        fn clear_emergency_stop_is_idempotent_when_nothing_is_stopped() {
            let service = Service::new(Backend::Fixture, true);
            service.emergency.mark_monitor_healthy();
            assert_eq!(
                clear_emergency_stop(&service),
                Ok(json!({ "emergencyStopped": false }))
            );
        }

        #[test]
        fn clear_emergency_stop_succeeds_and_revokes_every_session_s_grant() {
            let service = Service::new(Backend::Fixture, true);
            service.emergency.mark_monitor_healthy();
            let a = service.state.lock().unwrap().open(Role::Observer).unwrap();
            let b = service.state.lock().unwrap().open(Role::Observer).unwrap();
            assert!(service.state.lock().unwrap().set_act_grant(&a, true));
            assert!(service.state.lock().unwrap().set_act_grant(&b, true));
            service.emergency.trigger_stop();

            assert_eq!(
                clear_emergency_stop(&service),
                Ok(json!({ "emergencyStopped": false }))
            );
            assert!(!service.emergency.is_stopped());
            assert_eq!(
                service.state.lock().unwrap().act_ticket(&a),
                None,
                "review condition 5: a rearm must revoke EVERY session's old grant, not just one"
            );
            assert_eq!(service.state.lock().unwrap().act_ticket(&b), None);
        }

        // Review fix (round 3, finding 3): a `clear_emergency_stop` call that was already
        // queued (waiting on `rearm_lock`) when a FIRST call for the same episode already
        // rearmed it and let a brand-new session authorize must, upon finally acquiring
        // the lock, recognize the episode has moved on and back off completely — never
        // redoing `revoke_all_act_grants` (which would strip the new session's fresh
        // grant) or the backend release. Exercises the REAL `clear_emergency_stop`
        // function and the real `rearm_lock`, not a simulation of the ordering.
        #[test]
        fn a_delayed_clear_never_revokes_a_grant_authorized_after_a_concurrent_rearm_already_succeeded()
         {
            let service = Service::new(Backend::Fixture, true);
            service.emergency.mark_monitor_healthy();
            service.emergency.trigger_stop();
            let generation = service.emergency.generation();

            // Stands in for a first `clear_emergency_stop` call already in its own
            // critical section — real `clear_emergency_stop` would hold this exact lock
            // for the same duration.
            let guard = service.rearm_lock.lock().unwrap();

            let (result, new_session) = thread::scope(|scope| {
                let handle = scope.spawn(|| clear_emergency_stop(&service));

                // Give the delayed call a real head start queuing on the lock, rather
                // than racing to see which gets there first.
                thread::sleep(Duration::from_millis(50));

                // The "first call"'s own work: rearm, then a brand-new session
                // authorizes — exactly what the delayed call must never undo.
                service.state.lock().unwrap().revoke_all_act_grants();
                assert!(service.emergency.try_clear(generation).is_ok());
                let new_session = service.state.lock().unwrap().open(Role::Observer).unwrap();
                let new_epoch = service.emergency.generation();
                assert!(
                    service
                        .state
                        .lock()
                        .unwrap()
                        .set_act_grant_at_epoch(&new_session, new_epoch)
                );

                drop(guard);
                (handle.join().unwrap(), new_session)
            });

            assert_eq!(
                result,
                Ok(json!({ "emergencyStopped": false })),
                "a delayed clear for an already-rearmed episode must report success without redoing anything"
            );
            assert!(
                service
                    .state
                    .lock()
                    .unwrap()
                    .act_ticket_valid_at(&new_session, service.emergency.generation())
                    .is_some(),
                "the delayed clear must never revoke a grant authorized AFTER its own episode was already rearmed"
            );
        }

        // Review fix (round 3, finding 3): `admit()` must be committed inside the SAME
        // lock acquisition as `begin_action`'s Pending entry — proves there is no window
        // in which one is externally observable without the other (an earlier version
        // called `admit()` only after releasing the lock, leaving exactly such a gap).
        #[test]
        fn admission_count_and_the_dedup_pending_entry_become_observable_together() {
            let service = Service::new(Backend::Fixture, true);
            *service.force_actuation_reachable.lock().unwrap() = true;
            let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
            let epoch = service.emergency.generation();
            assert!(
                service
                    .state
                    .lock()
                    .unwrap()
                    .set_act_grant_at_epoch(&id, epoch)
            );
            let ticket = service.state.lock().unwrap().act_ticket(&id).unwrap();
            let (stream, _peer) = UnixStream::pair().unwrap();

            let (release_worker, wait_for_release) = std::sync::mpsc::channel::<()>();
            thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    actuate(
                        &service,
                        &id,
                        &stream,
                        ActionRequest {
                            ticket,
                            client_action_id: "a1",
                            hash: 1,
                            anchor_frame_id: None,
                        },
                        move |_backend, _cancel| {
                            let _ = wait_for_release.recv();
                            Ok(())
                        },
                    )
                });

                let admitted_deadline = Instant::now() + Duration::from_secs(1);
                while service.emergency.admitted_count() == 0 && Instant::now() < admitted_deadline
                {
                    thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(
                    service.emergency.admitted_count(),
                    1,
                    "sanity: admission must have happened"
                );

                let lookup = service.state.lock().unwrap().action_lookup(&id, "a1", 1);
                assert!(
                    matches!(lookup, Some(ActionLookup::InFlight)),
                    "the dedup table must already show this action in flight the instant \
                     admission is externally observable — never one without the other"
                );

                release_worker.send(()).unwrap();
                worker.join().unwrap().unwrap();
            });
        }

        // Review condition 1: capabilities must reflect invalidation THE INSTANT a stop
        // happens — not only after a later rearm gets around to revoking the grant in
        // `State`. `revoke_all_act_grants` only ever runs inside `clear_emergency_stop`;
        // this proves the epoch mechanism alone already makes the grant unusable before
        // that ever runs.
        #[test]
        fn a_grant_reads_as_unauthorized_the_instant_a_stop_happens_before_any_rearm() {
            let service = Service::new(Backend::Fixture, true);
            let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
            let epoch = service.emergency.generation();
            assert!(
                service
                    .state
                    .lock()
                    .unwrap()
                    .set_act_grant_at_epoch(&id, epoch)
            );
            assert!(
                service
                    .state
                    .lock()
                    .unwrap()
                    .act_ticket_valid_at(&id, service.emergency.generation())
                    .is_some(),
                "sanity: valid immediately after granting, before any stop"
            );

            service.emergency.trigger_stop();

            assert_eq!(
                service
                    .state
                    .lock()
                    .unwrap()
                    .act_ticket_valid_at(&id, service.emergency.generation()),
                None,
                "a grant minted under a prior generation must read as unusable the instant \
                 a stop bumps the generation — State itself was never touched"
            );
            // The raw ticket is still physically present in State (revoke_all_act_grants
            // hasn't run — no rearm has happened yet) — proving the invalidation is
            // purely a property of the epoch comparison, not a side effect of something
            // else clearing it.
            assert!(service.state.lock().unwrap().act_ticket(&id).is_some());
        }

        // Review condition 2: binds the grant itself to the emergency generation observed
        // at the moment it's minted, and refuses to report success for a grant that goes
        // stale in the narrow window between committing it and re-checking.
        #[test]
        fn authorize_actuation_reports_the_truth_when_a_stop_lands_right_after_granting() {
            let service = Service::new(Backend::Fixture, true);
            let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
            let epoch = service.emergency.generation();
            // Simulates the race directly at the State level (the same technique already
            // used for the analogous clear-vs-stop race above): the grant commits under
            // `epoch`, then — before anyone re-checks — a stop bumps the generation.
            assert!(
                service
                    .state
                    .lock()
                    .unwrap()
                    .set_act_grant_at_epoch(&id, epoch)
            );
            service.emergency.trigger_stop();
            assert_ne!(
                service.emergency.generation(),
                epoch,
                "sanity: the stop must have actually moved the generation"
            );
            assert_eq!(
                service
                    .state
                    .lock()
                    .unwrap()
                    .act_ticket_valid_at(&id, service.emergency.generation()),
                None,
                "a grant whose epoch is now stale must never be reported as authorized"
            );
        }

        #[test]
        fn authorize_actuation_refuses_outright_when_already_stopped_before_granting() {
            let service = Service::new(Backend::Fixture, true);
            let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
            service.emergency.trigger_stop();
            assert_eq!(
                control(
                    &service,
                    Role::Control,
                    Some("authorize_actuation"),
                    &json!({ "sessionId": id }),
                ),
                Err("EMERGENCY_STOPPED")
            );
            assert_eq!(
                service.state.lock().unwrap().act_ticket(&id),
                None,
                "a refused authorize_actuation must never leave a grant behind at all"
            );
        }

        // Review fix (round 3, finding 2): exercises the REAL `authorize_actuation`
        // control op (not a direct `State` manipulation) with a stop landing in the exact
        // window the old two-separate-reads version left open — between observing
        // "not stopped" and committing the grant. A coherent snapshot must close this:
        // the post-commit re-check must catch it even though the generation value alone
        // (captured by the OLD, buggy code as `epoch` before the stop) would otherwise
        // have looked self-consistent.
        #[test]
        fn authorize_actuation_never_survives_a_stop_landing_between_its_snapshot_and_its_commit() {
            let service = Service::new(Backend::Fixture, true);
            let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
            let epoch_before = service.emergency.generation();
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (resume_tx, resume_rx) = std::sync::mpsc::channel();
            *service.authorize_actuation_gate.lock().unwrap() = Some((entered_tx, resume_rx));

            let result = thread::scope(|scope| {
                let handle = scope.spawn(|| {
                    control(
                        &service,
                        Role::Control,
                        Some("authorize_actuation"),
                        &json!({ "sessionId": id }),
                    )
                });

                entered_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("authorize_actuation must reach its gate before committing");
                // The real stop seam — the same one the monitor itself uses — fired here,
                // squarely inside the window the old code left unguarded.
                let new_generation = service.emergency.trigger_stop();
                assert_ne!(new_generation, epoch_before);

                resume_tx.send(()).unwrap();
                handle.join().unwrap()
            });

            assert_eq!(
                result,
                Err("EMERGENCY_STOPPED"),
                "a stop landing between the snapshot and the commit must never be reported \
                 as a successful authorization"
            );
            assert_eq!(
                service
                    .state
                    .lock()
                    .unwrap()
                    .act_ticket_valid_at(&id, service.emergency.generation()),
                None,
                "the grant minted under the pre-stop epoch must never read as valid at the \
                 post-stop generation"
            );

            // The race must not survive a subsequent rearm either: a same-generation
            // clear must never retroactively make this stale grant valid again.
            service.emergency.mark_monitor_healthy();
            assert!(
                clear_emergency_stop(&service).is_ok(),
                "sanity: the monitor is healthy and nothing is admitted, so the rearm itself \
                 must succeed"
            );
            assert_eq!(
                service
                    .state
                    .lock()
                    .unwrap()
                    .act_ticket_valid_at(&id, service.emergency.generation()),
                None,
                "an authorization racing a stop must never surface as valid again after a rearm"
            );
        }

        // Review condition 2: an admission (ticket+epoch pair captured by
        // `require_actuation_ready`) must be refused by `actuate`'s own re-verification
        // if a stop happens between capture and admission, even though the raw ticket
        // value is unchanged in `State` — proving the worker/admission path is
        // coordinated with the SAME generation mechanism as capabilities/authorization,
        // not just the ticket identity `actuate` already checked before 1.1c.
        #[test]
        fn actuate_refuses_a_stale_epoch_even_when_the_raw_ticket_still_matches() {
            let service = Service::new(Backend::Fixture, true);
            *service.force_actuation_reachable.lock().unwrap() = true;
            let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
            let epoch = service.emergency.generation();
            assert!(
                service
                    .state
                    .lock()
                    .unwrap()
                    .set_act_grant_at_epoch(&id, epoch)
            );
            let ticket = service.state.lock().unwrap().act_ticket(&id).unwrap();
            let (stream, _peer) = UnixStream::pair().unwrap();

            // A stop happens AFTER the caller captured `ticket` via
            // require_actuation_ready, but BEFORE actuate()'s own re-verification — the
            // raw ticket in State is completely unchanged; only the live generation
            // moved, which is exactly what actuate()'s own FRESH read must catch.
            service.emergency.trigger_stop();

            assert_eq!(
                actuate(
                    &service,
                    &id,
                    &stream,
                    ActionRequest {
                        ticket,
                        client_action_id: "a1",
                        hash: 1,
                        anchor_frame_id: None,
                    },
                    |_: &mut Backend, _: &dyn Fn() -> bool| unreachable!(
                        "a stale-epoch admission must be refused before ever invoking the closure"
                    ),
                ),
                Err("ACTUATION_NOT_AUTHORIZED")
            );
        }

        // Review condition 1: a stop occurring in the middle of an otherwise-successful
        // clear attempt must still win — the clear must detect it (via the generation it
        // captured at the start) and refuse, never silently rearming into a state that
        // contradicts the newer stop.
        #[test]
        fn a_stop_that_lands_mid_clear_prevents_that_clear_from_succeeding() {
            let service = Service::new(Backend::Fixture, true);
            service.emergency.mark_monitor_healthy();
            let generation = service.emergency.trigger_stop();
            // Simulates the exact race: by the time a clear attempt reaches its own CAS,
            // a newer stop has already landed — directly exercised at the primitive
            // level (`try_clear`), since reproducing the live interleaving through the
            // bounded retry loop in `clear_emergency_stop` itself would be non-deterministic.
            service.emergency.trigger_stop();
            assert!(service.emergency.try_clear(generation).is_err());
            assert!(service.emergency.is_stopped());
        }

        #[test]
        fn a_dead_monitor_can_never_be_cleared_even_after_marking_it_stopped_only() {
            let service = Service::new(Backend::Fixture, true);
            service.emergency.mark_monitor_healthy();
            service.emergency.mark_monitor_unhealthy_and_stop();
            assert!(service.emergency.is_stopped());
            assert_eq!(
                clear_emergency_stop(&service),
                Err("EMERGENCY_MONITOR_UNAVAILABLE"),
                "a dead monitor must never be clearable — no rearm without restarting the process"
            );
        }

        #[test]
        fn capabilities_reflects_an_active_emergency_stop() {
            let service = Service::new(Backend::Fixture, true);
            *service.force_actuation_reachable.lock().unwrap() = true;
            assert!(!service.emergency.is_stopped());
            assert!(service.actuation_physically_available());
            service.emergency.trigger_stop();
            assert!(service.emergency.is_stopped());
            // The stop must be visible even though the blanket test override would
            // otherwise report full availability — is_stopped() is checked independently
            // (see require_actuation_ready's own doc comment).
        }

        #[test]
        fn act_release_all_keeps_working_during_an_active_emergency_stop() {
            // Review condition 4: a defensive, release-only operation must never itself
            // be blocked by a stop — that would be exactly backwards.
            let service = Service::new(Backend::Fixture, true);
            *service.force_actuation_reachable.lock().unwrap() = true;
            service.emergency.trigger_stop();
            assert_eq!(act_release_all(&service, "no-session"), Ok(json!({})));
        }

        #[test]
        fn authorize_actuation_refuses_while_stopped() {
            let service = Service::new(Backend::Fixture, true);
            let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
            service.emergency.trigger_stop();
            assert_eq!(
                control(
                    &service,
                    Role::Control,
                    Some("authorize_actuation"),
                    &json!({ "sessionId": id }),
                ),
                Err("EMERGENCY_STOPPED")
            );
        }

        // Review condition 2: acquiring the backend lock is NOT, by itself, proof that
        // nothing is still pending — an action admitted into the dedup table but whose
        // worker hasn't started yet (so never touched the backend lock at all) must
        // still block a rearm.
        #[test]
        fn clear_emergency_stop_refuses_while_an_action_is_still_admitted_even_with_the_backend_lock_free()
         {
            let service = Service::new(Backend::Fixture, true);
            *service.force_actuation_reachable.lock().unwrap() = true;
            service.emergency.mark_monitor_healthy();
            let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
            // Admitted BEFORE the stop, under the generation then current — Drive 1.1c's
            // own epoch check (finding 1/2) would otherwise refuse this admission
            // outright once stopped, which is correct but would defeat the point of
            // THIS test: proving the SEPARATE "still admitted" check in
            // `clear_emergency_stop` also blocks a rearm, independent of that.
            let epoch = service.emergency.generation();
            assert!(
                service
                    .state
                    .lock()
                    .unwrap()
                    .set_act_grant_at_epoch(&id, epoch)
            );
            let ticket = service.state.lock().unwrap().act_ticket(&id).unwrap();
            let (stream, _peer) = UnixStream::pair().unwrap();

            let (release_worker, wait_for_release) = std::sync::mpsc::channel::<()>();
            thread::scope(|scope| {
                let worker = scope.spawn(|| {
                    actuate(
                        &service,
                        &id,
                        &stream,
                        ActionRequest {
                            ticket,
                            client_action_id: "a1",
                            hash: 1,
                            anchor_frame_id: None,
                        },
                        move |_backend, _cancel| {
                            let _ = wait_for_release.recv();
                            Ok(())
                        },
                    )
                });

                let admitted_deadline = Instant::now() + Duration::from_secs(1);
                while service.emergency.admitted_count() == 0 && Instant::now() < admitted_deadline
                {
                    thread::sleep(Duration::from_millis(10));
                }
                assert_eq!(service.emergency.admitted_count(), 1);

                // Only now does the stop happen — the action is already safely admitted
                // (its worker is blocked on the release channel, holding the backend
                // lock), so this exercises the ADMITTED-COUNT check specifically, not
                // the (already separately tested) admission-time epoch refusal.
                service.emergency.trigger_stop();

                assert_eq!(
                    clear_emergency_stop(&service),
                    Err("RECOVERY_PENDING"),
                    "an admitted-but-not-yet-backend-locked action must still block a rearm"
                );

                release_worker.send(()).unwrap();
                // Not asserted further: `clear_emergency_stop`'s own bound (`wire::IO_TIMEOUT`)
                // is >= `actuate`'s internal deadline, so by the time it returns above,
                // this worker's OWN dispatcher may already have given up waiting on it
                // (a pre-existing, already-tested behavior — see
                // `a_dispatcher_timeout_marks_the_action_uncertain_and_actually_stops_the_worker`)
                // — either outcome is consistent with what THIS test is actually about.
                let _ = worker.join().unwrap();
            });
        }
    }

    // Review condition 7: the one scenario that genuinely needs a REAL, physical,
    // in-flight actuation — stopping it mid-sequence via a test-only seam and confirming
    // the effect across IPC, permissions, the worker, and the actuator state, all at once.
    // Mirrors the Xvfb convention used throughout this project (see docs/VISION-3.md).
    mod mid_flight_stop {
        use super::*;
        use crate::capture::X11;
        use std::{
            io::{BufRead, BufReader},
            process::{Child, ChildStdout, Command, Stdio},
        };

        fn xvfb_ready() -> Option<String> {
            if std::env::var("AIVOR_TEST_XVFB").ok().as_deref() != Some("1") {
                return None;
            }
            std::env::var("DISPLAY").ok().filter(|d| d.starts_with(':'))
        }

        struct Fixture {
            child: Child,
            stdout: BufReader<ChildStdout>,
        }

        impl Fixture {
            fn spawn() -> Self {
                let mut child = Command::new("python3")
                    .arg(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/tests/x11_click_fixture.py"
                    ))
                    .args(["420", "270"])
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("failed to spawn GTK fixture — requires python3 + PyGObject + Gtk3");
                let stdout = BufReader::new(child.stdout.take().unwrap());
                Self { child, stdout }
            }

            fn window(&mut self) -> u32 {
                let mut line = String::new();
                self.stdout
                    .read_line(&mut line)
                    .expect("fixture stdout closed unexpectedly");
                let value: Value = serde_json::from_str(line.trim()).unwrap();
                value["window"].as_u64().unwrap() as u32
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        #[test]
        fn an_emergency_stop_halts_a_real_in_flight_click_and_closes_the_full_ipc_surface_around_it()
         {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn();
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            let snapshot = x11
                .capture(Instant::now() + Duration::from_secs(5), &|| true)
                .expect("capture must succeed against the real fixture window");
            let pixels: Arc<[u8]> = snapshot.pixels.into();
            let size = [snapshot.width, snapshot.height];
            let anchor = snapshot.window_rect;
            let point = [(size[0] / 2) as i64, (size[1] / 2) as i64];

            // Review condition 7's "seam exclusivo de testing": pauses the real worker
            // right after its Motion has genuinely landed on the X server, so the test
            // can trigger the stop at a known, deterministic point mid-sequence rather
            // than guessing at timing.
            let (proceed, arrived) = x11.arm_mid_click_gate();

            let service = Service::new(Backend::X11(Box::new(x11)), true);
            service.emergency.mark_monitor_healthy();
            let id = service.state.lock().unwrap().open(Role::Observer).unwrap();
            assert!(service.state.lock().unwrap().set_grant(&id, true));
            assert!(service.state.lock().unwrap().set_act_grant(&id, true));
            let capture_ticket = service.state.lock().unwrap().ticket(&id).unwrap();
            let frame_id = service
                .state
                .lock()
                .unwrap()
                .insert(&id, capture_ticket, pixels, size, anchor, Instant::now())
                .unwrap();
            let (stream, _peer) = UnixStream::pair().unwrap();
            let click_params = json!({
                "frameId": frame_id, "x": point[0], "y": point[1],
                "button": "left", "clientActionId": "a1",
            });

            let dispatch = thread::scope(|scope| {
                let handle = scope.spawn(|| act_click(&service, &id, &stream, &click_params));

                arrived.recv_timeout(Duration::from_secs(5)).expect(
                    "the worker must reach its checkpoint — Motion must have landed for real",
                );

                // Stand-in for a genuine physical double-Escape (which Xvfb cannot
                // produce — see emergency.rs's own doc comment on that honest limit):
                // the SAME production method the real monitor itself calls.
                service.emergency.trigger_stop();

                proceed.send(()).unwrap();
                handle.join().unwrap()
            });

            assert_eq!(
                dispatch,
                Err("ACTION_UNCERTAIN"),
                "a click halted mid-sequence (after its Motion already landed) must report \
                 its outcome as genuinely unknown, never a clean cancellation and never success"
            );

            {
                let backend = service.backend.lock().unwrap();
                let Backend::X11(x11) = &*backend else {
                    panic!("expected the X11 backend")
                };
                assert!(
                    !x11.is_held_by(&id),
                    "the stop must have prevented the Press entirely — nothing should ever be retained"
                );
            }

            assert!(service.emergency.is_stopped());
            let fresh_click = json!({
                "frameId": frame_id, "x": point[0], "y": point[1],
                "button": "left", "clientActionId": "a2",
            });
            assert_eq!(
                act_click(&service, &id, &stream, &fresh_click),
                Err("EMERGENCY_STOPPED"),
                "the full public IPC surface must refuse immediately once stopped, before ever reaching the backend again"
            );
        }
    }

    // Review fix (condition 5): a cleanup thread spawned for one stop episode must never
    // touch backend state once that episode is no longer the current one — whether
    // because of a rearm (same generation, no longer stopped) or because a NEWER stop has
    // since superseded it (generation has moved on). Exercised against the REAL X11
    // backend so "released" and "still retained" are genuine, observable facts, not an
    // assumption about the no-op `Backend::Fixture::emergency_release`.
    mod generation_scoped_cleanup {
        use super::*;
        use crate::capture::X11;
        use std::{
            io::{BufRead, BufReader},
            process::{Child, ChildStdout, Command, Stdio},
        };

        fn xvfb_ready() -> Option<String> {
            if std::env::var("AIVOR_TEST_XVFB").ok().as_deref() != Some("1") {
                return None;
            }
            std::env::var("DISPLAY").ok().filter(|d| d.starts_with(':'))
        }

        struct Fixture {
            child: Child,
            stdout: BufReader<ChildStdout>,
        }

        impl Fixture {
            fn spawn() -> Self {
                let mut child = Command::new("python3")
                    .arg(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/tests/x11_click_fixture.py"
                    ))
                    .args(["420", "270"])
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("failed to spawn GTK fixture — requires python3 + PyGObject + Gtk3");
                let stdout = BufReader::new(child.stdout.take().unwrap());
                Self { child, stdout }
            }

            fn window(&mut self) -> u32 {
                let mut line = String::new();
                self.stdout
                    .read_line(&mut line)
                    .expect("fixture stdout closed unexpectedly");
                let value: Value = serde_json::from_str(line.trim()).unwrap();
                value["window"].as_u64().unwrap() as u32
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        fn leave_a_retained_button(x11: &mut X11, owner: &str) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let snapshot = x11
                .capture(deadline, &|| true)
                .expect("capture must succeed against the real fixture window");
            let target = ActuationTarget {
                anchor_rect: snapshot.window_rect.unwrap(),
                frame_size: [snapshot.width, snapshot.height],
                point: [(snapshot.width / 2) as i64, (snapshot.height / 2) as i64],
            };
            x11.force_send_failure_in(3); // Motion, Press (real), Release (synthetic failure)
            let result = x11.act_click(target, crate::capture::Button::Left, owner, &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "INTERNAL",
                    physical_effect: true
                }),
                "setup precondition: the release must have failed, leaving a real retained button"
            );
            assert!(
                x11.is_held_by(owner),
                "setup precondition: must be retained"
            );
        }

        fn wait_until(deadline: Instant, mut done: impl FnMut() -> bool) -> bool {
            while Instant::now() < deadline {
                if done() {
                    return true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            done()
        }

        #[test]
        fn a_cleanup_left_over_from_a_rearmed_episode_never_touches_a_later_episode_s_button() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn();
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            leave_a_retained_button(&mut x11, "owner");
            let backend = Arc::new(Mutex::new(Backend::X11(Box::new(x11))));
            let state = Arc::new(EmergencyState::new());

            // Episode G1: a stop happens, then the operator rearms (same generation,
            // no longer stopped) before this stale cleanup ever gets to run.
            let g1 = state.generation();
            state.trigger_stop();
            state.try_clear(state.generation()).unwrap();
            assert!(!state.is_stopped());

            emergency::spawn_emergency_cleanup(Arc::clone(&backend), Arc::clone(&state), g1);
            let deadline = Instant::now() + wire::IO_TIMEOUT + Duration::from_secs(1);
            // Nothing to observe succeeding here — only that it does NOT release.
            thread::sleep(Duration::from_millis(500));
            {
                let guard = backend.lock().unwrap();
                let Backend::X11(x11) = &*guard else {
                    panic!("expected the X11 backend")
                };
                assert!(
                    x11.is_held_by("owner"),
                    "a cleanup from a rearmed, no-longer-stopped episode must never release a later episode's button"
                );
            }

            // A genuinely NEW stop (generation moves to g2) must still be cleaned up
            // normally — proving the guard rejects only STALE episodes, not every
            // cleanup unconditionally.
            let g2 = state.trigger_stop();
            assert_ne!(g1, g2);
            emergency::spawn_emergency_cleanup(Arc::clone(&backend), Arc::clone(&state), g2);
            let released = wait_until(deadline, || {
                let guard = backend.lock().unwrap();
                let Backend::X11(x11) = &*guard else {
                    panic!("expected the X11 backend")
                };
                !x11.is_held_by("owner")
            });
            assert!(
                released,
                "a cleanup matching the CURRENT stopped episode must still actually release"
            );
        }

        #[test]
        fn a_cleanup_left_over_from_a_superseded_stop_never_touches_the_newer_episode_s_button() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn();
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            leave_a_retained_button(&mut x11, "owner");
            let backend = Arc::new(Mutex::new(Backend::X11(Box::new(x11))));
            let state = Arc::new(EmergencyState::new());

            // A first stop (g1), immediately superseded by a second, independent stop
            // (g2) before the first episode's own cleanup gets a chance to run.
            let g1 = state.trigger_stop();
            let g2 = state.trigger_stop();
            assert_ne!(g1, g2);

            emergency::spawn_emergency_cleanup(Arc::clone(&backend), Arc::clone(&state), g1);
            thread::sleep(Duration::from_millis(500));
            {
                let guard = backend.lock().unwrap();
                let Backend::X11(x11) = &*guard else {
                    panic!("expected the X11 backend")
                };
                assert!(
                    x11.is_held_by("owner"),
                    "a cleanup spawned for a superseded (g1) episode must never act once a newer (g2) stop is current"
                );
            }

            let deadline = Instant::now() + wire::IO_TIMEOUT + Duration::from_secs(1);
            emergency::spawn_emergency_cleanup(Arc::clone(&backend), Arc::clone(&state), g2);
            let released = wait_until(deadline, || {
                let guard = backend.lock().unwrap();
                let Backend::X11(x11) = &*guard else {
                    panic!("expected the X11 backend")
                };
                !x11.is_held_by("owner")
            });
            assert!(
                released,
                "a cleanup matching the current (g2) episode must still actually release"
            );
        }
    }

    // Review fix (round 4): two further races in `clear_emergency_stop` itself, both
    // against the real X11 backend so "released"/"still retained" are genuine, observable
    // facts. Both regressions were verified to FAIL against commit f3fa337 (before these
    // fixes existed) and PASS after.
    mod round_4_clear_emergency_stop_races {
        use super::*;
        use crate::capture::X11;
        use std::{
            io::{BufRead, BufReader},
            process::{Child, ChildStdout, Command, Stdio},
        };

        fn xvfb_ready() -> Option<String> {
            if std::env::var("AIVOR_TEST_XVFB").ok().as_deref() != Some("1") {
                return None;
            }
            std::env::var("DISPLAY").ok().filter(|d| d.starts_with(':'))
        }

        struct Fixture {
            child: Child,
            stdout: BufReader<ChildStdout>,
        }

        impl Fixture {
            fn spawn() -> Self {
                let mut child = Command::new("python3")
                    .arg(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/tests/x11_click_fixture.py"
                    ))
                    .args(["420", "270"])
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("failed to spawn GTK fixture — requires python3 + PyGObject + Gtk3");
                let stdout = BufReader::new(child.stdout.take().unwrap());
                Self { child, stdout }
            }

            fn window(&mut self) -> u32 {
                let mut line = String::new();
                self.stdout
                    .read_line(&mut line)
                    .expect("fixture stdout closed unexpectedly");
                let value: Value = serde_json::from_str(line.trim()).unwrap();
                value["window"].as_u64().unwrap() as u32
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }

        fn leave_a_retained_button(x11: &mut X11, owner: &str) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let snapshot = x11
                .capture(deadline, &|| true)
                .expect("capture must succeed against the real fixture window");
            let target = ActuationTarget {
                anchor_rect: snapshot.window_rect.unwrap(),
                frame_size: [snapshot.width, snapshot.height],
                point: [(snapshot.width / 2) as i64, (snapshot.height / 2) as i64],
            };
            x11.force_send_failure_in(3); // Motion, Press (real), Release (synthetic failure)
            let result = x11.act_click(target, crate::capture::Button::Left, owner, &|| false);
            assert_eq!(
                result,
                Err(ActuationFailure {
                    code: "INTERNAL",
                    physical_effect: true
                }),
                "setup precondition: the release must have failed, leaving a real retained button"
            );
            assert!(
                x11.is_held_by(owner),
                "setup precondition: must be retained"
            );
        }

        // Finding 1: `bounded_backend_release`'s inner worker thread can outlive a
        // `clear_emergency_stop` call that gave up waiting on it (see its own doc
        // comment). Forces exactly that: holds the backend lock past the call's own
        // bound so it times out and returns `RECOVERY_PENDING`, while its orphaned inner
        // thread keeps retrying. A SECOND, independent, successful stop+rearm then
        // happens (bypassing the backend entirely — `trigger_stop`/`try_clear` never
        // need it) before the lock is finally released, leaving a real button retained
        // under that NEW episode. The orphaned worker must never touch it.
        #[test]
        fn an_orphaned_phase_2_release_from_a_timed_out_clear_never_touches_a_later_successful_rearm()
         {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn();
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            leave_a_retained_button(&mut x11, "owner");
            let service = Service::new(Backend::X11(Box::new(x11)), true);
            service.emergency.mark_monitor_healthy();

            let g1 = service.emergency.trigger_stop();

            thread::scope(|scope| {
                // Simulates a long-running backend operation (e.g. a slow X11 round
                // trip) that outlasts `clear_emergency_stop`'s own bound — the SAME
                // mutex `bounded_backend_release` itself tries to acquire.
                let held = service.backend.lock().unwrap();

                let result = scope.spawn(|| clear_emergency_stop(&service));
                assert_eq!(
                    result.join().unwrap(),
                    Err("RECOVERY_PENDING"),
                    "Phase 2 must time out while the backend lock is held elsewhere"
                );
                // The call above has already returned, but `bounded_backend_release`'s
                // own inner worker thread (orphaned, targeting g1) is still alive,
                // still retrying `try_lock` on the very mutex `held` is holding right
                // now — exactly the scenario this test exists to reproduce.

                // While STILL holding the backend lock (so nothing else could possibly
                // have touched it), a SECOND, fully independent emergency episode
                // starts and resolves — `trigger_stop`/`try_clear` are both lock-free
                // and need no backend access at all.
                let g2 = service.emergency.trigger_stop();
                assert_ne!(g1, g2);
                assert!(service.emergency.try_clear(g2).is_ok());
                assert!(!service.emergency.is_stopped());

                drop(held);
            });

            // The orphaned g1-targeted worker should now be free to acquire the lock —
            // give it ample time to do so, then confirm it left the g2 episode's button
            // alone.
            thread::sleep(wire::IO_TIMEOUT + Duration::from_millis(500));
            {
                let backend = service.backend.lock().unwrap();
                let Backend::X11(x11) = &*backend else {
                    panic!("expected the X11 backend")
                };
                assert!(
                    x11.is_held_by("owner"),
                    "an orphaned release from a timed-out clear (g1) must never touch a button \
                     belonging to a later, successfully rearmed episode (g2)"
                );
            }

            // Test hygiene: this Xvfb display is shared across every test in this
            // process — a real button left physically pressed (by design, above) would
            // otherwise leak into whichever test runs next. Released directly, bypassing
            // the generation check entirely, since the assertion it exists to protect
            // has already been made.
            {
                let mut backend = service.backend.lock().unwrap();
                backend.emergency_release();
            }
        }

        // Finding 2: `admit()` runs inside `State`'s lock, but `clear_emergency_stop`'s
        // Phase 1 read `admitted_count()` as a bare atomic with no relationship to that
        // lock at all — a request that validated its ticket (holding that lock) but
        // hadn't yet reached `admit()` a few statements later would read as "0 admitted".
        // Holds `State`'s lock directly (standing in for exactly that in-flight window)
        // and confirms `clear_emergency_stop` cannot even reach Phase 2 (observed via a
        // real retained button that would otherwise be released near-instantly) while it
        // is held.
        #[test]
        fn clear_emergency_stop_s_admitted_wait_fences_against_an_in_flight_ticket_validation() {
            let Some(display) = xvfb_ready() else {
                eprintln!("skipping: requires AIVOR_TEST_XVFB=1");
                return;
            };
            let mut fixture = Fixture::spawn();
            let window = fixture.window();
            let mut x11 = X11::open(&display, window).expect("must bind the real Xvfb window");
            leave_a_retained_button(&mut x11, "owner");
            let service = Service::new(Backend::X11(Box::new(x11)), true);
            service.emergency.mark_monitor_healthy();
            service.emergency.trigger_stop();
            assert_eq!(service.emergency.admitted_count(), 0);

            thread::scope(|scope| {
                // Stands in for `actuate()`'s own critical section between validating a
                // ticket and calling `admit()` a few statements later — both happen
                // while holding this SAME lock.
                let state_guard = service.state.lock().unwrap();

                let handle = scope.spawn(|| clear_emergency_stop(&service));

                // Comfortably long enough for Phase 1 (admitted_count==0, no fence) and
                // Phase 2 (backend free) to have both already run if Phase 1 never
                // synchronizes with `State`'s lock at all.
                thread::sleep(Duration::from_millis(400));
                {
                    let backend = service.backend.lock().unwrap();
                    let Backend::X11(x11) = &*backend else {
                        panic!("expected the X11 backend")
                    };
                    assert!(
                        x11.is_held_by("owner"),
                        "clear_emergency_stop must not have reached Phase 2 yet while an \
                         in-flight ticket validation still holds State's lock"
                    );
                }

                drop(state_guard);
                assert_eq!(
                    handle.join().unwrap(),
                    Ok(json!({ "emergencyStopped": false })),
                    "once released, the rearm must proceed and succeed normally"
                );
            });

            let backend = service.backend.lock().unwrap();
            let Backend::X11(x11) = &*backend else {
                panic!("expected the X11 backend")
            };
            assert!(
                !x11.is_held_by("owner"),
                "Phase 2 must have actually run once the fence cleared"
            );
        }
    }
}
