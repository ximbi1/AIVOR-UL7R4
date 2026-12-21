# Vision 3 · Percepción X11 de una ventana

El fixture sigue siendo el backend predeterminado. Para elegir X11, el operador inicia Ultra con `--socket PATH --x11 :N XID`, donde `XID` es la ventana cliente en hexadecimal o decimal. El launcher entrega el secreto de control por stdin, como antes. El servicio vincula la ventana y el proceso local al arrancar. La autorización del observador sigue siendo explícita, específica de esa sesión y limitada a esa ventana. El IPC no permite elegir otra ventana, obtener el escritorio completo ni enviar entrada.

## Captura y semántica

- X11 lee el pixmap de XComposite y espera evidencia de un repintado completo de XDamage tras la redirección. Un cambio de mapa o geometría invalida el estado de pintura. Se verifica la identidad, el estado visible y la geometría alrededor de la lectura. No se usa un recorte del framebuffer raíz. Una ventana sin repintar puede dar `CAPTURE_UNAVAILABLE`.
- El tamaño original y el origen vienen de X11. RandR anuncia hasta 16 rectángulos de monitor, con la geometría raíz como fallback. El redimensionamiento por divisor entero acota la imagen a 1920 × 1080; la lectura original se limita a 64 MiB a 32 bits. Se conservan las cuotas de frames y JPEG. `inspect` usa píxeles de la imagen entregada.
- AT-SPI es oportunista. Se vincula el bus único al PID de la ventana y se requiere un toplevel de geometría coincidente. Se recorren hasta 64 nodos, ocho niveles y 16 hijos por nodo con un presupuesto corto de consulta. La respuesta incluye como máximo 16 controles admitidos, nombres de 72 caracteres, estados permitidos y rectángulos relativos al JPEG. Nunca consulta valores, descripciones ni texto de campos. Las regiones editables o de contraseña que identifica con geometría utilizable se enmascaran antes de guardar el RGB.
- Se revisa el permiso antes de leer píxeles y antes de consultar AT-SPI. Revocación, expiración y desconexión impiden publicar el resultado. Los JPEG, el RGB y la semántica quedan en memoria; la semántica se devuelve sólo con `observe` y no se conserva con el frame. Los estados de autorización y liberación permanecen en IPC v1.

## Límites

El alcance es una ventana X11 del usuario, con _NET_WM_PID disponible y visual TrueColor de 24 o 32 bits por píxel. X11 es una sesión compartida de confianza. Sus metadatos de cliente no son una barrera frente a otro cliente X11 malicioso. La captura y AT-SPI son lecturas consecutivas. Intersecciones, geometría aproximada, superficies embebidas y cambios de layout pueden limitar la correlación. La máscara depende del árbol que expone el toolkit. Una captura sin AT-SPI sigue siendo posible y puede incluir información visible de la ventana autorizada. En esta fase se ha validado contra GTK 3 en Xvfb; no se ha capturado la sesión XFCE activa ni probado un compositor Wayland. Una conexión AT-SPI bloqueada pierde su plazo y la captura devuelve sólo píxeles. La plaza AT-SPI se mantiene ocupada mientras drena, sin acumular trabajadores. Un X11 bloqueado ocupa la plaza de captura hasta que vuelve o se reinicia el servicio; el IPC conserva su plazo y la revocación sigue disponible.

## Verificación aislada

Se requieren Xvfb, xauth, D-Bus, GTK 3/PyGObject, Pillow para las aserciones visuales y Node para el E2E opcional.

```sh
cargo build --locked
cargo test --locked
scratch=$(mktemp -d)
env -i PATH="$PATH" HOME="$scratch" TMPDIR="$scratch" AIVOR_TEST_XVFB=1 \
  NO_AT_BRIDGE=0 GTK_A11Y=atspi dbus-run-session -- \
  xvfb-run -a -s '-screen 0 2560x1440x24 -nolisten tcp' \
  /usr/bin/python3 tests/xvfb_e2e.py --large --cli /path/to/AIVOR_CLI
```

El ensayo valida una ventana azul aun cubierta por otra aplicación roja, geometría de dos tamaños, reducción de una ventana grande, controles AT-SPI, máscara de contraseña y fallback con bus ausente, roto o bloqueado. Pausa el GTK de prueba durante una adquisición para verificar la revocación. Comprueba además expulsión de handles tras liberación y cierre de sesión. El E2E de Aivor usa el binario Rust real y un modelo simulado HTTP en el mismo host.

El argumento opcional `--configured-model-home "$HOME"`, pasado con el valor del HOME habitual desde el shell exterior, carga el endpoint y el modelo mediante el loader de configuración de Aivor. Mantiene el HOME de la prueba aislado y usa exclusivamente la ventana GTK de Xvfb. El preflight exige visión habilitada. Para una máquina de confianza fuera de loopback, añadir `AIVOR_ULTRA_TRUST_CONFIGURED_ENDPOINT=1` al entorno aislado del comando. Aivor usa su endpoint HTTP(S) configurado para esa prueba con Xvfb.

Ejecutado con Rust 1.95.0: 9 pruebas Rust pasaron y Clippy pasó con advertencias como errores. El E2E completó 21 pruebas Node con el servicio real. Xvfb se probó a 1024 × 768, 1280 × 800 y 2560 × 1440, con ventanas de 420 × 270, 740 × 330 y 2000 × 900. Esta última llegó como JPEG de 1000 × 450.
