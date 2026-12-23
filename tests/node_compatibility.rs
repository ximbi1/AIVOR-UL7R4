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
    io::Write,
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
