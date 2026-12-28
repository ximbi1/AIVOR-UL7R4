// Drive 1.1a: the single most important regression for this entry. The previous version
// of this plan assumed flipping actuationSupported/actuationAuthorized toward `true` would
// be backward compatible with existing Vision consumers — that assumption was wrong.
// AIVOR CLI's real IPC client (src/ultra-ipc.js) hard-*rejects* any capabilities response
// where those two fields are not exactly `false`:
//
//   result.actuationSupported !== false || result.actuationAuthorized !== false
//     => close(); throw new Error('Invalid Ultra capabilities');
//
// This test proves the fix (an off-by-default --enable-actuation boot flag) actually keeps
// that real client happy: it spawns the real aivor-vision binary WITHOUT the flag, then
// drives it with AIVOR CLI's own, unmodified src/ultra-ipc.js — not a Rust fixture, not a
// hand-rolled mock of the validation logic — and asserts connectUltra(...).authorized()
// resolves without throwing. AIVOR_CLI/src/ is never written to by this test or by Drive
// 1.1a at all.
//
// This is an explicit cross-repository check. AIVOR_UL7R4 and AIVOR_CLI are independent
// repositories, so this test must never hard-fail an environment that only checked out
// AIVOR_UL7R4 (e.g. a future CI running this repo alone). It locates AIVOR CLI via the
// AIVOR_CLI_PATH environment variable, falling back to the conventional sibling-directory
// layout this ecosystem uses locally (`../AIVOR_CLI` relative to this repo's root); if
// neither resolves to a real `src/ultra-ipc.js`, the test prints why and skips (exits
// successfully) rather than failing a build that simply doesn't have the sibling repo.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn locate_aivor_cli() -> Option<PathBuf> {
    let candidates = std::env::var_os("AIVOR_CLI_PATH")
        .map(PathBuf::from)
        .into_iter()
        .chain(std::iter::once(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../AIVOR_CLI"),
        ));
    candidates
        .into_iter()
        .find(|candidate| candidate.join("src/ultra-ipc.js").is_file())
}

// Review fix: cleanup used to run only at the end of a straight-line successful test —
// a panic from any assertion in between (or a startup timeout) would skip it entirely,
// leaking the child process and its temp socket directory. Drop runs during unwinding
// too (this crate uses the default unwind panic strategy, not panic=abort), so tying
// cleanup to this guard's lifetime instead of to reaching the end of the function makes
// it unconditional: constructed the instant the child process exists, regardless of what
// happens afterward.
struct ServiceGuard {
    process: Child,
    socket_dir: PathBuf,
    socket: PathBuf,
}

impl ServiceGuard {
    fn spawn(extra_args: &[&str]) -> Self {
        let nonce: u64 = getrandom::u64().unwrap();
        let socket_dir = std::env::temp_dir().join(format!("vision-node-compat-{nonce:x}"));
        let socket = socket_dir.join("vision.sock");
        let process = Command::new(env!("CARGO_BIN_EXE_aivor-vision"))
            .arg("--socket")
            .arg(&socket)
            .args(extra_args)
            .stdin(Stdio::piped())
            .spawn()
            .expect("failed to spawn aivor-vision");
        // The guard exists from this point on — any panic below (including from the
        // stdin write) still runs Drop::drop and tears the process/directory down.
        let mut guard = Self {
            process,
            socket_dir,
            socket,
        };
        guard
            .process
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{TOKEN}\n").as_bytes())
            .unwrap();
        guard
    }

    fn wait_for_socket(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self
            .socket
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket())
        {
            assert!(
                self.process.try_wait().unwrap().is_none(),
                "aivor-vision exited before creating its socket"
            );
            assert!(Instant::now() < deadline, "socket was not created in time");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ServiceGuard {
    fn drop(&mut self) {
        // Best-effort on every step: a process that already exited (or a directory
        // already removed by some other path) must never turn a cleanup attempt itself
        // into a second panic while one is already unwinding.
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::fs::remove_dir_all(&self.socket_dir);
    }
}

#[test]
fn real_ultra_ipc_js_client_accepts_capabilities_from_a_service_started_without_drive_mode() {
    let Some(aivor_cli) = locate_aivor_cli() else {
        eprintln!(
            "skipping: no AIVOR CLI checkout found (set AIVOR_CLI_PATH or place a sibling \
             ../AIVOR_CLI directory) — this is an optional cross-repository compatibility \
             check, not a hard requirement of this repository's own test suite"
        );
        return;
    };

    // Deliberately NO --enable-actuation — this is the default, real-world state of every
    // deployment today, and the only one this test is for.
    let mut guard = ServiceGuard::spawn(&[]);
    guard.wait_for_socket();

    // The real client module, required verbatim from the sibling checkout — never copied,
    // reimplemented, or weakened for this test. Built via plain concatenation (not
    // format!) so the JSON-encoded path literals are the only interpolation — the JS body
    // itself needs no brace-escaping gymnastics this way.
    let client_literal =
        serde_json::to_string(aivor_cli.join("src/ultra-ipc.js").to_str().unwrap()).unwrap();
    let socket_literal = serde_json::to_string(guard.socket.to_str().unwrap()).unwrap();
    let script = format!(
        "const {{ connectUltra }} = require({client_literal});\n\
         (async () => {{\n\
         \x20\x20const session = await connectUltra({socket_literal}, 'fixture');\n\
         \x20\x20const captureAuthorized = await session.authorized();\n\
         \x20\x20if (captureAuthorized !== false) {{\n\
         \x20\x20\x20\x20throw new Error('expected captureAuthorized === false, got ' + captureAuthorized);\n\
         \x20\x20}}\n\
         \x20\x20session.close();\n\
         \x20\x20process.exit(0);\n\
         }})().catch(error => {{\n\
         \x20\x20console.error(error);\n\
         \x20\x20process.exit(1);\n\
         }});\n"
    );

    let output = Command::new("node")
        .arg("-e")
        .arg(&script)
        .output()
        .expect("node must be available to run this compatibility check");

    // `guard` is dropped at the end of this scope regardless of the assertion outcome
    // below (including on panic) — no explicit cleanup call needed here.
    assert!(
        output.status.success(),
        "the real AIVOR CLI ultra-ipc.js client rejected this service's capabilities response \
         (started without --enable-actuation, which must be behaviorally identical to an \
         unmodified Vision-only service) — stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

// Drive 2.1a: the test above proves the real client tolerates a Vision-only service.
// This proves the other direction — a service genuinely capable of actuation (real X11
// backend bound to a real Xvfb window, `--enable-actuation`, healthy emergency monitor)
// must still be accepted by the SAME unmodified real client, with `capabilities`
// GENUINELY reporting `actuationSupported: true` (not merely "the flag was passed" — a
// Fixture backend with `--enable-actuation` would still report `false`, since
// `actuation_physically_available()` also requires a real `x11` backend and a healthy
// monitor; asserting the value explicitly, not just that the client didn't throw, is the
// whole point of this regression). Reuses `tests/x11_fixture.py`, the same GTK lab
// window `tests/xvfb_e2e.py` already uses for its own real-X11 compatibility check.
//
// Review fix: beyond `authorized()` not throwing, this also performs a genuine CAPTURE
// authorize (the `"authorize"` control op — never `"authorize_actuation"`, a distinct
// op this test never sends), then a real `observe()` and confirms a real frame comes
// back, then `release()`s it — proving the full capture round trip, not merely that the
// capabilities handshake tolerates the new fields. No actuation authorization is ever
// requested and no `act_*` operation is ever sent — this test only proves Vision keeps
// working, never exercises actuation itself.
//
// What this test deliberately does NOT attempt: triggering a GENUINE emergency stop.
// `emergency.rs`'s physical/synthetic classification (see
// `the_real_monitor_ignores_a_double_escape_delivered_via_xtest`) rejects any
// XTest-sourced event as non-physical, unconditionally and by design — no script,
// `xdotool`, or other automation running under Xvfb can produce an event this monitor
// will ever treat as a real double-Escape. A genuine stop has only ever been exercised
// via real physical input in a real XFCE session (`docs/DRIVE-1-1.md`, "Validación
// física real"). "Vision keeps working during an active emergency stop" is instead
// covered by two OTHER real pieces of evidence, deliberately not duplicated here:
// AIVOR CLI's own `test/fast-vision.test.js` already proves the full
// `desktop_observe`/`runFastVision` path completes end to end when `capabilities`
// reports `emergencyStopped: true` (mocked at the IPC layer, since this process-level
// test cannot simulate it for real either), and the capture/observe code path in this
// crate is structurally independent of the actuation/emergency-stop machinery — never
// gated by `EmergencyState` anywhere in `src/server.rs`'s `observe`/`inspect` handlers.
#[test]
fn real_ultra_ipc_js_client_accepts_a_genuinely_actuation_capable_service_under_real_x11() {
    let Some(aivor_cli) = locate_aivor_cli() else {
        eprintln!(
            "skipping: no AIVOR CLI checkout found (set AIVOR_CLI_PATH or place a sibling \
             ../AIVOR_CLI directory) — this is an optional cross-repository compatibility \
             check, not a hard requirement of this repository's own test suite"
        );
        return;
    };
    if std::env::var("AIVOR_TEST_XVFB").ok().as_deref() != Some("1") {
        eprintln!(
            "skipping: requires AIVOR_TEST_XVFB=1 under xvfb-run/dbus-run-session (see \
             docs/VISION-3.md) — a real X11 backend needs a real, if virtual, X server"
        );
        return;
    }
    let Some(display) = std::env::var("DISPLAY").ok().filter(|d| d.starts_with(':')) else {
        eprintln!("skipping: DISPLAY is not set to a local X11 display");
        return;
    };

    let fixture = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/x11_fixture.py"))
        .args(["300", "100", "window"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed to spawn GTK fixture — requires python3 + PyGObject + Gtk3");
    struct FixtureGuard(Child);
    impl Drop for FixtureGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut fixture_guard = FixtureGuard(fixture);
    let mut stdout = BufReader::new(fixture_guard.0.stdout.take().unwrap());
    let mut line = String::new();
    stdout
        .read_line(&mut line)
        .expect("fixture stdout closed unexpectedly");
    let window: u64 = serde_json::from_str::<serde_json::Value>(line.trim())
        .expect("fixture emitted invalid JSON")["window"]
        .as_u64()
        .expect("fixture announcement missing window id");
    drop(stdout);

    let mut guard =
        ServiceGuard::spawn(&["--x11", &display, &window.to_string(), "--enable-actuation"]);
    guard.wait_for_socket();

    let client_literal =
        serde_json::to_string(aivor_cli.join("src/ultra-ipc.js").to_str().unwrap()).unwrap();
    let socket_literal = serde_json::to_string(guard.socket.to_str().unwrap()).unwrap();
    let token_literal = serde_json::to_string(TOKEN).unwrap();
    let script = format!(
        "const net = require('net');\n\
         const {{ connectUltra }} = require({client_literal});\n\
         function readFrame(socket) {{\n\
         \x20\x20return new Promise(resolve => {{\n\
         \x20\x20\x20\x20let buf = Buffer.alloc(0);\n\
         \x20\x20\x20\x20function onData(chunk) {{\n\
         \x20\x20\x20\x20\x20\x20buf = Buffer.concat([buf, chunk]);\n\
         \x20\x20\x20\x20\x20\x20if (buf.length < 4) return;\n\
         \x20\x20\x20\x20\x20\x20const size = buf.readUInt32BE();\n\
         \x20\x20\x20\x20\x20\x20if (buf.length < 4 + size) return;\n\
         \x20\x20\x20\x20\x20\x20socket.off('data', onData);\n\
         \x20\x20\x20\x20\x20\x20resolve(JSON.parse(buf.subarray(4, 4 + size)));\n\
         \x20\x20\x20\x20}}\n\
         \x20\x20\x20\x20socket.on('data', onData);\n\
         \x20\x20}});\n\
         }}\n\
         function writeFrame(socket, value) {{\n\
         \x20\x20const body = Buffer.from(JSON.stringify(value));\n\
         \x20\x20const prefix = Buffer.alloc(4);\n\
         \x20\x20prefix.writeUInt32BE(body.length);\n\
         \x20\x20socket.write(Buffer.concat([prefix, body]));\n\
         }}\n\
         (async () => {{\n\
         \x20\x20// Raw check FIRST: `capabilities` must GENUINELY report\n\
         \x20\x20// actuationSupported === true under this real X11/Xvfb backend with\n\
         \x20\x20// --enable-actuation and a healthy emergency monitor — not merely that\n\
         \x20\x20// the real client tolerates whatever value happens to come back. The\n\
         \x20\x20// monitor thread negotiates XInput2 asynchronously after the socket is\n\
         \x20\x20// already accepting connections, so this polls briefly rather than\n\
         \x20\x20// checking exactly once.\n\
         \x20\x20let actuationSupported;\n\
         \x20\x20for (let attempt = 0; attempt < 100; attempt++) {{\n\
         \x20\x20\x20\x20const raw = net.createConnection({socket_literal});\n\
         \x20\x20\x20\x20await new Promise((resolve, reject) => {{ raw.once('connect', resolve); raw.once('error', reject); }});\n\
         \x20\x20\x20\x20writeFrame(raw, {{ version: 1, id: '1', hello: {{ role: 'observer' }} }});\n\
         \x20\x20\x20\x20await readFrame(raw);\n\
         \x20\x20\x20\x20writeFrame(raw, {{ version: 1, id: '2', op: 'capabilities', params: {{}} }});\n\
         \x20\x20\x20\x20const capabilities = await readFrame(raw);\n\
         \x20\x20\x20\x20raw.destroy();\n\
         \x20\x20\x20\x20actuationSupported = capabilities.result?.actuationSupported;\n\
         \x20\x20\x20\x20if (actuationSupported === true) break;\n\
         \x20\x20\x20\x20await new Promise(resolve => setTimeout(resolve, 25));\n\
         \x20\x20}}\n\
         \x20\x20if (actuationSupported !== true) {{\n\
         \x20\x20\x20\x20throw new Error('expected actuationSupported === true under a real X11 backend with --enable-actuation, got ' + actuationSupported);\n\
         \x20\x20}}\n\
         \x20\x20\n\
         \x20\x20// Now the REAL, unmodified client: authorized() must still resolve\n\
         \x20\x20// without throwing now that actuation is genuinely available.\n\
         \x20\x20const session = await connectUltra({socket_literal}, 'x11');\n\
         \x20\x20const captureAuthorized = await session.authorized();\n\
         \x20\x20if (captureAuthorized !== false) {{\n\
         \x20\x20\x20\x20throw new Error('expected captureAuthorized === false (no grant issued to this session), got ' + captureAuthorized);\n\
         \x20\x20}}\n\
         \x20\x20\n\
         \x20\x20// Review fix: authorize CAPTURE only (the 'authorize' control op), never\n\
         \x20\x20// actuation ('authorize_actuation' is a distinct op — see src/server.rs —\n\
         \x20\x20// and is deliberately never sent here, and no act_* op is ever sent), then\n\
         \x20\x20// confirm the real client performs a genuine capture end to end: a real\n\
         \x20\x20// frame is received and its resources are released afterward.\n\
         \x20\x20const control = net.createConnection({socket_literal});\n\
         \x20\x20await new Promise((resolve, reject) => {{ control.once('connect', resolve); control.once('error', reject); }});\n\
         \x20\x20writeFrame(control, {{ version: 1, id: 'c1', hello: {{ role: 'control', token: {token_literal} }} }});\n\
         \x20\x20await readFrame(control);\n\
         \x20\x20writeFrame(control, {{ version: 1, id: 'c2', control: 'authorize', params: {{ sessionId: session.sessionId }} }});\n\
         \x20\x20const grant = await readFrame(control);\n\
         \x20\x20control.destroy();\n\
         \x20\x20if (grant.ok !== true) {{\n\
         \x20\x20\x20\x20throw new Error('capture authorize control op failed: ' + JSON.stringify(grant));\n\
         \x20\x20}}\n\
         \x20\x20\n\
         \x20\x20const frame = await session.observe();\n\
         \x20\x20if (!frame || typeof frame.frameId !== 'string' || !(frame.bytes instanceof Buffer) || frame.bytes.length < 4) {{\n\
         \x20\x20\x20\x20throw new Error('expected a real captured frame, got ' + JSON.stringify(frame));\n\
         \x20\x20}}\n\
         \x20\x20\n\
         \x20\x20const released = await session.release(frame.frameId);\n\
         \x20\x20if (released?.code) {{\n\
         \x20\x20\x20\x20throw new Error('expected release_frame to succeed, got ' + JSON.stringify(released));\n\
         \x20\x20}}\n\
         \x20\x20\n\
         \x20\x20session.close();\n\
         \x20\x20process.exit(0);\n\
         }})().catch(error => {{\n\
         \x20\x20console.error(error);\n\
         \x20\x20process.exit(1);\n\
         }});\n"
    );

    let output = Command::new("node")
        .arg("-e")
        .arg(&script)
        .output()
        .expect("node must be available to run this compatibility check");

    // Both `guard` and `fixture_guard` are dropped at the end of this scope regardless
    // of the assertion outcome below (including on panic).
    assert!(
        output.status.success(),
        "the real AIVOR CLI ultra-ipc.js client rejected a genuinely actuation-capable \
         service's capabilities response, or the service failed to report \
         actuationSupported: true for real — stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
