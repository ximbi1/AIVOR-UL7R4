# Handbook de Vision 1

## Qué entrega

| Archivo | Responsabilidad |
|---|---|
| `src/main.rs` | Lee el secreto por stdin y arranca el servicio Linux. |
| `src/server.rs` | Socket, comprobación del peer, sesión, rol de control y dispatch. Serializa revocación y publicación de media. |
| `src/wire.rs` | Framing JSON binario, lectura fragmentada, escritura acotada y deadlines. |
| `src/state.rs` | Permisos por generación, referencias opacas, retención y cuotas. |
| `src/fixture.rs` | Cuatro bloques de color reproducibles, ROI y codificación JPEG. |
| `tests/ipc.rs` | Lanza el binario y prueba el socket real en directorios temporales. |
| `docs/IPC-v1.md` | Contrato del cliente y del plano de autorización. |

## Decisiones para revisión

- **Autorización explícita de captura.** Una conexión de observación nace sin permiso y una sesión de control la autoriza. Un permiso nuevo tiene generación propia. La prueba de carrera revoca y vuelve a autorizar mientras la observación antigua sigue pausada; esa observación se rechaza. La revocación se arbitra en el servicio.
- **Media efímera.** Se guarda el RGB del fixture necesario para inspeccionar y se codifica JPEG al responder. El socket lleva bytes JPEG tras el JSON. Las referencias pertenecen a la conexión, vencen a los diez segundos y pueden liberarse antes. Se cierra ante una entrega incompleta.
- **Recursos acotados.** Un solo proceso con conexiones y frames limitados. Se usan threads de sistema y sockets de la biblioteca estándar. `libc` aporta credenciales del peer y escritura no bloqueante; Cargo aporta JSON, JPEG, números aleatorios y comparación de secreto. No hay executor asíncrono ni dependencias gráficas.
- **Atribución.** El fixture y el IPC son código nuevo. Freefall fue referencia arquitectónica. Véanse los [avisos de terceros](../THIRD_PARTY_NOTICES.md).

## Ejemplo local

Con `cargo build --locked` ya ejecutado, este ejemplo usa un socket temporal, autoriza una sesión, recibe el JPEG en memoria y lo libera.

```sh
python3 - <<'PY'
import json
import secrets
import socket
import struct
import subprocess
import tempfile
import time
from pathlib import Path

def exactly(sock, size):
    data = bytearray()
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        if not chunk:
            raise EOFError("respuesta incompleta")
        data.extend(chunk)
    return bytes(data)

def call(sock, **fields):
    payload = json.dumps({"version": 1, "id": "demo", **fields}).encode()
    sock.sendall(struct.pack("!I", len(payload)) + payload)
    size, = struct.unpack("!I", exactly(sock, 4))
    reply = json.loads(exactly(sock, size))
    if not reply["ok"]:
        raise RuntimeError(reply["error"]["code"])
    return reply

with tempfile.TemporaryDirectory(prefix="vision-demo-") as directory:
    path = Path(directory) / "vision.sock"
    secret = secrets.token_hex(32)
    process = subprocess.Popen(
        ["target/debug/aivor-vision", "--socket", str(path)], stdin=subprocess.PIPE
    )
    try:
        process.stdin.write((secret + "\n").encode())
        process.stdin.close()
        deadline = time.monotonic() + 3
        while not path.exists():
            if process.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError("servicio no disponible")
            time.sleep(0.01)
        with socket.socket(socket.AF_UNIX) as observer, socket.socket(socket.AF_UNIX) as operator:
            for connection in (observer, operator):
                connection.settimeout(4)
                connection.connect(str(path))
            session = call(observer, hello={"role": "observer"})["sessionId"]
            call(operator, hello={"role": "control", "token": secret})
            call(operator, control="authorize", params={"sessionId": session})
            frame = call(observer, op="observe", params={})["result"]
            jpeg = exactly(observer, frame["byteLength"])
            print(f'Fixture: {frame["width"]} × {frame["height"]}, {len(jpeg)} bytes JPEG')
            call(observer, op="release_frame", params={"frameId": frame["frameId"]})
    finally:
        process.terminate()
        process.wait(timeout=5)
PY
```

## Verificación y límites

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Resultado de esta entrega en Linux con Rust 1.95.0: 4 pruebas unitarias y 5 pruebas de integración pasaron. También pasaron formato, Clippy con advertencias como errores y el ejemplo de este handbook.

La suite prueba determinismo, recortes y sus límites, rechazo de roles, fragmentación de requests, longitudes inválidas, mensaje parcial con timeout, cuota y expiración real, aislamiento entre sesiones, permisos del directorio y socket, desconexión y devolución de slots. Una prueba con un par Unix pausa la adquisición para verificar la revocación durante `observe`.

Linux y objeto sintético exclusivamente. La prueba funcional no acredita captura real. El proceso no implementa actuación, X11, Wayland, audio, overlays, inferencia ni cambios en Aivor CLI. Si el servicio se termina de forma abrupta puede quedar la entrada del socket; comprobar que el proceso anterior terminó antes de retirar ese archivo del directorio privado o usar uno nuevo. Un cliente debe descartar bytes recibidos si la respuesta queda parcial.
