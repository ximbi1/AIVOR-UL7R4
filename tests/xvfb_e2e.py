"""Run under a fresh dbus-run-session and xvfb-run, never a user display."""
import argparse
import contextlib
from concurrent.futures import ThreadPoolExecutor
import io
import json
import os
from pathlib import Path
import secrets
import select
import socket
import signal
import struct
import subprocess
import tempfile
import time

from PIL import Image

ROOT = Path(__file__).resolve().parents[1]


def exact(sock, size):
    data = bytearray()
    while len(data) < size:
        part = sock.recv(size - len(data))
        if not part:
            raise EOFError("truncated IPC")
        data.extend(part)
    return data


def call(sock, **fields):
    data = json.dumps(dict(id="test", version=1, **fields)).encode()
    sock.sendall(struct.pack("!I", len(data)) + data)
    header = json.loads(exact(sock, struct.unpack("!I", exact(sock, 4))[0]))
    length = header.get("result", {}).get("byteLength", 0)
    return header, exact(sock, length)


@contextlib.contextmanager
def process(args, **kwargs):
    child = subprocess.Popen(args, **kwargs)
    try:
        yield child
    finally:
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()


@contextlib.contextmanager
def window(width, height, role):
    with process(
        ["/usr/bin/python3", str(ROOT / "tests/x11_fixture.py"), str(width), str(height), role],
        stdout=subprocess.PIPE,
    ) as child:
        assert select.select([child.stdout], [], [], 5)[0], "GTK fixture failed to initialize"
        yield json.loads(child.stdout.readline())["window"], child


def connect(path):
    client = socket.socket(socket.AF_UNIX)
    client.settimeout(4)
    client.connect(str(path))
    return client


def op(sock, name, **params):
    return call(sock, op=name, params=params)


def assert_error(response, code):
    assert response.get("error", {}).get("code") == code, response


def exercise(binary, window_id, width, height, bus, pause_process=None):
    env = dict(os.environ)
    with tempfile.TemporaryDirectory(prefix="vision-x11-") as directory, contextlib.ExitStack() as stack:
        path = Path(directory) / "vision.sock"
        if bus == "absent":
            env.pop("DBUS_SESSION_BUS_ADDRESS")
        if bus == "broken":
            env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={directory}/missing-bus"
        if bus == "stalled":
            silent = stack.enter_context(socket.socket(socket.AF_UNIX))
            silent.bind(str(Path(directory) / "silent-bus"))
            silent.listen()
            env["DBUS_SESSION_BUS_ADDRESS"] = f"unix:path={directory}/silent-bus"
        token = secrets.token_hex(32)
        with process([binary, "--socket", str(path), "--x11", os.environ["DISPLAY"], str(window_id)],
                     env=env, stdin=subprocess.PIPE) as service:
            service.stdin.write((token + "\n").encode())
            service.stdin.close()
            for _ in range(120):
                if path.exists() and path.stat().st_mode & 0o777 == 0o600:
                    break
                assert service.poll() is None, "Ultra failed to bind the test window"
                time.sleep(0.025)
            with connect(path) as observer, connect(path) as controller:
                session = call(observer, hello={"role": "observer"})[0]["sessionId"]
                assert call(controller, hello={"role": "control", "token": token})[0]["ok"]
                assert_error(op(observer, "observe")[0], "CAPTURE_NOT_AUTHORIZED")
                assert call(controller, control="authorize", params={"sessionId":session})[0]["ok"]
                if pause_process is not None:
                    # No post-redirect repaint while the target fixture is paused.
                    # Revoke while an actual X11 observation is waiting for Damage.
                    pause_process.send_signal(signal.SIGSTOP)
                    try:
                        with ThreadPoolExecutor(max_workers=1) as pool:
                            pending = pool.submit(op, observer, "observe")
                            time.sleep(0.15)
                            assert not pending.done(), "observation did not wait for repaint"
                            assert call(controller, control="revoke", params={"sessionId":session})[0]["ok"]
                            assert_error(pending.result()[0], "CAPTURE_NOT_AUTHORIZED")
                    finally:
                        pause_process.send_signal(signal.SIGCONT)
                    assert call(controller,control="authorize",params={"sessionId":session})[0]["ok"]
                header, jpeg = op(observer, "observe")
                assert header["ok"], header
                frame = header["result"]
                scale = max((width + 1919) // 1920, (height + 1079) // 1080)
                dimensions = (width // scale, height // scale)
                assert (frame["width"], frame["height"]) == dimensions, frame
                img = Image.open(io.BytesIO(jpeg)).convert("RGB")
                # The red covering window must not become part of the blue target.
                r, g, b = img.getpixel((dimensions[0] - 10, dimensions[1] - 10))
                assert b > r + 30 and b > g + 30, (r,g,b)
                perception = frame["perception"]
                assert perception["windowRect"] == [20,20,width,height], perception
                assert perception["monitors"], perception
                if bus == "live":
                    assert perception["accessibility"] == "available", perception
                    assert any(el["name"] == "Compute total" and el["rect"] for el in perception["elements"]), perception
                    # The known password/editor rectangle is masked in the JPEG.
                    sampled = [img.getpixel((x, 65)) for x in range(24, width - 24, 8)]
                    assert all(max(pixel) < 20 for pixel in sampled), sampled
                else:
                    assert perception["accessibility"] == "unavailable", perception
                    assert perception["elements"] == []
                assert "fixture-secret" not in json.dumps(perception)
                assert "fixture-sensitive" not in json.dumps(perception)
                fid = frame["frameId"]
                assert op(observer, "inspect", frameId=fid, region=[0,0,*dimensions])[1] == jpeg
                assert op(observer, "release_frame", frameId=fid)[0]["ok"]
                assert_error(op(observer,"inspect",frameId=fid,region=[0,0,1,1])[0], "FRAME_UNAVAILABLE")
                assert call(controller,control="revoke",params={"sessionId":session})[0]["ok"]
                assert_error(op(observer,"observe")[0],"CAPTURE_NOT_AUTHORIZED")
                observer.close()
                for _ in range(30):
                    reply = call(controller,control="revoke",params={"sessionId":session})[0]
                    if reply.get("error",{}).get("code") == "SESSION_UNAVAILABLE":
                        break
                    time.sleep(0.02)
                assert_error(reply,"SESSION_UNAVAILABLE")
    print(f"X11 {width}×{height}, AT-SPI {bus}: passed", flush=True)


def node_ultra_ipc_compat_check(binary, cli, window_id):
    """Drive 1.1a: the same real-ultra-ipc.js capabilities check as
    tests/node_compatibility.rs, but against the real X11 backend (bound to an
    actual Xvfb GTK window) instead of the fixture backend — confirming the
    off-by-default actuation plane is equally invisible to the real AIVOR CLI
    client when the service is observing a genuine window, not just a
    synthetic one. No --enable-actuation is passed.
    """
    with tempfile.TemporaryDirectory(prefix="vision-node-x11-") as directory:
        path = Path(directory) / "vision.sock"
        token = secrets.token_hex(32)
        with process(
            [binary, "--socket", str(path), "--x11", os.environ["DISPLAY"], str(window_id)],
            stdin=subprocess.PIPE,
        ) as service:
            service.stdin.write((token + "\n").encode())
            service.stdin.close()
            for _ in range(120):
                if path.exists() and path.stat().st_mode & 0o777 == 0o600:
                    break
                assert service.poll() is None, "Ultra failed to bind the test window"
                time.sleep(0.025)
            script = (
                "const { connectUltra } = require(" + json.dumps(str(Path(cli) / "src/ultra-ipc.js")) + ");\n"
                "(async () => {\n"
                "  const session = await connectUltra(" + json.dumps(str(path)) + ", 'x11');\n"
                "  const captureAuthorized = await session.authorized();\n"
                "  if (captureAuthorized !== false) {\n"
                "    throw new Error('expected captureAuthorized === false, got ' + captureAuthorized);\n"
                "  }\n"
                "  session.close();\n"
                "  process.exit(0);\n"
                "})().catch(error => { console.error(error); process.exit(1); });\n"
            )
            subprocess.run(["node", "-e", script], check=True)
    print("X11 real backend, Node ultra-ipc.js capabilities compat: passed", flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", default=str(ROOT / "target/debug/aivor-vision"))
    parser.add_argument("--cli", help="Aivor CLI checkout for the optional native E2E")
    parser.add_argument("--configured-model-home", help="Read the normal Aivor config from this home and test its loopback model")
    parser.add_argument("--large", action="store_true", help="Also test downscale in a display at least 2200×1200")
    args = parser.parse_args()
    if args.configured_model_home and not args.cli:
        parser.error("--configured-model-home requires --cli")
    # xvfb-run owns the isolated display and XAUTHORITY.
    assert os.environ.get("AIVOR_TEST_XVFB") == "1"
    assert os.environ.get("DISPLAY", "").startswith(":")
    assert os.environ.get("DBUS_SESSION_BUS_ADDRESS")
    with window(420, 270, "target") as (target, child), window(500, 300, "decoy"):
        exercise(args.binary, target, 420, 270, "live", pause_process=child)
        exercise(args.binary, target, 420, 270, "absent")
        exercise(args.binary, target, 420, 270, "stalled")
        if args.cli:
            node_ultra_ipc_compat_check(args.binary, args.cli, target)
            env = dict(os.environ, AIVOR_ULTRA_TEST_BIN=args.binary, AIVOR_ULTRA_TEST_X11=str(target))
            command = ["node", "--test"]
            if args.configured_model_home:
                env["AIVOR_ULTRA_REAL_CONFIG_HOME"] = args.configured_model_home
                command.append("--test-name-pattern=configured local model")
            subprocess.run([*command, "test/ultra-vision.test.js"], cwd=args.cli, env=env, check=True)
    with window(740, 330, "target") as (target, _), window(820, 390, "decoy"):
        exercise(args.binary, target, 740, 330, "broken")
    if args.large:
        with window(2000, 900, "target") as (target, _):
            exercise(args.binary, target, 2000, 900, "absent")


if __name__ == "__main__":
    main()
