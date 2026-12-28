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

## Plano de actuación (Drive 1.1a/1.1b/1.1c) — permiso independiente, alcanzable solo bajo las condiciones de 1.1c

Drive 1.1a añade un **segundo permiso, completamente independiente** del de captura, sobre la misma sesión observadora. Autorizar o revocar uno nunca lee ni escribe el estado del otro — tienen generaciones de ticket separadas en el servicio.

```json
{"version":1,"id":"c3","control":"authorize_actuation","params":{"sessionId":"081c9b8cf957c4513cd6387760def4fc"}}
{"version":1,"id":"c4","control":"revoke_actuation","params":{"sessionId":"081c9b8cf957c4513cd6387760def4fc"}}
```

Ambas responden con `actuationAuthorized` en `result`, con la misma idempotencia y alcance por `sessionId` que `authorize`/`revoke`. `revoke_actuation` funciona siempre, en cualquier circunstancia — revocar nunca puede fallar por una razón distinta de que la sesión ya no exista. Desde Drive 1.1c, `revoke_actuation` intenta además, de forma best-effort y acotada, liberar cualquier botón que esa sesión retenga en ese mismo momento — no es necesario desconectarse para que surta efecto.

**`authorize_actuation` depende además de un interruptor de arranque del propio proceso** (`--enable-actuation`, ausente por defecto — ver `README.md`/`DRIVE-1-1.md`) **y, desde Drive 1.1c, de que no haya una parada de emergencia activa** (ver más abajo). Sin el flag de arranque, devuelve siempre `ACTUATION_DISABLED`; con una parada activa, devuelve `EMERGENCY_STOPPED`. Ninguno de los dos es un error que valga la pena reintentar a ciegas sin que la condición subyacente cambie. `revoke_actuation` no depende de ninguno de los dos.

**Distinción normativa, vigente en toda la serie Drive 1.1:** `actuationAuthorized: true` en `capabilities` (ver más abajo) significa exclusivamente que **esta sesión tiene el permiso concedido** — nunca que exista una capacidad operativa capaz de ejecutar esa autorización. La única señal de capacidad operativa es `actuationSupported`. Un cliente nunca debe interpretar `actuationAuthorized: true` como "puedo enviar una acción física" — debe comprobar siempre `actuationSupported` también.

### Parada de emergencia (Drive 1.1c)

Mecanismo global, independiente de cualquier sesión, del propio AIVOR CLI y del cliente IPC — un hilo de monitorización XInput2 detecta una doble pulsación física de Escape (nunca sintética — ver `DRIVE-1-1.md`) y detiene inmediatamente toda actuación, en curso o futura, sin depender de este socket para activarse.

```json
{"version":1,"id":"c5","control":"clear_emergency_stop","params":{}}
```

Deliberadamente **sin** `sessionId` — es el único control op global. Rearma la parada, revocando primero el `actuationAuthorized` de **todas** las sesiones abiertas (cada una necesita volver a llamar `authorize_actuation` explícitamente tras el rearme) y solo entonces republicando disponibilidad. Falla con `EMERGENCY_MONITOR_UNAVAILABLE` si el monitor de este proceso no está operativo (requiere reiniciar el servicio, ningún reintento ayuda), o con `RECOVERY_PENDING` si aún hay una acción admitida sin resolver o un dispositivo retenido sin confirmar su liberación (reintentar más tarde sí tiene sentido). Es idempotente: si no hay ninguna parada activa, responde éxito sin tocar nada.

`capabilities` gana `emergencyStopped: bool` (global, no por sesión) — permite a un cliente distinguir "temporalmente parado, puede recuperarse" de "nunca disponible en este build" sin necesidad de intentar una acción primero.

### Operaciones de actuación (Drive 1.1b, alcanzables desde Drive 1.1c)

El backend XTest de clic y movimiento (`src/capture/x11.rs`, probado directamente contra una ventana GTK real en Xvfb — ver `DRIVE-1-1.md`) es alcanzable por IPC únicamente cuando, a la vez: el proceso arrancó con `--enable-actuation`, el backend es `x11` real, el monitor de emergencia está operativo, y no hay una parada activa. Fuera de esas condiciones (incluido cualquier build sin el flag de arranque — el único caso que existe hoy sin intervención del operador), el servicio refuta incondicionalmente con `ACTUATION_UNSUPPORTED` o `EMERGENCY_STOPPED`, según cuál sea la causa.

```json
{"version":1,"id":"a1","op":"act_move","params":{"frameId":"…","x":120,"y":40,"clientActionId":"move-1"}}
{"version":1,"id":"a2","op":"act_click","params":{"frameId":"…","x":120,"y":40,"button":"left","clientActionId":"click-1"}}
{"version":1,"id":"a3","op":"act_release_all","params":{}}
{"version":1,"id":"a4","op":"act_key","params":{"frameId":"…","keys":["ctrl","c"],"clientActionId":"combo-1"}}
{"version":1,"id":"a5","op":"act_type","params":{"frameId":"…","text":"¡Ñandú, ça va!","clientActionId":"type-1"}}
```

- `x`/`y` se expresan en el **mismo espacio de píxeles que el JPEG de `frameId`** (igual que `inspect`), nunca en coordenadas de pantalla. El servicio transforma esas coordenadas a través de la geometría de la ventana capturada en ese `frameId` exacto, y revalida esa geometría (tolerancia cero) justo antes de actuar.
- `button` admite `"left"`, `"middle"`, `"right"`.
- `clientActionId` (1–64 caracteres, mismas reglas que `id`) es obligatorio en `act_move`/`act_click` — deduplica por sesión: una vez usado, un `clientActionId` queda reclamado permanentemente durante toda la vida de esa sesión. La misma combinación de id y parámetros nunca se re-ejecuta y devuelve el resultado ya conocido, **incluso tras revocar y volver a autorizar actuación** — una generación nueva nunca convierte un id ya usado de vuelta en una acción "fresca"; el mismo id con parámetros distintos se rechaza (`ACTION_ID_CONFLICT`); un id genuinamente nunca visto en esa sesión sigue ejecutando una acción nueva con normalidad.
- `act_release_all` requiere `sessionId` (vía el envoltorio IPC estándar) y solo libera lo que esa MISMA sesión causó que quedara retenido — nunca el estado global del backend ni el de otra sesión, incluso si su propio ticket de actuación ha sido revocado. No requiere `clientActionId` ni ticket de actuación vigente — es la única operación de actuación que funciona incondicionalmente, best-effort, incluso sin autorización, pero siempre acotada a los recursos propios de quien la invoca.
- `act_move` se rechaza con `BUSY` mientras exista cualquier retención propia pendiente de resolver (confirmada o incierta) — mover el puntero con un botón físicamente abajo podría arrastrar lo que ese botón tenga agarrado. Tanto `act_move` como `act_click` revalidan `HELD_INPUT` (botones/modificadores reales) inmediatamente antes de cada evento que podría interferir con entrada del usuario real, no solo una vez al principio.
- Una sesión que se desconecta mientras conserva un botón retenido no necesita (ni puede) llamar `act_release_all` ella misma — el servicio intenta liberar esos recursos de forma best-effort y acotada en el momento de la desconexión; si no puede completarlo a tiempo, el botón permanece retenido bajo el id de esa sesión hasta que sí pueda, nunca se declara "limpio" sin confirmación.
- Repetir un `clientActionId` cuyo resultado ya es conocido (éxito, rechazo o incierto) se resuelve siempre desde la tabla de deduplicación, incluso si la referencia visual (`frameId`) original ya expiró o fue liberada — solo una acción genuinamente nueva necesita un `frameId` todavía vigente.
- Respuesta de éxito: `{}` para las cuatro. Nunca se reenvía un resultado "éxito" si la operación no se ejecutó realmente.

**`act_key` (Drive 1.2a)** — pulsa y suelta una combinación de teclas nombradas contra la ventana vinculada. Ver `DRIVE-1-2.md` para el diseño de seguridad completo; resumen normativo aquí:

- `keys`: lista ordenada de 1 a 4 nombres de tecla (de 0 a 3 modificadores — `ctrl`, `alt`, `shift`, `super` — seguidos de exactamente una tecla final no modificadora), de una tabla cerrada (letras, dígitos, F1–F12, flechas, `tab`/`escape`/`return`/`enter`/`space`/`backspace`/`delete`/`insert`/`home`/`end`/`pageup`/`pagedown`). Nunca texto arbitrario ni teclas que exigirían síntesis implícita de Shift — eso es Drive 1.2b.
- `frameId` ancla la operación a una captura vigente de la ventana vinculada (igual liveness-check que `act_move`/`act_click`), pero su geometría nunca se usa — `act_key` verifica el **foco de entrada real**, no un punto.
- Antes de CUALQUIER evento físico: la combinación completa se resuelve y valida (nombres conocidos, forma correcta, sin duplicados, no es un atajo global conocido) y se verifica el foco. El foco se revalida de nuevo antes de CADA pulsación individual, no solo la primera — perderlo a mitad de combinación impide la siguiente tecla, pero nunca impide liberar lo que ya estaba físicamente pulsado.
- La liberación es incondicional y en **orden inverso** al de pulsación una vez que la primera tecla aterrizó — igual disciplina que `act_click`.
- `clientActionId` sigue las mismas reglas de deduplicación que `act_move`/`act_click`.

**`act_type` (Drive 1.2b)** — escribe una cadena de texto carácter a carácter contra la ventana vinculada. Ver `DRIVE-1-2.md` para el diseño de seguridad completo; resumen normativo aquí:

- `text`: cadena no vacía, de hasta 64 caracteres Unicode, cada uno dentro del rango ASCII imprimible o Latin-1 Suplementario (cubre el alfabeto español/catalán básico — `ñ`, `ç`, `¡`, `¿`, etc. — sin ninguna tabla por idioma). Nunca interpretado como keysyms arbitrarios fuera de ese rango cerrado.
- `frameId` ancla la operación igual que `act_key` (liveness, nunca geometría) — `act_type` también verifica el **foco de entrada real**.
- Antes de CUALQUIER evento físico: la cadena entera se resuelve contra una única lectura coherente del keymap y del estado XKB (grupo activo + ningún modificador bloqueado/enganchado); cualquier carácter no resoluble de forma directa y no ambigua (incluidas las secuencias de tecla muerta, p. ej. acentos en el layout "es" real, y cualquier cosa que exigiría AltGr) rechaza la cadena ENTERA antes de escribir nada.
- Cada carácter es autocontenido: Shift (si hace falta) y la tecla se pulsan y se sueltan antes de pasar al siguiente — no se retiene nada entre caracteres. Foco, entrada ajena, cancelación y estado de teclado se revalidan antes de CADA pulsación individual, incluida la del carácter tras un Shift propio.
- Un carácter que completó y se liberó limpiamente cuenta como efecto físico real para el resto de la operación — una interrupción posterior nunca se reporta como "nada ocurrió" solo porque no quede nada retenido en ese instante.
- `clientActionId` sigue las mismas reglas de deduplicación que el resto de `act_*`.

**Nuevos códigos de error** (acumulados sobre los de Drive 1.1a):

| Código | Motivo |
|---|---|
| `ACTUATION_UNSUPPORTED` | No hay backend físico alcanzable — en Drive 1.1b, siempre, en cualquier build real. |
| `ACTUATION_NOT_AUTHORIZED` | La sesión no tiene un ticket de actuación vigente. |
| `TARGET_CHANGED` | La geometría de la ventana ya no coincide con la observación referenciada (tolerancia cero). |
| `TARGET_OCCLUDED` | Otra ventana está actualmente al frente en el punto solicitado — el evento físico nunca se envía. |
| `TARGET_UNVERIFIABLE` | Una consulta necesaria para determinar la ventana receptora efectiva falló — nunca se trata como "despejado", nunca se envía el evento. |
| `HELD_INPUT` | Un botón o modificador ya está físicamente retenido por entrada real del usuario; se rehúsa actuar para no interferir con él. |
| `ACTION_CANCELLED` | La acción se canceló antes de completarse, sin haber llegado a enviar ningún evento físico. |
| `ACTION_ID_CONFLICT` | El mismo `clientActionId` se reutilizó con parámetros distintos, dentro de la misma sesión. |
| `ACTION_UNCERTAIN` | La acción se interrumpió después de que pudiera haber tenido efecto físico (incluido un timeout del despachador); su resultado real es desconocido — nunca se reintenta automáticamente, por nadie, y nunca se reporta como el `TIMEOUT` reintentable usado para observaciones. |
| `EMERGENCY_STOPPED` (Drive 1.1c) | Actuación detenida por una parada de emergencia activa. Reintentable — puede recuperarse tras un `clear_emergency_stop` explícito. |
| `RECOVERY_PENDING` (Drive 1.1c) | `clear_emergency_stop` rehusado: todavía hay una acción admitida sin resolver, o un dispositivo retenido sin confirmar su liberación. Reintentable. |
| `EMERGENCY_MONITOR_UNAVAILABLE` (Drive 1.1c) | El monitor de emergencia de este proceso no está operativo. No reintentable — requiere reiniciar el servicio. |
| `FOCUS_UNVERIFIABLE` (Drive 1.2a) | El foco de entrada no pudo verificarse con confianza como la ventana autorizada (o un descendiente). Nunca se envía la tecla "por si acaso". |
| `COMBINATION_UNSUPPORTED` (Drive 1.2a) | La combinación de teclas solicitada se rechaza antes de enviar ningún evento físico — forma inválida, nombre desconocido/ambiguo, o un atajo global de escritorio conocido y excluido. No reintentable tal cual. |
| `TEXT_UNSUPPORTED` (Drive 1.2b) | El texto solicitado se rechaza antes de enviar ningún evento físico — vacío, demasiado largo, o con al menos un carácter que el layout activo no puede producir de forma directa y no ambigua (fuera del rango admitido, o solo alcanzable mediante tecla muerta, AltGr o un grupo no base). No reintentable tal cual. |
| `KEYBOARD_STATE_UNSUPPORTED` (Drive 1.2b) | El estado de teclado en vivo no es de confianza para escribir texto — un grupo de layout no base activo, o un modificador bloqueado/enganchado (p. ej. Bloq Mayús — incluye también Bloq Num, sin distinción, comportamiento conservador intencional). Nunca modificado ni liberado por el servicio. Reintentable una vez el estado cambie por sí solo. |
| `KEYMAP_CHANGED` (Drive 1.2b) | El keymap vigente ya no coincide con el usado para resolver la cadena completa — un cambio de asignación de teclas aterrizó a mitad de escritura, aunque el grupo y el estado de bloqueo sigan siendo los mismos. Los caracteres restantes nunca se envían. Reintentable una vez el keymap se estabilice. |

Ningún cliente debe reintentar `ACTION_UNCERTAIN` esperando resolverlo — el estado queda así de forma permanente para esa sesión; solo una observación nueva y una decisión explícita (fuera de este protocolo) pueden continuar con seguridad.

## Operaciones de observación

```json
{"version":1,"id":"q1","op":"capabilities","params":{}}
```

| Operación | Parámetros | Respuesta en `result` |
|---|---|---|
| `health` | `{}` | `available`, `serviceVersion`. |
| `capabilities` | `{}` | `available`, `backend`, `captureSupported`, `captureAuthorized`, `actuationSupported`, `actuationAuthorized`, `emergencyStopped`. `actuationAuthorized` refleja el permiso real de esta sesión (ver sección de actuación arriba); `actuationSupported` es `true` solo cuando el flag de arranque, un backend `x11` real, un monitor de emergencia operativo y la ausencia de parada se dan TODOS a la vez (Drive 1.1c) — `false` en cualquier otro caso, incluida cualquier build sin `--enable-actuation`. `emergencyStopped` es global, no por sesión. |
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
| `ACTUATION_DISABLED` (Drive 1.1a) | El proceso arrancó sin `--enable-actuation`. No es reintentable — ninguna repetición de `authorize_actuation` tendrá éxito contra este proceso. |

El servicio no registra mensajes, tokens, handles ni imágenes. Los errores estructurados usan textos fijos. El socket y su secreto delimitan participantes locales previstos, sin ofrecer aislamiento frente a un proceso del mismo UID capaz de inspeccionar o controlar al launcher.
