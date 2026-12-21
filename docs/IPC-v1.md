# IPC Vision v1

## Transporte

Socket Unix local y del mismo usuario. El servicio exige una ruta absoluta en un directorio dedicado `0700` del usuario, con ancestros de confianza y sin enlaces simbólicos. Crea el socket con modo final `0600` y verifica el UID efectivo del peer con `SO_PEERCRED`. Si ya existe una entrada en la ruta, se preserva y el arranque falla. Usar un directorio de runtime del usuario y un path corto dentro del límite de Linux para sockets Unix.

Cada mensaje JSON UTF-8 lleva un prefijo de **4 bytes uint32 big-endian** que indica su longitud, entre 1 y 16 384 bytes. El prefijo no se cuenta. Si una respuesta incluye `result.byteLength`, siguen exactamente esos bytes JPEG sin prefijo adicional. Los clientes deben leer la longitud completa, aunque el stream la entregue fragmentada. Una petición en vuelo por conexión. Los IDs de correlación contienen entre 1 y 64 caracteres ASCII alfanuméricos, punto, guion o guion bajo.

## Inicio y ciclo de sesión

Mensaje inicial de observador, sin permiso de captura:

```json
{"version":1,"id":"h1","hello":{"role":"observer"}}
```

Para operar el plano de autorización, una conexión de confianza inicia con `hello: {"role":"control","token":"…"}`. El token consta de los mismos 64 caracteres hexadecimales entregados por el launcher mediante stdin. Se compara en tiempo constante para tokens del tamaño admitido. El servicio devuelve un `sessionId` opaco de 32 dígitos hexadecimales, único entre sesiones vivas, y el backend. La conexión queda vinculada a esa sesión. Las peticiones ordinarias no admiten un identificador de sesión alternativo.

```json
{"version":1,"id":"h1","sessionId":"081c9b8cf957c4513cd6387760def4fc","ok":true,"result":{"backend":"fixture"}}
```

Sólo la sesión de control puede autorizar o revocar una sesión observadora existente. Estas son operaciones del plano de sesión y no se exponen como herramientas de observación.

```json
{"version":1,"id":"c1","control":"authorize","params":{"sessionId":"081c9b8cf957c4513cd6387760def4fc"}}
{"version":1,"id":"c2","control":"revoke","params":{"sessionId":"081c9b8cf957c4513cd6387760def4fc"}}
```

Ambas responden con `captureAuthorized` en `result`, y son idempotentes mientras la sesión exista. El alcance lo fija el proceso. Se mantiene el backend `fixture` y Vision 3 añade `x11` para una única ventana vinculada por el launcher. El permiso dura hasta revocación, cierre o timeout de la sesión observadora. Cerrar la conexión de control deja vigentes los permisos ya concedidos. Una reconexión del observador crea una sesión nueva sin permiso. Revocar elimina los frames, invalida el permiso en vuelo y descarta los resultados de la generación anterior incluso si se concede uno nuevo. El proceso de servicio reiniciado comienza sin sesiones ni frames.

## Operaciones de observación

```json
{"version":1,"id":"q1","op":"capabilities","params":{}}
```

| Operación | Parámetros | Respuesta en `result` |
|---|---|---|
| `health` | `{}` | `available`, `serviceVersion`. |
| `capabilities` | `{}` | `available`, `backend`, `captureSupported`, `captureAuthorized`, `actuationSupported`, `actuationAuthorized`. Las dos últimas son siempre falsas. |
| `observe` | `{}` | `frameId` opaco, `expiresInMs`, `mime`, `byteLength`, `width`, `height`. Después del JSON, los bytes JPEG. Requiere permiso de esa sesión. |
| `inspect` | `{"frameId":"…","region":[x,y,width,height]}` | `expiresInMs`, `mime`, `byteLength`, `width`, `height`, seguidos de un JPEG del recorte. Usa coordenadas enteras en píxeles desde la esquina superior izquierda del frame original. La región debe tener área positiva y caber completa. No se crea otro handle ni se renueva el TTL. |
| `release_frame` | `{"frameId":"…"}` | `{}`. Libera la referencia si pertenece a la conexión. Un ID válido ajeno, vencido, inexistente o ya liberado recibe la misma respuesta sin efecto sobre otras sesiones. |

`expiresInMs` es el tiempo restante aproximado al iniciar la entrega, con el reloj monótono del servicio. El cliente debe liberar su copia cuando termine de usarla.

En `observe` con backend `x11`, el campo opcional `perception` contiene `windowRect` y `monitors` en coordenadas raíz X11, `accessibility` con estado `available` o `unavailable` y `elements` con `role`, `name`, `states` y `rect`. El rectángulo de cada elemento se expresa en píxeles del JPEG y puede ser nulo. El tamaño máximo X11 es 1920 × 1080. El JPEG de un `inspect` no repite los metadatos. El saludo, los campos existentes, el framing y la respuesta fixture conservan su forma.

## Recursos, errores y plazos

- Máximo de cinco conexiones en curso y cuatro observadores. Una vez autenticados los observadores, queda capacidad para una conexión de control. Una conexión sin handshake también usa un slot hasta su plazo.
- Una adquisición del fixture en curso. Los recortes sólo leen frames de su sesión. Límite de dos frames o 8 MiB en cache por sesión y 16 MiB de cache global, con TTL de 10 s. El fixture conserva 9 216 bytes RGB por frame, así que aquí domina el límite por número de frames. Respuestas JPEG de hasta 4 MiB. El servicio limpia periódicamente la cache y vuelve a comprobar vigencia al acceder o enviar.
- 3 s para empezar el handshake, 30 s de inactividad entre mensajes, 3 s para completar el framing tras el primer byte y 3 s para escribir una respuesta completa. Un EOF limpio, mensaje incompleto, timeout o error de escritura cierra y libera los recursos de conexión.
- El servicio revalida el permiso y el frame inmediatamente antes de cada escritura no bloqueante de media. Si revoca o expira después de empezar a emitir la respuesta, cierra la conexión. El cliente descarta el mensaje o JPEG parcial. Los bytes ya entregados al kernel o al cliente quedan fuera de esa garantía. El servicio no rastrea copias realizadas por consumidores.
- El límite de conexiones usa un aviso `BUSY` de mejor esfuerzo al rechazar el socket. Un cliente puede recibir EOF antes de completar ese error. Los demás errores ordinarios llevan un envelope estructurado.

```json
{"version":1,"id":"q1","sessionId":null,"ok":false,"error":{"code":"UNAUTHORIZED","message":"This connection cannot use that role or operation.","retryable":false}}
```

| Código | Motivo |
|---|---|
| `VERSION_UNSUPPORTED` | Versión distinta de 1. |
| `BAD_FRAME` | Longitud inválida, JSON no válido. El servicio cierra tras intentar responder. |
| `BAD_REQUEST` | Estructura, campos, operación o ROI inválidos. |
| `UNAUTHORIZED` | Rol, token o uso del plano de control denegados. |
| `CAPTURE_UNAVAILABLE` | La ventana vinculada no está disponible o aún no repintó. |
| `CAPTURE_NOT_AUTHORIZED` | La sesión no tiene permiso vigente o revocó la generación de la petición. |
| `SESSION_UNAVAILABLE` | El objetivo del operador no es una sesión observadora viva. |
| `FRAME_UNAVAILABLE` | Handle ajeno, inexistente, vencido o liberado. |
| `LIMIT_EXCEEDED` | Cuota de frames o tamaño de media. |
| `BUSY` | Admisión o adquisición ocupada. |
| `TIMEOUT` | Se agotó el plazo de adquisición antes de publicar. |
| `INTERNAL` | Fallo interno sin divulgar información del proceso. |

El servicio no registra mensajes, tokens, handles ni imágenes. Los errores estructurados usan textos fijos. El socket y su secreto delimitan participantes locales previstos, sin ofrecer aislamiento frente a un proceso del mismo UID capaz de inspeccionar o controlar al launcher.
