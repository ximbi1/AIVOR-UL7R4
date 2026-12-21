use std::{
    fs::{self, Permissions},
    io::{Read, Write},
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::UnixStream,
    },
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

struct Server {
    process: Child,
    socket: PathBuf,
}

impl Server {
    fn start() -> Self {
        let nonce: u64 = getrandom::u64().unwrap();
        let socket = std::env::temp_dir().join(format!("vision-ipc-{nonce:x}/vision.sock"));
        let mut process = Command::new(env!("CARGO_BIN_EXE_aivor-vision"))
            .arg("--socket")
            .arg(&socket)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        process
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{TOKEN}\n").as_bytes())
            .unwrap();
        let mut server = Self { process, socket };
        let limit = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(metadata) = server.socket.symlink_metadata()
                && metadata.file_type().is_socket()
                && metadata.permissions().mode() & 0o777 == 0o600
            {
                return server;
            }
            assert!(
                server.process.try_wait().unwrap().is_none(),
                "test server exited"
            );
            assert!(Instant::now() < limit, "socket was not created");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn connect(&self) -> UnixStream {
        let socket = UnixStream::connect(&self.socket).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
    }

    fn observer(&self) -> (UnixStream, String) {
        let mut socket = self.connect();
        let answer = exchange(
            &mut socket,
            json!({"version":1,"id":"hello","hello":{"role":"observer"}}),
        );
        assert_eq!(answer["ok"], true);
        let id = answer["sessionId"].as_str().unwrap().to_string();
        (socket, id)
    }

    fn operator(&self) -> UnixStream {
        let mut socket = self.connect();
        let answer = exchange(
            &mut socket,
            json!({"version":1,"id":"hello","hello":{"role":"control","token":TOKEN}}),
        );
        assert_eq!(answer["ok"], true);
        socket
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = fs::remove_dir_all(self.socket.parent().unwrap());
    }
}

fn packet(value: Value) -> Vec<u8> {
    let json = serde_json::to_vec(&value).unwrap();
    let mut packet = (json.len() as u32).to_be_bytes().to_vec();
    packet.extend(json);
    packet
}

fn reply(socket: &mut UnixStream) -> Value {
    let mut length = [0; 4];
    socket.read_exact(&mut length).unwrap();
    let bytes = u32::from_be_bytes(length) as usize;
    assert!((1..=16_384).contains(&bytes));
    let mut payload = vec![0; bytes];
    socket.read_exact(&mut payload).unwrap();
    serde_json::from_slice(&payload).unwrap()
}

fn exchange(socket: &mut UnixStream, request: Value) -> Value {
    socket.write_all(&packet(request)).unwrap();
    reply(socket)
}

fn op(socket: &mut UnixStream, operation: &str, params: Value) -> Value {
    exchange(
        socket,
        json!({"version":1,"id":"request","op":operation,"params":params}),
    )
}

fn grant(socket: &mut UnixStream, operation: &str, session_id: &str) -> Value {
    exchange(
        socket,
        json!({"version":1,"id":"grant","control":operation,"params":{"sessionId":session_id}}),
    )
}

fn media(socket: &mut UnixStream, header: &Value) -> Vec<u8> {
    assert_eq!(header["ok"], true, "{header}");
    assert_eq!(header["result"]["mime"], "image/jpeg");
    let bytes = header["result"]["byteLength"].as_u64().unwrap() as usize;
    assert!((1..=4 * 1024 * 1024).contains(&bytes));
    let mut data = vec![0; bytes];
    socket.read_exact(&mut data).unwrap();
    assert_eq!(&data[..2], &[0xff, 0xd8]);
    assert_eq!(&data[data.len() - 2..], &[0xff, 0xd9]);
    data
}

#[test]
fn handshake_health_capabilities_grant_observe_inspect_release_and_session_isolation() {
    let server = Server::start();
    let parent = server.socket.parent().unwrap();
    assert_eq!(
        parent.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    let (mut first, first_id) = server.observer();
    let (mut second, second_id) = server.observer();
    let mut control = server.operator();
    assert_ne!(first_id, second_id);
    assert_eq!(
        op(&mut first, "health", json!({}))["result"]["available"],
        true
    );
    let capabilities = op(&mut first, "capabilities", json!({}));
    for key in [
        "captureAuthorized",
        "actuationSupported",
        "actuationAuthorized",
    ] {
        assert_eq!(capabilities["result"][key], false);
    }
    assert_eq!(capabilities["result"]["captureSupported"], true);
    assert_eq!(
        op(&mut first, "observe", json!({}))["error"]["code"],
        "CAPTURE_NOT_AUTHORIZED"
    );
    assert_eq!(
        grant(&mut first, "authorize", &first_id)["error"]["code"],
        "UNAUTHORIZED"
    );
    assert_eq!(grant(&mut control, "authorize", &first_id)["ok"], true);
    assert_eq!(grant(&mut control, "authorize", &second_id)["ok"], true);
    assert_eq!(
        op(&mut first, "capabilities", json!({}))["result"]["captureAuthorized"],
        true
    );
    let full = op(&mut first, "observe", json!({}));
    let image = media(&mut first, &full);
    assert_eq!(full["sessionId"], first_id);
    assert_eq!(full["result"]["width"], 64);
    let frame = full["result"]["frameId"].as_str().unwrap();
    let region = json!({"frameId":frame,"region":[0,0,20,10]});
    assert_eq!(
        op(&mut second, "inspect", region.clone())["error"]["code"],
        "FRAME_UNAVAILABLE"
    );
    assert_eq!(
        op(&mut second, "release_frame", json!({"frameId":frame}))["ok"],
        true
    );
    let crop = op(&mut first, "inspect", region.clone());
    assert_eq!(crop["result"]["width"], 20);
    assert_eq!(crop["result"]["height"], 10);
    assert!(crop["result"].get("frameId").is_none());
    assert_ne!(media(&mut first, &crop), image);
    let again = op(&mut first, "observe", json!({}));
    assert_eq!(media(&mut first, &again), image);
    assert_eq!(
        op(&mut first, "observe", json!({}))["error"]["code"],
        "LIMIT_EXCEEDED"
    );
    assert_eq!(
        op(
            &mut first,
            "inspect",
            json!({"frameId":frame,"region":[64,0,1,1]})
        )["error"]["code"],
        "BAD_REQUEST"
    );
    for _ in 0..2 {
        assert_eq!(
            op(&mut first, "release_frame", json!({"frameId":frame}))["ok"],
            true
        );
    }
    assert_eq!(
        op(&mut first, "inspect", region)["error"]["code"],
        "FRAME_UNAVAILABLE"
    );
    assert_eq!(grant(&mut control, "revoke", &first_id)["ok"], true);
    assert_eq!(
        op(&mut first, "health", json!({}))["result"]["available"],
        true
    );
    assert_eq!(
        op(&mut first, "observe", json!({}))["error"]["code"],
        "CAPTURE_NOT_AUTHORIZED"
    );
    assert_eq!(grant(&mut control, "authorize", &first_id)["ok"], true);
    let old = again["result"]["frameId"].as_str().unwrap();
    assert_eq!(
        op(
            &mut first,
            "inspect",
            json!({"frameId":old,"region":[0,0,20,10]})
        )["error"]["code"],
        "FRAME_UNAVAILABLE"
    );
}

#[test]
fn fragmented_requests_invalid_lengths_bad_auth_and_partial_timeout() {
    let server = Server::start();
    let mut socket = server.connect();
    let hello = packet(json!({"version":1,"id":"split","hello":{"role":"observer"}}));
    for chunk in hello.chunks(2) {
        socket.write_all(chunk).unwrap();
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(reply(&mut socket)["id"], "split");
    let health = packet(json!({"version":1,"id":"health","op":"health","params":{}}));
    for chunk in health.chunks(3) {
        socket.write_all(chunk).unwrap();
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(reply(&mut socket)["ok"], true);
    let unsupported = exchange(
        &mut socket,
        json!({"version":2,"id":"version","op":"health","params":{}}),
    );
    assert_eq!(unsupported["error"]["code"], "VERSION_UNSUPPORTED");
    drop(socket);

    for length in [0_u32, 16_385, u32::MAX] {
        let mut socket = server.connect();
        socket.write_all(&length.to_be_bytes()).unwrap();
        assert_eq!(reply(&mut socket)["error"]["code"], "BAD_FRAME");
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
    }
    let mut bad_json = server.connect();
    bad_json.write_all(&[0, 0, 0, 1, b'{']).unwrap();
    assert_eq!(reply(&mut bad_json)["error"]["code"], "BAD_FRAME");

    let mut invalid_control = server.connect();
    let denied = exchange(
        &mut invalid_control,
        json!({"version":1,"id":"hello","hello":{
        "role":"control","token":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"}}),
    );
    assert_eq!(denied["error"]["code"], "UNAUTHORIZED");
    let mut partial = server.connect();
    partial.write_all(&[0, 0, 0, 8, b'{']).unwrap();
    assert_eq!(
        partial.read(&mut [0]).unwrap(),
        0,
        "partial request should time out"
    );
    let (mut healthy, _) = server.observer();
    assert_eq!(op(&mut healthy, "health", json!({}))["ok"], true);
}

#[test]
fn expiration_reclaims_quota_and_disconnection_invalidates_session() {
    let server = Server::start();
    let (mut socket, id) = server.observer();
    let mut control = server.operator();
    assert_eq!(grant(&mut control, "authorize", &id)["ok"], true);
    let mut frames = Vec::new();
    for _ in 0..2 {
        let header = op(&mut socket, "observe", json!({}));
        media(&mut socket, &header);
        frames.push(header["result"]["frameId"].as_str().unwrap().to_string());
    }
    assert_eq!(
        op(&mut socket, "observe", json!({}))["error"]["code"],
        "LIMIT_EXCEEDED"
    );
    thread::sleep(Duration::from_secs(5));
    assert_eq!(
        op(&mut socket, "health", json!({}))["result"]["available"],
        true
    );
    thread::sleep(Duration::from_millis(5_050));
    assert_eq!(
        op(
            &mut socket,
            "inspect",
            json!({"frameId":frames[0],"region":[0,0,1,1]})
        )["error"]["code"],
        "FRAME_UNAVAILABLE"
    );
    let fresh = op(&mut socket, "observe", json!({}));
    media(&mut socket, &fresh);
    drop(socket);
    let limit = Instant::now() + Duration::from_secs(2);
    loop {
        if grant(&mut control, "revoke", &id)["error"]["code"] == "SESSION_UNAVAILABLE" {
            break;
        }
        assert!(
            Instant::now() < limit,
            "disconnected session still registered"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let (mut newer, newer_id) = server.observer();
    assert_ne!(newer_id, id);
    assert_eq!(grant(&mut control, "authorize", &newer_id)["ok"], true);
    assert_eq!(
        op(
            &mut newer,
            "inspect",
            json!({"frameId":fresh["result"]["frameId"],"region":[0,0,1,1]})
        )["error"]["code"],
        "FRAME_UNAVAILABLE"
    );
}

#[test]
fn refuses_non_private_and_symlinked_socket_directory() {
    let parent =
        std::env::temp_dir().join(format!("vision-negative-{:x}", getrandom::u64().unwrap()));
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, Permissions::from_mode(0o755)).unwrap();
    let alias = parent.with_extension("alias");
    std::os::unix::fs::symlink(&parent, &alias).unwrap();
    for directory in [&parent, &alias] {
        let mut process = Command::new(env!("CARGO_BIN_EXE_aivor-vision"))
            .arg("--socket")
            .arg(directory.join("vision.sock"))
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        process
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{TOKEN}\n").as_bytes())
            .unwrap();
        let output = process.wait_with_output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("mode 0700"));
        assert!(!directory.join("vision.sock").exists());
    }
    fs::remove_file(alias).unwrap();
    fs::remove_dir(parent).unwrap();
}

#[test]
fn observer_limit_leaves_room_for_control_and_disconnect_returns_slot() {
    let server = Server::start();
    let mut peers: Vec<_> = (0..4).map(|_| server.observer()).collect();
    let mut extra = server.connect();
    let denied = exchange(
        &mut extra,
        json!({"version":1,"id":"extra","hello":{"role":"observer"}}),
    );
    assert_eq!(denied["error"]["code"], "BUSY");
    drop(extra);
    let mut operator = server.operator();
    let (peer, id) = peers.pop().unwrap();
    drop(peer);
    let limit = Instant::now() + Duration::from_secs(2);
    while grant(&mut operator, "revoke", &id)["error"]["code"] != "SESSION_UNAVAILABLE" {
        assert!(Instant::now() < limit, "observer slot did not close");
        thread::sleep(Duration::from_millis(10));
    }
    drop(operator);
    let (mut replacement, _) = server.observer();
    assert_eq!(op(&mut replacement, "health", json!({}))["ok"], true);
}
