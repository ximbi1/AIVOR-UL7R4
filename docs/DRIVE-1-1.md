# Drive 1.1 · Backend de actuación segura sobre el escritorio Linux

Handbook de arquitectura, implementación y validación de la serie Drive 1.1. El contrato
público normativo vive en [`docs/IPC-v1.md`](IPC-v1.md) — este documento no lo duplica,
solo explica por qué está diseñado así y cómo se ha validado.

## Alcance de la serie

| PR | Contenido | Estado |
|---|---|---|
| 1.1a | Permisos de actuación independientes + plano de control + interruptor de modo Drive | Mergeado |
| **1.1b** | Backend XTest de clic/movimiento, validado de forma aislada, inalcanzable por IPC hasta 1.1c | **Esta entrega** |
| 1.1c | Parada de emergencia (XInput2 + doble-Escape) | Diseño, no implementado |
| 1.1d | Teclado (XTest + `keysyms`) | Diseño, no implementado |
| 1.1e | Scroll + AT-SPI `act_invoke` | Diseño, no implementado |

**Cero cambios en AIVOR CLI. Cero cambios en Runtime 2.2. Cero actuación física
alcanzable por IPC en ningún build real** — ver §«Drive 1.1b» para la garantía exacta.

## Por qué el orden cambió respecto al primer borrador

La primera versión de este plan proponía clic/movimiento antes que la parada de
emergencia. Se revisó: **ningún backend de actuación física debe ser alcanzable por el
camino público de IPC antes de que exista un mecanismo de parada que no dependa de AIVOR
CLI, del socket IPC, ni del mismo lock que protege al actuador.** Por eso 1.1b (clic/
movimiento) se implementará como código probado de forma aislada pero **inalcanzable
por IPC** hasta que 1.1c (parada de emergencia) esté mergeado.

## Decisiones de diseño de 1.1a

### 1. Compatibilidad con AIVOR CLI — la corrección más importante de este PR

Un borrador anterior de este plan asumía que ampliar `capabilities.actuationSupported`/
`actuationAuthorized` más allá de `false` sería compatible con los consumidores
existentes. Es falso: `src/ultra-ipc.js` (AIVOR CLI) tiene, hoy, esta comprobación:

```js
if (result?.available !== true || result.backend !== backend || result.captureSupported !== true
    || typeof result.captureAuthorized !== 'boolean'
    || result.actuationSupported !== false || result.actuationAuthorized !== false) {
  close();
  throw new Error('Invalid Ultra capabilities');
}
```

Cualquier valor de esos dos campos que no sea exactamente `false` **cierra la conexión y
lanza una excepción** en el cliente real. La corrección: un interruptor de arranque
explícito y ausente por defecto, `--enable-actuation` (`src/main.rs`), completamente
independiente de la autorización por sesión del plano de control. Sin él:

- `authorize_actuation` devuelve siempre `ACTUATION_DISABLED` (`src/server.rs`, función
  `control`), para cualquier sesión, cualquier número de veces.
- `capabilities.actuationSupported` es `false` de todas formas (no hay backend físico en
  esta entrega), y `actuationAuthorized` solo puede ser `true` si, además del flag,
  `authorize_actuation` tuvo éxito — lo cual es imposible sin el flag.
- El servicio es, de cara a cualquier cliente IPC, indistinguible de un Vision-only sin
  modificar.

**Verificado contra el cliente real, no solo contra fixtures Rust.**
`tests/node_compatibility.rs` lanza el binario compilado de esta misma rama (sin
`--enable-actuation`) y lo conecta con el `src/ultra-ipc.js` **real** de un checkout de
AIVOR CLI (localizado vía `AIVOR_CLI_PATH` o el layout de hermano `../AIVOR_CLI` que usa
este ecosistema localmente; si ninguno existe, el test se salta — nunca falla un checkout
que no tenga el repositorio hermano). El test confirma que `connectUltra(...).authorized()`
resuelve sin lanzar — exactamente la comprobación citada arriba, ejercitada de verdad, no
simulada. Esto se ejecutó en este mismo PR contra un checkout real de AIVOR CLI y pasó.

### 2. Autorización concedida ≠ capacidad operativa disponible

Distinción normativa (ver `IPC-v1.md`): `actuationAuthorized: true` significa
exclusivamente que esa sesión tiene el permiso — nunca que una acción física vaya a
ejecutarse. La única señal de que existe un backend capaz de actuar es
`actuationSupported`, que permanece `false` en toda circunstancia de Drive 1.1a. Esto es
deliberado y se mantiene como principio para toda la serie: un cliente nunca debe leer
`actuationAuthorized: true` como «puedo actuar ya» — siempre debe comprobar también
`actuationSupported`.

### 3. Independencia real de los dos tickets (no solo de nombre)

`src/state.rs`, `Session` gana `act_grant: Option<Ticket>` junto al `grant` de captura ya
existente, con su **propio** contador de generación (`act_grant_serial`, independiente de
`grant_serial`). `set_act_grant`/`act_ticket` son el espejo exacto de `set_grant`/`ticket`,
deliberadamente duplicados en vez de parametrizados sobre un campo común — un helper
compartido tentaría a acoplar ambas generaciones en el futuro, que es precisamente lo que
este modelo de permisos no puede permitirse. A diferencia de `set_grant`, revocar
actuación nunca limpia `frames` (son un recurso exclusivo de captura; Drive 1.1a no tiene
ningún recurso propio de actuación que liberar todavía — eso llega en 1.1b con el
seguimiento de teclas/botones retenidos, por sesión).

Probado exhaustivamente en ambos lados (`src/state.rs` y `src/server.rs`, sobre el wire
real): autorizar/revocar captura nunca toca actuación y viceversa, en ambos órdenes;
idempotencia de ambas operaciones nuevas; alcance exclusivo a sesiones `Observer` (una
sesión `Control` nunca puede tener su propio grant, igual que ya regía para captura);
aislamiento entre dos sesiones observadoras distintas (revocar la actuación de una sesión
inexistente/ajena nunca afecta a otra).

### 4. Validación del rol Control sin cambios de comportamiento

`authorize_actuation`/`revoke_actuation` pasan por el mismo guard `role != Role::Control
=> UNAUTHORIZED` que ya protegía `authorize`/`revoke` — ninguna sesión observadora puede
invocar el plano de control, confirmado explícitamente por test
(`actuation_control_ops_still_require_the_control_role`).

## Validación

- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`: limpio.
- `cargo test --locked`: 12 tests unitarios (`state.rs` + `fixture.rs`) + 5 tests de
  integración existentes de Vision 1-3 (`tests/ipc.rs`, sin tocar sus aserciones) + 1 test
  de compatibilidad cruzada con el cliente Node real (`tests/node_compatibility.rs`) — 18
  en total, todos en verde.
- Regresión intencional verificada: se forzó temporalmente `actuationSupported: true` en
  la respuesta de `capabilities` y se confirmó que `tests/node_compatibility.rs` lo
  detecta y falla con el mismo error que lanzaría el cliente real
  (`Error: Invalid Ultra capabilities`, en `ultra-ipc.js:179`) — confirma que el test
  prueba lo que dice probar, no solo que pasa por casualidad.
- Comparación completa contra `main` (`origin/main`, commit `7f71c95`): mismo número de
  tests de Vision 1-3, cero regresión.

### Refuerzos de la revisión (antes de mergear)

1. **Limpieza garantizada de `tests/node_compatibility.rs` ante panic, timeout o error de
   arranque.** El cuerpo del test dejaba la terminación del proceso hijo y el borrado del
   directorio temporal al final de una ejecución lineal con éxito — un panic en cualquier
   aserción intermedia, o un timeout esperando el socket, se saltaba esa limpieza por
   completo. Corregido con un guard RAII (`ServiceGuard`, `impl Drop`) construido en el
   mismo instante en que el proceso hijo existe: `Drop::drop` mata y recoge el proceso y
   borra el directorio del socket incondicionalmente, incluso durante un *unwind* de panic
   (la crate usa la estrategia de panic por defecto, no `panic = "abort"`). Verificado
   insertando temporalmente un `panic!()` justo después de `wait_for_socket()` y
   confirmando que no queda ni directorio en `/tmp` ni proceso `aivor-vision` huérfano tras
   la ejecución — luego revertido.
2. **Regresión real GTK/X11/AT-SPI de Vision 3 ejecutada en Xvfb contra el binario de esta
   rama.** `tests/xvfb_e2e.py --large` (mismo invocado que documenta `VISION-3.md`): las 5
   comprobaciones de escena (`live`/`absent`/`stalled`/`broken`/downscale 2000×900) pasan
   sin tocar sus aserciones. Además, se añadió una comprobación nueva y específica de esta
   entrega — `node_ultra_ipc_compat_check()` en `tests/xvfb_e2e.py`, invocada cuando se pasa
   `--cli`: arranca el binario real con el backend **X11** (una ventana GTK real en Xvfb,
   no el fixture) sin `--enable-actuation`, y ejecuta la misma comprobación de
   `tests/node_compatibility.rs` (el `ultra-ipc.js` real, `connectUltra(socket, 'x11')`,
   `.authorized()` debe resolver sin lanzar) contra ese backend — confirmando que el
   interruptor de modo Drive es igual de invisible para el cliente real observando una
   ventana genuina que observando el fixture. Ejecutado con `--cli` apuntando a un
   checkout real de AIVOR CLI en este mismo PR: las 24 pruebas de
   `test/ultra-vision.test.js` (AIVOR CLI, suite completa de Vision 2/3, sin modificar)
   también pasaron contra el binario de esta rama, además de la nueva comprobación de
   compatibilidad.
3. **Prueba reforzada de que revocar y reautorizar actuación invalida la generación
   anterior.** La prueba de independencia original revocaba actuación una vez y se
   detenía, sin probar que una reautorización posterior fuera una generación genuinamente
   nueva. Añadida `revoking_and_reauthorizing_actuation_mints_a_new_ticket_that_invalidates_the_previous_generation`
   (`state.rs`) — equivalente, para el plano de actuación, de la prueba ya existente para
   captura (`close_and_revoke_drop_ownership_of_all_frames`): confirma que revocar limpia
   el ticket por completo (no lo deja "caducado pero presente"), que reautorizar produce
   un valor distinto en cada uno de tres ciclos consecutivos, y que ningún ticket antiguo
   vuelve a leerse como vigente. Reforzada también la prueba de nivel de wire
   (`actuation_grant_is_independent_of_capture_grant_over_the_wire`, `server.rs`) con un
   ciclo adicional de revocar→reautorizar sobre la conexión real, confirmando que el plano
   de actuación nunca queda bloqueado permanentemente por su propio historial.

## Drive 1.1b — backend XTest de clic y movimiento

### Garantía central: inalcanzable por IPC hasta Drive 1.1c

El backend está **completo y probado**, pero `server.rs` refuta `act_move`/`act_click`/
`act_release_all` incondicionalmente con `ACTUATION_UNSUPPORTED` en cualquier build real.
El gate es una única función, `Service::actuation_physically_available()`, que en todo
build que no sea `cfg(test)` devuelve `false` sin ninguna condición — ni el flag
`--enable-actuation`, ni un ticket de actuación concedido, ni ninguna combinación de
ambos puede hacer que devuelva `true`. `capabilities.actuationSupported` lee exactamente
de esa misma función, nunca de un valor independiente que pudiera desincronizarse.

El único mecanismo que permite a la suite de pruebas de este propio PR ejercitar el
camino de IPC real es un campo `#[cfg(test)]` (`force_actuation_reachable`) que no existe
en absoluto fuera de `cargo test` — no es una bandera de configuración, un argumento de
arranque, ni nada alcanzable desde un binario compilado normalmente.

### Arquitectura

- `Cargo.toml`: feature `xtest` de `x11rb` habilitada (sin dependencias nuevas — el mismo
  crate que ya provee `composite`/`damage`/`randr`).
- `capture/mod.rs`: `ActuationTarget` (ancla de coordenadas + tamaño de frame + punto
  solicitado), `Button`, y `ActuationFailure { code, physical_effect }` — ver más abajo.
  `Snapshot` gana `window_rect: Option<[i32;4]>` (la geometría real en coordenadas de
  root en el momento exacto de la captura; `None` para el backend `fixture`).
- `capture/x11.rs`: los métodos `act_move`/`act_click`/`release_all` viven en el mismo
  `impl X11` que ya posee la conexión y la ventana vinculada — no se creó un módulo
  `input/` separado como sugería el borrador original del plan; mantener todo en una sola
  conexión X11 evita problemas de ownership sin ganar nada a cambio, dado que solo existe
  una ventana vinculada por proceso. Se documenta aquí como una desviación menor,
  puramente de organización de ficheros, del diseño original.
- `state.rs`: `Frame` gana `anchor: Option<[i32;4]>` (mismo propósito que
  `Snapshot.window_rect`, persistido junto al frame); nueva tabla de deduplicación por
  sesión (`action_lookup`/`begin_action`/`finish_action`, tipos `ActionStatus`/
  `ActionLookup`).
- `server.rs`: `actuate()` es el único punto de entrada físico — spawean un hilo
  (`vision-actuate`, mismo patrón que `observe()`'s `vision-capture`), serializado con la
  captura a través del mismo `Arc<Mutex<Backend>>`.

### Transformación de coordenadas y revalidación (`X11::resolve_target`)

`x`/`y` llegan en el espacio de píxeles del frame (igual que `inspect`). Se transforman a
coordenadas de root reutilizando el `anchor_rect` guardado junto al frame en el momento
de la captura, y **antes de enviar cualquier evento físico** se revalida:

1. **Identidad** (`X11::current()`, ya existente desde Vision 3 — PID + hora de arranque).
2. **Geometría, tolerancia cero** contra el `anchor_rect` — cualquier diferencia de
   posición o tamaño, por mínima que sea, es `TARGET_CHANGED`.
3. **Ventana receptora efectiva**: no basta con que la ventana vinculada exista con la
   geometría correcta — hay que probar que ES la ventana que de verdad recibiría el
   evento en ese punto exacto, ahora mismo.
   Se resuelve en dos pasos, corregidos tras revisión (la versión original de 1.1b solo
   miraba los hijos directos del root y comprobaba la dirección equivocada):
   - `topmost_at` desciende RECURSIVAMENTE por la jerarquía completa: en cada nivel,
     recorre `QueryTree` de arriba hacia abajo (orden de stacking, el *último* hijo
     listado es el más alto), encuentra el primer hijo mapeado cuyo rectángulo —
     ensanchado por su propio `border_width` — cubre el punto, y desciende dentro de ESE
     hijo para repetir la búsqueda en coordenadas relativas, hasta encontrar al
     descendiente más interno que realmente cubre el punto. Un fallo de consulta en
     cualquier nivel se propaga como `TARGET_UNVERIFIABLE` — nunca se trata como "no hay
     nada ahí" (lo cual dejaría pasar un clic que debería haberse bloqueado por una
     ventana no verificable).
   - `is_window_or_descendant(candidate, root)` camina hacia ARRIBA desde el candidato que
     `topmost_at` encontró (el receptor real) vía `QueryTree.parent`, preguntando si
     llega a nuestra ventana vinculada antes que al root. Esta es la dirección correcta:
     la versión previa caminaba desde la ventana vinculada hacia arriba, lo cual podía
     aceptar erróneamente un ANCESTRO de nuestra ventana como "receptor" incluso cuando un
     HERMANO no relacionado dentro del mismo padre era en realidad el que estaba delante
     en ese punto.
   Esto nunca mueve el puntero real para comprobarlo — es puramente geométrico. Una
   ventana distinta cubriendo el punto (el escenario de oclusión) da `TARGET_OCCLUDED`,
   sin enviar ningún evento. Probado con configuraciones que no son una única ventana GTK
   directamente bajo el root (ver Validación).
4. **Para `act_click`, la revalidación 2–3 se repite DESPUÉS de enviar el `Motion`** —
   pasar el puntero por encima de un elemento puede por sí mismo cambiar la interfaz
   (tooltips, menús). El `ButtonPress`/`ButtonRelease` solo se envían si esa segunda
   comprobación también pasa.

**Limitación residual, documentada, no "resuelta":** entre cualquiera de estas
comprobaciones y el envío real del evento XTest existe una ventana de tiempo que X11 no
permite cerrar atómicamente sin bloquear el servidor X completo — lo cual este backend no
hace. `resolve_target` minimiza esa ventana (revalida lo más tarde posible, justo antes de
cada envío) pero no la elimina. No se promete ninguna garantía de entrega atómica: un
*grab* activo de otro cliente (puntero o teclado), un cambio de jerarquía concurrente, o
una carrera entre la resolución del receptor y el envío del evento XTest son limitaciones
de X11 mismo, no de este código, y no pueden detectarse de forma fiable desde el lado
observador. Se documentan honestamente como riesgo residual, nunca como "resuelto".

### Seguimiento de botones y liberación (`held`, `release_all`)

Corregido tras revisión: la versión original marcaba `held` solo DESPUÉS de confirmar el
`ButtonPress`, y lo limpiaba INCONDICIONALMENTE tras intentar el `ButtonRelease` — ambos
puntos podían dejar un botón físicamente retenido sin que el estado interno lo reflejara.

`X11` mantiene `held: Option<(Held, String)>`, donde `Held` es un tri-estado:

```rust
enum Held { Confirmed(u8), Uncertain(u8) }
```

y el `String` es el id de sesión propietaria (ver más abajo). `act_click` marca
`Uncertain(code)` **antes** de enviar el `ButtonPress` — en el instante en que se llama a
`send_event` ya no se sabe con certeza que el servidor no lo recibió, incluso si la propia
llamada devuelve un error — y solo lo sube a `Confirmed(code)` tras un `send_event` que
confirma el *round-trip* (`.check()`). Si el `ButtonRelease` posterior falla, `held` **no**
se limpia a `None`: permanece como estaba (nunca se "declara limpio" un actuador cuya
liberación no pudo confirmarse), y ese estado retenido bloquea cualquier acción nueva
(`BUSY`) hasta resolverse. Antes de presionar, además, se consulta `QueryPointer` (campo
`mask`) para comprobar que ningún botón real ya está físicamente abajo — si lo está, se
rechaza con `HELD_INPUT` sin enviar nada, evitando interferir con una entrada física del
usuario real.

`release_all(owner)` usa el `root` cacheado en `connect()` (no una consulta de geometría en
vivo), para seguir funcionando cuando la ventana ya esté a medio destruir. Solo libera lo
retenido por el `owner` que lo causó (ver propiedad de sesión, abajo); si no hay nada
retenido, o lo retenido pertenece a otra sesión, es un no-op que devuelve `true`. Si
intenta liberar lo suyo y el `send_event` de liberación falla, deja `held` en
`Uncertain(code)` (nunca `None`) y devuelve `false`.

Verificado contra el servidor X real, no solo por inspección de código:
`release_all_actually_releases_a_physically_pressed_button` presiona un botón real,
consulta `QueryPointer` para confirmar que el servidor X lo reporta como presionado,
llama a `release_all(owner)`, y vuelve a consultar para confirmar que ya no lo está.
`release_all_does_not_touch_a_button_held_by_a_different_session` prueba que una sesión
distinta a la propietaria no puede liberar (ni alterar) ese estado.

### Propiedad de sesión (`act_release_all`)

`act_release_all` ahora exige `sessionId` y solo puede liberar lo que esa MISMA sesión
causó que quedara retenido — nunca el estado global del backend, y nunca el de otra
sesión, incluso si su propio permiso de actuación ha sido revocado (revocar actuación no
despoja a una sesión de la propiedad de lo que ya había presionado). La futura parada de
emergencia global (Drive 1.1c) usará un mecanismo deliberadamente distinto, sin
`sessionId`, que sí afecta a todas las sesiones a la vez — no una llamada a
`act_release_all` con un id nulo.

### Clasificación Rejected vs. Uncertain (`ActuationFailure`)

```rust
pub struct ActuationFailure { pub code: &'static str, pub physical_effect: bool }
```

Regla única: todo lo que ocurre **antes** del primer `send_event` se convierte, vía
`From<&'static str>`, en `physical_effect: false` (Rejected — seguro reintentar con un
`clientActionId` nuevo). Todo lo que ocurre **en o después** de esa primera llamada —
incluido el propio `send_event` fallando, cuyo éxito real queda sin confirmar, nunca
probado como "no ocurrió" — se marca explícitamente `true` (Uncertain). Esta es una regla
deliberadamente simple y conservadora: no se intenta distinguir con más granularidad
cuál de los posibles eventos posteriores falló, porque hacerlo con precisión perfecta no
es posible sin una garantía atómica que X11 no ofrece — ante la duda, se clasifica como
Uncertain, nunca como seguro.

### Deduplicación (`state.rs`)

Corregido tras revisión: la versión original indexaba cada entrada por el `Ticket` de
actuación bajo el que se registró, y una búsqueda cuyo ticket ya no coincidía con el
vigente trataba la entrada como invisible — `Fresh` — permitiendo que, tras revocar y
reautorizar, una solicitud antigua reenviada con el mismo `clientActionId` se ejecutara de
nuevo como si fuera genuinamente nueva. Esto contradecía directamente "no permitir que
solicitudes antiguas reenviadas recuperen capacidad de actuación bajo una nueva
generación".

El diseño corregido: un `clientActionId`, una vez usado por una sesión, queda **reclamado
permanentemente** durante toda la vida de esa sesión — `ActionRecord` ya no almacena
ningún `Ticket`, y `action_lookup`/`begin_action`/`finish_action` ya no reciben uno como
parámetro. Cualquier entrada existente (de cualquier generación pasada) se resuelve
siempre vía `Known`/`Conflict`/`InFlight`; nunca vuelve a ser `Fresh`. `Succeeded`/
`Uncertain`/`Rejected` se devuelven siempre desde caché, sin re-ejecutar — `Uncertain` nunca
se reintenta automáticamente, por nadie, ni siquiera tras revocar y reautorizar, ni tras
expirar cualquier límite de memoria (al llenarse la tabla de una sesión, se rechazan IDs
nuevos con `LIMIT_EXCEEDED`; nunca se desaloja una entrada existente para hacer sitio). Un
id genuinamente nunca visto sigue funcionando con normalidad tras reautorizar — el arreglo
no deja la tabla entera "atascada", solo impide el reenvío de ids ya usados.

### Cancelación cooperativa real y resultado incierto (`actuate()`)

Un hilo de trabajo (`vision-actuate`) ejecuta la acción; el hilo despachador espera con
`recv_timeout`. Si el despachador agota su plazo, **no se limita a dejar de esperar**:
marca explícitamente un `AtomicBool` compartido (`cancel_requested`) antes de responder al
cliente. El cierre que se ejecuta dentro del hilo de trabajo comprueba, antes de cada
evento físico individual, **cinco** condiciones: ese `AtomicBool`; su **propio** deadline
independiente (`Instant::now() >= deadline`, no solo la señal de cancelación — el worker
nunca confía exclusivamente en que alguien más le avise); que el ticket de actuación siga
siendo el mismo con el que empezó; que el socket del cliente siga conectado (`peer_open`);
y, cuando la acción está anclada a un frame concreto (`anchor_frame_id`), que ese frame
siga existiendo — revocar, expirar o liberar la referencia visual de origen nunca debe
permitir que un evento mutante siga enviándose sobre ella. Cualquiera que falle detiene el
hilo en el acto, sin enviar el siguiente evento.

Corregido tras revisión: ante un timeout del despachador, el error devuelto al cliente es
el propio `ACTION_UNCERTAIN` (no reintentable) desde la primera respuesta — nunca
`TIMEOUT`, que está definido como reintentable para observaciones y sería semánticamente
incorrecto para una actuación cuyo efecto físico es desconocido. Probado de extremo a
extremo (`a_dispatcher_timeout_marks_the_action_uncertain_and_actually_stops_the_worker`):
se fuerza un timeout real, se confirma que el despachador responde `ACTION_UNCERTAIN`
antes de que el worker termine, y que el worker efectivamente nota la señal y se detiene
por sí mismo poco después — no simplemente que el canal se abandona. La acción queda
registrada como `Uncertain`, nunca como "cancelada con éxito".

Si el arranque del hilo o la clonación del socket fallan DESPUÉS de haber registrado una
entrada `Pending` en la tabla de deduplicación, `actuate()` la finaliza explícitamente como
`Rejected`/`INTERNAL` antes de devolver el error — una entrada `Pending` nunca queda
atascada para siempre por un fallo de arranque.

### Validación

- **Hito principal, backend real, sin IPC**: `real_click_on_a_gtk_button_actually_toggles_its_application_state`
  (`capture/x11.rs`, bajo Xvfb) — clic real sobre un botón GTK (`tests/x11_click_fixture.py`,
  ventana nueva con un botón que cambia de estado y emite una línea JSON por clic),
  verificado por el propio cambio de estado de la aplicación, no solo por que XTest
  aceptó la petición.
- **Coordenadas y escalado**: `coordinates_still_land_correctly_when_the_frame_was_downscaled`
  — ventana de 2200×1300 (fuerza el mismo divisor de reescalado entero que ya usa
  `capture()`), clic real a través de esa transformación.
- **Ventanas ocluidas**: `an_occluding_window_refuses_the_click_before_sending_any_physical_event`
  — segunda ventana real cubriendo el punto, `TARGET_OCCLUDED`, verificado por código que
  ningún evento se envía antes de esa comprobación.
- **Cambios de geometría**: `a_geometry_change_since_capture_refuses_the_click` — se mueve
  la ventana real tras la captura, `TARGET_CHANGED`.
- **Liberación de botones**: `release_all_actually_releases_a_physically_pressed_button` —
  verificado contra el servidor X real vía `QueryPointer`;
  `release_all_does_not_touch_a_button_held_by_a_different_session` — una segunda sesión
  no puede liberar (ni alterar) el estado retenido por otra.
- **Fallos parciales de press/release, deterministas contra el servidor X real**:
  `a_press_send_failure_leaves_the_actuator_uncertain_and_blocks_new_actions` y
  `a_release_send_failure_after_a_confirmed_press_leaves_the_actuator_uncertain` —
  usan un seam de pruebas (`X11::force_send_failure_in`) que falla un evento ESPECÍFICO
  de la secuencia (sin tocar el servidor en ese envío concreto) mientras los demás
  eventos de la misma secuencia siguen siendo reales; ambas verifican que `held` queda en
  `Uncertain` (nunca `None`, nunca `Confirmed` tras un release fallido) y que una nueva
  acción (`act_click` o `act_move`) es rechazada con `BUSY` mientras esa retención sigue
  sin resolverse.
- **Entrada física ajena**: `act_move_refuses_a_foreign_button_held_by_real_input` —
  simula un botón real (vía `xtest_fake_input` directo, fuera de la contabilidad propia
  de `X11`) y confirma que `act_move` lo detecta y rehúsa con `HELD_INPUT` sin enviar
  nada.
- **Liberación al desconectar una sesión**: en `server.rs`,
  `release_actuator_on_disconnect_releases_a_button_a_departing_session_left_retained`
  (deja un botón retenido vía el mismo seam de fallo forzado, simula la desconexión
  llamando directamente a `release_actuator_on_disconnect`, confirma vía
  `X11::is_held_by` —introspección solo de pruebas— que quedó liberado) y
  `release_actuator_on_disconnect_waits_out_a_worker_still_holding_the_backend_lock`
  (mantiene el lock del backend ocupado en otro hilo durante un intervalo acotado,
  confirma que la limpieza espera en vez de rendirse al primer intento).
- **Permisos revocados, generaciones, dedup, timeout, ausencia de acceso público**:
  suite completa en `server.rs` (`act_ops_refuse_physical_availability_by_default...`,
  `act_move_requires_an_active_actuation_ticket`, `revoking_actuation_blocks_further_actions_immediately`,
  `dedup_prevents_re_execution_within_a_generation_and_rejects_replay_after_reauthorization`,
  `a_dispatcher_timeout_marks_the_action_uncertain_and_actually_stops_the_worker`,
  `a_rejected_action_before_any_physical_event_preserves_its_exact_error_code_on_replay`,
  `an_uncertain_action_is_reported_consistently_and_is_never_silently_replayed`,
  `reusing_a_client_action_id_with_different_parameters_is_a_conflict`,
  `an_expired_or_unknown_frame_is_refused_before_any_actuation_is_attempted`,
  `a_frame_with_no_coordinate_anchor_refuses_actuation`,
  `act_release_all_requires_physical_availability_but_never_a_ticket`) — todas llaman
  directamente a las funciones de dispatch reales (`act_move`/`act_click`/
  `act_release_all`/`actuate`), nunca a una simulación paralela; más, en `state.rs`,
  `a_client_action_id_is_claimed_permanently_for_a_session_never_replayable_across_generations`
  y `a_genuinely_new_client_action_id_still_works_after_reauthorization`, que prueban
  directamente la corrección del punto 1 de la revisión a nivel de tabla de
  deduplicación.
- **Referencias visuales caducadas**: reutiliza exactamente el mismo mecanismo de TTL y
  `state::frame()` que ya usan `observe`/`inspect` desde Vision 1 (sin código nuevo que
  probar por separado) — `FRAME_UNAVAILABLE` para un `frameId` desconocido ya cubierto
  explícitamente (`an_expired_or_unknown_frame_is_refused_before_any_actuation_is_attempted`).
  El propio worker de `actuate()` también revalida, antes de cada evento mutante, que el
  frame de origen sigue existiendo (ver cancelación cooperativa, arriba).
- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`: limpio.
- `cargo test --locked`: 40 tests unitarios + 5 de integración Vision 1-3 (sin modificar)
  + 1 de compatibilidad Node — 46 en total.
- **Regresión completa de Vision bajo Xvfb**, incluido el cliente real de AIVOR CLI:
  `tests/xvfb_e2e.py --large --cli <checkout>` — las 5 escenas de Vision 3
  (`live`/`absent`/`stalled`/`broken`/downscale grande) más las 24 pruebas reales de
  `test/ultra-vision.test.js` (AIVOR CLI, Vision 2/3, sin modificar) pasan contra el
  binario de esta rama.
- Comparación completa contra `main` (`origin/main` — Drive 1.1a ya mergeado): cero
  cambios en AIVOR CLI, cero regresión en Vision 1-3.

## Correcciones aplicadas tras la revisión del PR #3 (antes de mergear)

Cinco hallazgos de la revisión, todos corregidos en esta misma entrega, sin ampliar el
alcance ni implementar Drive 1.1c/teclado:

1. **Deduplicación entre generaciones** — corregido (ver sección de Deduplicación, arriba):
   un `clientActionId` queda reclamado permanentemente por sesión, nunca vuelve a ser
   `Fresh` tras revocar/reautorizar.
2. **Seguimiento y liberación de botones** — corregido (ver sección de `held`/`release_all`,
   arriba): tri-estado `Held::{Uncertain,Confirmed}`, marcado antes de presionar, nunca
   limpiado sin confirmación de liberación, guardia de entrada física ajena (`HELD_INPUT`).
3. **Propiedad de la sesión** — corregido: `act_release_all`/`release_all` exigen
   `sessionId`/`owner`, una sesión nunca puede liberar recursos de otra.
4. **Seguridad del objetivo X11** — corregido: `topmost_at` recursivo con manejo de
   `border_width` y `TARGET_UNVERIFIABLE` en fallos de consulta;
   `is_window_or_descendant` reemplaza a `ancestor_chain` con la dirección correcta.
5. **Timeout, referencias y resultado incierto** — corregido: `ACTION_UNCERTAIN` no
   reintentable en vez de `TIMEOUT` desde la primera respuesta; el worker comprueba su
   propio deadline y la vigencia del frame de origen antes de cada evento; limpieza
   explícita de la entrada `Pending` si el arranque del hilo o la clonación del socket
   fallan.

## Segunda ronda de correcciones (ciclo de vida: movimiento, desconexión, generación, caché)

Cuatro hallazgos adicionales de una segunda revisión del mismo PR #3, todos corregidos en
esta misma entrega, sin ampliar el alcance ni implementar Drive 1.1c/teclado:

1. **`act_move` y arrastre involuntario** — `X11::act_move` ahora rechaza con `BUSY` si
   `held` ya tiene cualquier retención pendiente (Confirmed o Uncertain), por el mismo
   motivo que bloquea un segundo `act_click`: mover el puntero mientras un botón está
   físicamente abajo podría arrastrar lo que sea que ese botón tenga agarrado. Además,
   tanto `act_move` como `act_click` revalidan `foreign_input_held` (ver más abajo) justo
   antes de cada evento que podría interferir con entrada real — `act_click` lo hace DOS
   veces: antes del `Motion` inicial y de nuevo, por separado, inmediatamente antes del
   `ButtonPress`, ya que un usuario real pudo presionar algo en la ventana que medió entre
   ambos envíos. `foreign_input_held` (renombrada desde `foreign_button_held`) ahora cubre
   además los modificadores relevantes para la semántica de clic/arrastre (Shift, Control,
   Mod1-5 vía `QueryPointer`), deliberadamente sin incluir `Lock` (CapsLock es un estado de
   conmutación, no algo que un usuario esté "sosteniendo" en el sentido que esta guarda
   intenta cubrir).
2. **Liberación al desconectarse una sesión** — `session()` ya no se limita a llamar
   `State::close` al terminar: antes de eso, `release_actuator_on_disconnect` intenta,
   de forma best-effort pero **acotada** (reintenta adquiriendo el lock del backend hasta
   `wire::IO_TIMEOUT`, el mismo límite del que ya depende el propio deadline de cualquier
   worker de actuación — un worker bien comportado habrá soltado el lock mucho antes de
   que ese límite expire), liberar lo que esa sesión concreta dejó retenido. Nunca declara
   el actuador limpio sin una confirmación real de `release_all`, y nunca pierde la
   referencia al propietario: si el backend sigue inalcanzable al agotarse el plazo, el
   botón simplemente permanece retenido bajo el id de esa sesión — exactamente la misma
   garantía que `release_all` ya ofrece en cualquier otro punto de llamada. La futura
   parada de emergencia global (Drive 1.1c) seguirá siendo un mecanismo aparte, no una
   extensión de este camino de limpieza por sesión.
3. **Generación única de principio a fin** — antes, `act_move`/`act_click` leían el
   ticket de actuación vigente una vez (solo para decidir el orden de los errores:
   "no autorizado" antes que "fallo de fotograma") y `actuate()` volvía a leerlo de forma
   independiente al admitir la acción — dos lecturas separadas del mismo estado mutable,
   con una ventana entre ambas donde una revocación seguida de una reautorización podía
   colar una generación distinta de la que el admisor original vio. Ahora el ticket se
   captura una sola vez, en el punto de entrada, y viaja explícitamente hasta `actuate()`
   (parámetro `ticket` de `ActionRequest`), que revalida —bajo el mismo lock que la propia
   búsqueda de deduplicación— que sigue siendo el ticket vigente de la sesión; si no lo
   es, la solicitud se rechaza (`ACTUATION_NOT_AUTHORIZED`) en vez de adoptar en
   silencio la generación nueva.
4. **Caché de deduplicación bloqueada por validez de fotograma** — `act_move`/`act_click`
   consultaban primero el fotograma (`frame_anchor`, que exige una referencia vigente) y
   solo después comprobaban si el `clientActionId` ya tenía un resultado conocido — lo
   que significaba que repetir el id de una acción YA resuelta (éxito, rechazo o
   incierto) podía fallar con `FRAME_UNAVAILABLE` si el fotograma original había
   expirado o sido liberado, en vez de devolver el resultado ya registrado. Corregido:
   `peek_cached_action` consulta la tabla de deduplicación ANTES de tocar el fotograma;
   solo una acción genuinamente `Fresh` —que sí necesita construir un `ActuationTarget`
   nuevo— llega a requerir una referencia vigente.

### Timeout del despachador vs. deadline propio del worker (determinismo de pruebas)

Al escribir las pruebas deterministas de esta ronda se detectó que
`a_dispatcher_timeout_marks_the_action_uncertain_and_actually_stops_the_worker` era, en
sí misma, no determinista bajo carga: el despachador espera con `recv_timeout` hasta
`deadline`, y el propio worker comprueba ese MISMO `deadline` en su cierre `cancel` — dos
mecanismos independientes compitiendo por notar el mismo instante primero. Bajo
contención de hilos (varias docenas de tests Xvfb corriendo a la vez), el bucle de sondeo
del worker (cada 20&nbsp;ms) ocasionalmente notaba el `deadline` antes que el propio
`recv_timeout` del despachador, haciendo que `actuate()` devolviera el código específico
del cierre del worker (p. ej. `ACTION_CANCELLED`) en vez del `ACTION_UNCERTAIN` no
reintentable que un timeout del despachador debe garantizar siempre. Corregido en
`actuate()`: un resultado que llega por el canal exactamente cuando ya estamos en o más
allá de `deadline` se trata igual que una expiración genuina de `recv_timeout` — ambos
casos colapsan al mismo `ACTION_UNCERTAIN` no reintentable, eliminando la ambigüedad
sin tocar el resto del diseño de cancelación cooperativa.

## Drive 1.1c — parada de emergencia y habilitación segura del backend

Cierra, con código real y pruebas, los dos puntos que 1.1a/1.1b dejaron deliberadamente
congelados (ver más abajo) — y es la primera entrega en la que `act_click`/`act_move`
pueden llegar a ser alcanzables de verdad por el IPC público, nunca por defecto.

### Componentes y su relación

```
┌─────────────────────┐      lock-free       ┌──────────────────────────┐
│  EmergencyMonitor     │ ──── AtomicU64 ────▶│  EmergencyState           │
│  (hilo propio,        │      (packed:        │  packed (generación+stop)│
│  conexión X11 propia, │       generación+     │  monitor_healthy         │
│  XInput2 raw events)  │       bit de parada)  │  admitted (contador)     │
└─────────┬─────────────┘                       └──────────────────────────┘
          │ al disparar: trigger_stop() +                  │   ▲
          │ hilo de limpieza independiente,                │   │ lectura sin lock
          │ nunca bloqueante                                ▼   │
┌─────────────────────┐                          ┌──────────────────────┐
│ Backend::X11         │◀──── Mutex<Backend> ────│ actuate()'s worker     │
│ emergency_release     │     (mismo lock que      │ cancel() closure       │
│ (ignora propietario) │      ya serializa         │ (gana un término más:  │
└─────────┬─────────────┘     captura+actuación)   │ emergency.is_stopped())│
          │                                         └──────────────────────┘
          ▼
┌─────────────────────┐
│ State                │  revoke_all_act_grants — usado SOLO por un rearme
│ (por sesión, sin      │  confirmado, antes de volver a publicar disponibilidad
│  cambios de mecanismo)│
└─────────────────────┘
```

Dos primitivas lock-free en `EmergencyState` (`src/emergency.rs`), consultables desde
cualquier hilo sin bloquear nunca entre sí — satisface literalmente "la parada debe
funcionar aunque el actuador, AIVOR CLI o el cliente IPC estén bloqueados":

- **`packed: AtomicU64`** — empaqueta `(generación, bit de parada)` en un único entero,
  actualizado por compare-exchange. Una parada nueva (`trigger_stop`) siempre incrementa
  la generación y fija el bit, sin ninguna precondición que pueda hacerla fallar. Un
  rearme (`try_clear`) solo tiene éxito si la generación sigue siendo EXACTAMENTE la que
  observó al empezar — cualquier parada nueva (o un rearme concurrente ya completado)
  invalida el intento, nunca al revés. Esto es lo que garantiza, sin ningún mutex, que
  **"una parada nueva siempre debe prevalecer sobre cualquier rearme anterior"**.
- **`monitor_healthy: AtomicBool`** — arranca en `false` y solo se publica `true` una vez
  que el hilo del monitor ha completado de verdad sus propias comprobaciones de arranque
  (conexión, negociación de versión XInput2, selección de eventos, descubrimiento del
  keycode de Escape). Cualquier fallo posterior la vuelve a poner `false` de forma
  **permanente** — no hay reinicio automático del monitor en esta entrega; recuperarse
  exige reiniciar el proceso.
- **`admitted: AtomicU64`** — contador explícito de solicitudes de actuación admitidas en
  la tabla de deduplicación pero aún no resueltas, con una guarda RAII
  (`AdmissionGuard`) que lo decrementa al soltarse. Cubre la VENTANA COMPLETA desde la
  admisión hasta que el hilo worker termina — no solo hasta que `actuate()` devuelve (el
  camino de timeout del despachador devuelve antes de que el worker termine de verdad).
  Esto es deliberado: **adquirir el `Mutex<Backend>` nunca demuestra por sí solo que no
  hay ninguna solicitud admitida pendiente de ejecución** — existe una ventana real entre
  "admitida" y "el worker ha arrancado y tomado el lock" en la que el lock está
  simplemente libre, pero la solicitud sigue muy pendiente.

### Máquina de estados

| Estado | Condición | `actuationSupported` | `clear_emergency_stop` |
|---|---|---|---|
| **Idle** | `!is_stopped() && monitor_healthy()` | depende del resto de condiciones (flag de arranque + backend X11) | N/A |
| **Stopped** | `is_stopped() == true` | `false` siempre | Falla con `RECOVERY_PENDING` mientras `admitted_count() != 0` o el backend no confirme estar libre; si tiene éxito, vuelve a **Idle** |
| **MonitorDown** | `monitor_healthy() == false` (coexiste siempre con Stopped — `mark_monitor_unhealthy_and_stop` fija ambos a la vez) | `false` siempre | Falla siempre con `EMERGENCY_MONITOR_UNAVAILABLE` — requiere reiniciar el proceso |

Transiciones:

- **Idle → Stopped**: doble Escape físico detectado por el monitor, o el propio monitor
  detecta su conexión caída (en ese caso entra también en `MonitorDown` a la vez, vía
  `mark_monitor_unhealthy_and_stop`).
- **Stopped → Idle (rearme)**: únicamente vía el control op `clear_emergency_stop`
  (sin `sessionId`, global). Todo bajo el mismo patrón de reintento acotado
  (`wire::IO_TIMEOUT`) ya usado por la limpieza de 1.1b:
  1. `monitor_healthy()` debe ser `true`.
  2. `admitted_count()` debe leer `0`.
  3. Se adquiere el `Mutex<Backend>` y se llama `emergency_release()` (ignora
     propietario); debe confirmar `held == None`.
  4. Solo entonces: `State::revoke_all_act_grants()` — **antes** de la operación 5 — y
     después el `try_clear(generación_observada)`. Si éste falla (una parada nueva lo
     adelantó), se devuelve `RECOVERY_PENDING`; las autorizaciones ya revocadas no suponen
     ningún problema (una sesión simplemente vuelve a pedir autorización).
- No existe ninguna transición automática de vuelta a Idle.

### Independencia del monitor (hilo propio, nunca bloqueante)

El monitor abre su **propia** conexión X11 (nunca comparte la del backend de
captura/actuación) y corre en un hilo dedicado. Al detectar el gesto o un fallo fatal,
hace solo dos cosas, ambas lock-free o no bloqueantes: `trigger_stop()` y lanzar un hilo
de limpieza **independiente y de usar-y-tirar** (`spawn_emergency_cleanup`) que intenta
`emergency_release()` de forma acotada — nunca inline, nunca esperado por el monitor.
Esto es lo que permite que el monitor siga observando el SIGUIENTE gesto aunque la
limpieza tarde o un worker esté colgado.

### Detección física vs. sintética (XInput2)

Suscripción a `XI_RawKeyPress` sobre el root window para `XIAllDevices` (los eventos
*raw* solo se entregan así, nunca por dispositivo específico). Para cada pulsación de
Escape candidata:

- **Autorrepetición**: se usa el bit `KEY_REPEAT` que el propio servidor X incluye en el
  evento — una pulsación mantenida nunca cuenta como una segunda pulsación deliberada, sin
  necesidad de rastrear nuestras propias liberaciones de tecla.
- **Clasificación de dispositivo**: `XIQueryDevice(sourceid)` se consulta **en el
  momento**, nunca desde una caché tomada al arrancar — así ni un `deviceid` reciclado
  tras un hotplug ni un dispositivo que aparece más tarde en la sesión pueden
  clasificarse mal. Se considera sintético (excluido) solo si el nombre del dispositivo
  contiene la subcadena `"XTEST"` — convención estable de X.Org (mismo mecanismo que la
  auditoría de Freefall ya documentó). **Fail-open**: cualquier fallo al verificar
  (consulta fallida, dispositivo desaparecido) se trata como físico — una parada de más
  es siempre la dirección seguridad-primero; ignorar en silencio una emergencia real por
  un fallo transitorio de consulta no lo es.
- La lógica del gesto en sí (ventana de tiempo, ignorar repeticiones/sintéticos) vive en
  `EscapeGestureDetector`, una estructura pura sin ninguna dependencia de X11 — ver
  Validación.

**Límite honesto, no resoluble en este diseño**: la exclusión se basa en la identidad del
dispositivo a nivel de XInput2. Un proceso local con privilegios suficientes que inyecte
eventos por debajo de X11 (p. ej. un dispositivo `uinput` a nivel de kernel) sería
indistinguible de una pulsación física real para cualquier monitor que opere por encima
del servidor X — límite del modelo de confianza de X11 mismo, no un defecto de esta
implementación.

### Limpieza de dispositivos durante la parada/recuperación

`X11::emergency_release` es el gemelo de `release_all` sin comprobación de propietario,
reservado exclusivamente a esta ruta (nunca expuesto por sesión vía IPC). Las operaciones
puramente defensivas (`act_release_all`, la limpieza al desconectar una sesión, y la
nueva limpieza disparada por `revoke_actuation` — ver más abajo) usan ahora una puerta
**más débil** (`Service::actuation_backend_present`, solo exige flag de arranque + backend
X11 real) en vez de la puerta completa (`actuation_physically_available`, que además
exige monitor sano y ausencia de parada) — de modo que una parada activa o una
recuperación pendiente nunca bloquean justo la operación cuyo propósito es hacer las
cosas más seguras, nunca actuar sobre algo nuevo.

**Novedad de 1.1c**: `revoke_actuation` ya no se limita a borrar el ticket de la sesión —
intenta además, de forma acotada y best-effort, liberar lo que esa sesión retenga en ese
mismo momento, sin esperar a que se desconecte. Invalidar la autorización inmediatamente
NUNCA se confunde con haber completado físicamente la liberación: ambas quedan
registradas y verificadas por separado (ver Validación).

### Habilitación del IPC

`Service::actuation_physically_available()` deja de estar fijada a `false`/solo-test:

```
actuation_enabled           (flag de arranque --enable-actuation, sin cambios)
  && backend_is_x11          (Backend::Fixture nunca es compatible)
  && emergency.monitor_healthy()
  && !emergency.is_stopped()
```

`require_actuation_ready` comprueba `is_stopped()` ANTES que esta condición compuesta,
específicamente para poder devolver el código más preciso (`EMERGENCY_STOPPED`, no
`ACTUATION_UNSUPPORTED`) cuando la parada es la causa — permite a un cliente real
distinguir "temporalmente parado, puede recuperarse" de "nunca disponible en este build".
`capabilities` gana `emergencyStopped: bool` (global, no por sesión). Con el flag de
arranque ausente (el único caso que existe hoy en producción sin cambios de operador),
nada de esto es observable: `actuationSupported` sigue siendo `false` siempre —
compatibilidad con el cliente real de AIVOR CLI verificada sin cambios
(`tests/node_compatibility.rs`).

`authorize_actuation` también se rehúsa con `EMERGENCY_STOPPED` mientras la parada esté
activa — conceder un ticket que quedaría sin efecto inmediatamente (y sería revocado de
nuevo en cualquier rearme posterior) solo invita a confusión.

### Nuevos códigos de error

| Código | `retryable` | Motivo |
|---|---|---|
| `EMERGENCY_STOPPED` | `true` | Actuación detenida por una parada de emergencia activa. |
| `RECOVERY_PENDING` | `true` | `clear_emergency_stop` rehusado: recuperación todavía en curso (solicitud admitida sin resolver, o dispositivo retenido sin confirmar liberación). |
| `EMERGENCY_MONITOR_UNAVAILABLE` | `false` | El monitor de este proceso no está operativo; ningún reintento de `clear_emergency_stop` tendrá éxito sin reiniciar el servicio. |

### Validación

- **Lógica pura del gesto, sin servidor X** (`emergency::tests::gesture_detector`):
  doble pulsación real dentro de la ventana dispara; una sola pulsación nunca dispara;
  fuera de ventana no dispara pero la segunda pulsación reinicia la cuenta; una ráfaga de
  autorrepetición es invisible y nunca sustituye a una segunda pulsación deliberada; una
  pulsación sintética (no física) también es invisible, sola o entre dos pulsaciones
  reales.
- **Primitivas de `EmergencyState`** (`emergency::tests::emergency_state`): arranca
  no-sana y no-parada; `trigger_stop` siempre avanza la generación y fija el bit incluso
  llamado dos veces seguidas; `try_clear` solo tiene éxito contra la generación exacta
  observada; **una parada nueva que aterriza mientras un rearme está en curso siempre
  gana** (condición 1, probada explícitamente); un monitor marcado no-sano queda detenido
  de forma permanente; la guarda de admisión cuenta correctamente vía RAII.
- **Regresión real bajo Xvfb, exclusión XTEST** (`emergency::xvfb_tests`): el monitor
  real, contra un servidor X genuino, se vuelve sano; una doble-Escape enviada vía
  `xtest_fake_input` (el mismo mecanismo que usa el propio `act_click`) nunca dispara la
  parada — prueba la clasificación de dispositivo real, no simulada.
- **Integración real de extremo a extremo** (`server::tests::mid_flight_stop`): un
  `act_click` real, en curso contra una ventana GTK real bajo Xvfb, se pausa
  deterministamente justo después de que su Motion aterrice de verdad en el servidor (vía
  un seam exclusivo de pruebas, `X11::arm_mid_click_gate` — nunca con tiempos de espera
  fijos); se dispara la parada con la MISMA función de producción que usa el monitor real
  (`trigger_stop`, no una simulación); se confirma que el resultado por IPC es
  `ACTION_UNCERTAIN` (nunca éxito ni una cancelación limpia), que ningún botón queda
  retenido (el Press nunca llegó a enviarse), y que una nueva solicitud inmediatamente
  después se rehúsa con `EMERGENCY_STOPPED` sin tocar el backend.
- **Regresiones deterministas adicionales** (`server::tests::emergency_tests`): rearme
  exige monitor sano; rearme es idempotente si no hay parada activa; rearme con éxito
  revoca el grant de **todas** las sesiones abiertas, no solo una; una parada que aterriza
  en mitad de un rearme lo invalida; un monitor muerto nunca puede rearmarse;
  `capabilities` refleja la parada incluso bajo el override de pruebas;
  `act_release_all` sigue funcionando durante una parada activa; `authorize_actuation` se
  rehúsa mientras está parado; un rearme se rehúsa mientras una acción sigue admitida
  **incluso con el lock del backend libre** (condición 2, probada explícitamente).
- **Limpieza por `revoke_actuation` sin desconexión** (`server::tests::disconnect_cleanup`):
  una sesión que sigue conectada, tras ser revocada por el plano de control, ve liberado
  lo que retenía sin necesidad de desconectarse ni de llamar `act_release_all` ella misma.
- **Límite de validación reconocido, no disimulado**: ningún mecanismo disponible bajo
  Xvfb permite generar una pulsación que NO esté, a nivel de dispositivo XInput2,
  etiquetada como XTEST — toda inyección sintética en este entorno pasa por
  `xtest_fake_input`. Esto permite probar de extremo a extremo la mitad "negativa" de la
  garantía (ver arriba) pero no la mitad "positiva" (que una pulsación genuinamente física
  dispare la parada) sin hardware real o acceso a `uinput`; esa mitad queda cubierta, tan
  honestamente como es posible sin ello, por la lógica pura del gesto más la integración
  que dispara el mismo `trigger_stop()` de producción que usaría el monitor real.
- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`: limpio.
- `cargo test --locked`: 46 (1.1b) + 24 nuevos = 70 en total bajo Xvfb; cero regresión.
- Regresión completa de Vision + cliente real de AIVOR CLI (24 pruebas) sin cambios.
- Smoke manual del binario real compilado con `--enable-actuation` contra un display Xvfb
  real: `capabilities.actuationSupported` pasa a `true` en cuanto el monitor real se
  vuelve sano, sin ninguna intervención adicional.

## Segunda ronda de correcciones tras revisión del PR #4 (antes de mergear)

Tras revisar el commit inicial de 1.1c, se identificaron cinco hallazgos a cerrar antes de
mergear — todos sobre el mismo PR #4, sin ampliar alcance (cero cambios en `AIVOR_CLI/`,
cero teclado/scroll/AT-SPI, Vision-only por defecto intacto).

### 1–2. Invalidación inmediata de permisos y carrera autorización/rearme

`Session` gana `act_grant_epoch: u64`, estampado en el momento de conceder
(`State::set_act_grant_at_epoch`). Cada consulta del ticket de actuación
(`State::act_ticket_valid_at(id, epoch)`) exige que ese epoch coincida con el que se le pasa
— y, crucialmente, **cada punto de consulta lee `service.emergency.generation()` de forma
fresca en el instante exacto de la comprobación**, nunca un valor capturado antes y
reenviado: la admisión en `actuate()`, el cierre `cancel()` de cada worker (reevaluado antes
de cada evento físico del lote, no solo una vez), y `capabilities()`. Una parada que ocurre
después de conceder un ticket lo invalida de inmediato en la SIGUIENTE consulta, sin esperar
a `clear_emergency_stop` ni a que nadie llame a `revoke_actuation`.

`authorize_actuation` captura el epoch antes de comprometer el grant y vuelve a leer la
generación actual justo después de comprometerlo; si difieren, devuelve `EMERGENCY_STOPPED`
en vez de una respuesta engañosa de éxito — el estado interno ya era seguro en ambos casos
(la próxima consulta real habría visto el grant como caducado), esta corrección hace que la
RESPUESTA también sea honesta.

**Corrección de diseño relevante, descubierta por un test que fallaba**: un primer intento
pasaba el epoch capturado una sola vez a través de `ActionRequest` hasta el cierre de
cancelación — comparar el epoch guardado contra ESE MISMO valor capturado es tautológico y
nunca puede detectar una parada ocurrida después de la admisión. Corregido eliminando el
campo `epoch` de `ActionRequest` por completo; cada consultor relee la generación por su
cuenta en su propio instante.

### 3. Disponibilidad sin bloqueo del actuador

`backend_is_x11` dejó de bloquear `Mutex<Backend>` para consultar una propiedad inmutable;
ahora compara `self.backend_name` (un `&'static str` fijado una sola vez en
`Service::new()`) directamente. Las comprobaciones de disponibilidad
(`actuation_physically_available`) y el acceso a mecanismos defensivos ya no dependen de
adquirir ese lock antes de entrar en su propio mecanismo de recuperación acotado.

### 4. Supervisión real del monitor

Un hilo supervisor independiente (`spawn_supervisor`) comparte la MISMA conexión X11 que el
bucle de eventos del monitor (segura entre hilos según la propia documentación de
`x11rb::RustConnection`) y emite, cada `SUPERVISION_INTERVAL` (2s), una petición barata y
sin efectos (`GetInputFocus`) acotada a `SUPERVISION_TIMEOUT` (2s) — distingue
explícitamente "sin eventos físicos recientes" (normal, sano) de "la conexión dejó de
responder" (no sano). Un `MappingNotify` (entregado automáticamente a todo cliente por el
protocolo base, sin selección de máscara adicional) dispara una redetección del keycode de
Escape vigente, de modo que un cambio de distribución/remapeo a mitad de sesión no deja al
monitor observando un keycode que ya no significa Escape.

Se introduce `FailClosed`, una guarda RAII instalada al inicio tanto del hilo del monitor
como del supervisor: su `Drop` marca incondicionalmente `monitor_healthy = false` y dispara
la limpieza de emergencia, sin importar si el hilo termina por un `Err` limpio, un `return`
temprano o un *panic* que desenrolla la pila — no existe ninguna ruta en la que alguno de
estos hilos muera dejando `monitor_healthy` atascado en `true`.

### 5. Recuperación pendiente y generaciones de limpieza

`spawn_emergency_cleanup` recibe ahora la generación exacta del episodio para el que fue
lanzada y, **ya dentro del cierre de `bounded_backend_release`** (es decir, solo tras
adquirir realmente el lock del backend — lo que hace la comprobación libre de carreras
frente a un `clear_emergency_stop` concurrente, que necesita ese MISMO lock para completar
su propia confirmación), comprueba `state.generation() != generation || !state.is_stopped()`
antes de liberar nada. Una limpieza retrasada de un episodio ya rearmado, o ya superado por
una parada más nueva, se retira sin tocar el backend — nunca libera recursos que pertenecen
a una ejecución posterior.

`bounded_backend_release` se reescribió para que su cota cubra la operación de liberación en
sí, no solo la espera por el lock: lanza un hilo trabajador interno que reintenta
`try_lock` hasta adquirirlo o agotar el plazo, y entonces ejecuta la liberación; quien llama
espera ese resultado acotado por el mismo plazo vía un canal, asumiendo `false` si expira.
Limitación residual reconocida explícitamente: una petición X11 realmente colgada podría
dejar ese hilo interno bloqueado para siempre — esta función deja de esperarlo, pero no
puede forzar su terminación. `clear_emergency_stop` se reestructuró en dos fases (espera
acotada de `admitted_count() == 0`, después liberación acotada del backend) seguida de
`revoke_all_act_grants()` antes del `try_clear` final.

### Validación añadida en esta ronda

- **Carreras de epoch/generación** (`server::tests::emergency_tests`): un grant se lee como
  no autorizado en el instante mismo de una parada, antes de cualquier rearme
  (`a_grant_reads_as_unauthorized_the_instant_a_stop_happens_before_any_rearm`);
  `authorize_actuation` reporta la verdad cuando una parada aterriza justo tras conceder
  (`authorize_actuation_reports_the_truth_when_a_stop_lands_right_after_granting`); se
  rehúsa de forma directa si ya estaba parado antes de conceder
  (`authorize_actuation_refuses_outright_when_already_stopped_before_granting`); `actuate()`
  rehúsa un epoch caducado incluso cuando el ticket crudo sigue coincidiendo
  (`actuate_refuses_a_stale_epoch_even_when_the_raw_ticket_still_matches`).
- **Guarda `FailClosed`, sin servidor X** (`emergency::tests::fail_closed_guard`): soltar la
  guarda marca el monitor no-sano y detenido; la guarda se dispara incluso cuando el hilo
  que la posee hace *panic*.
- **Supervisión real bajo Xvfb** (`emergency::xvfb_tests`): el supervisor mantiene el
  monitor sano a través de un silencio deliberado de más de dos intervalos completos sin
  ningún evento físico — prueba que "sin eventos" nunca se confunde con "no sano"
  (`the_supervisor_keeps_the_monitor_healthy_through_idle_silence_with_no_physical_events`);
  un cambio de distribución de teclado real se gestiona sin romper el bucle del monitor
  (`a_keymap_change_is_handled_without_breaking_the_monitor`); la sonda del supervisor tiene
  éxito contra una conexión genuinamente viva
  (`probe_once_succeeds_against_a_real_live_connection`) — la mitad negativa (una conexión
  que deja de responder) no es reproducible bajo Xvfb sin matar el propio servidor X bajo el
  proceso de pruebas, y se reconoce como tal en vez de simularse.
- **Limpieza por generación, backend X11 real** (`server::tests::generation_scoped_cleanup`):
  una limpieza sobrante de un episodio ya rearmado nunca toca el botón de un episodio
  posterior
  (`a_cleanup_left_over_from_a_rearmed_episode_never_touches_a_later_episode_s_button`); una
  limpieza sobrante de una parada ya superada por otra más nueva tampoco lo toca
  (`a_cleanup_left_over_from_a_superseded_stop_never_touches_the_newer_episode_s_button`); en
  ambos tests, una limpieza posterior que SÍ coincide con el episodio vigente confirma que
  la liberación real sigue funcionando — el guard rechaza solo lo caducado, no toda
  limpieza.
- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`: limpio.
- `cargo test --locked`: 75 unitarios + 5 de integración + 1 de compatibilidad Node = 81 en
  total bajo Xvfb; cero regresión sobre los 70 previos.
- Regresión completa del cliente real de AIVOR CLI (24 pruebas) sin cambios: cero
  regresión.

## Tercera ronda de correcciones tras revisión del commit 61805e7 (antes de mergear)

Cuatro hallazgos adicionales sobre el mismo PR #4, todos cerrados sin ampliar alcance.

### 1. `FailClosed` usaba una generación obsoleta

`mark_monitor_unhealthy_and_stop()` avanza la generación internamente (llama a
`trigger_stop`), pero `FailClosed::drop` capturaba `self.generation` en el momento de
CONSTRUIR la guarda y se la pasaba, sin cambios, a `spawn_emergency_cleanup` — la propia
comprobación de generación de la limpieza (`state.generation() != generation`) descartaba
entonces su propia liberación, porque la generación real ya había avanzado. Corregido
usando el valor que `mark_monitor_unhealthy_and_stop()` REALMENTE devuelve en el instante en
que se dispara, nunca uno capturado antes; el campo `generation` se elimina por completo de
`FailClosed` (ya no hace falta). Nueva regresión real bajo Xvfb
(`emergency::xvfb_tests::fail_closed_releases_real_hardware`): un fallo simulado del monitor
libera de verdad un botón retenido en una ventana GTK real, no solo cambia los flags
`stopped`/`monitor_healthy` — el test reproduce explícitamente el mecanismo exacto del fallo
(captura una generación "si se hubiera leído demasiado pronto" y confirma que NO coincide
con la generación real tras el fallo).

### 2. Carrera residual en `authorize_actuation`

`is_stopped()` y `generation()` se leían como dos cargas atómicas independientes — una
parada podía aterrizar entre ambas, de modo que el epoch capturado ya reflejaba la
generación posterior a la parada mientras la comprobación posterior al commit solo
comparaba igualdad de generación (nunca detectaba el bit `stopped`). `EmergencyState` gana
`snapshot() -> (u64, bool)`, una única carga atómica del valor empaquetado — `is_stopped` y
`generation` nunca vuelven a leerse por separado en el camino de autorización.
`authorize_actuation` toma un snapshot coherente antes de comprometer el grant y otro
después; si CUALQUIERA de los dos difiere (generación distinta O ahora detenido), responde
`EMERGENCY_STOPPED`. Nuevo seam de pruebas `Service::authorize_actuation_gate` (mismo patrón
que `capture_gate`) deja pausar la operación REAL justo después del snapshot y antes del
commit; nueva prueba
(`authorize_actuation_never_survives_a_stop_landing_between_its_snapshot_and_its_commit`)
dispara una parada real exactamente en esa ventana a través del control op real (no
manipulación directa de `State`), confirma `EMERGENCY_STOPPED`, y confirma además que un
rearme posterior de la MISMA generación no revive el grant.

### 3. Rearmes concurrentes y efectos secundarios obsoletos

El CAS final de `clear_emergency_stop` protegía la transición de estado, pero no los
efectos ya ejecutados (liberación acotada del backend, `revoke_all_act_grants`) si una
SEGUNDA llamada concurrente para el mismo episodio terminaba sus propias fases DESPUÉS de
que una primera llamada ya hubiera rearmado y una sesión nueva y legítima ya hubiera
autorizado y empezado a actuar. Nuevo `Service::rearm_lock: Mutex<()>` — nunca tocado por
`trigger_stop`, el monitor o `spawn_emergency_cleanup` (la vía de parada nunca debe poder
bloquearse) — serializa las dos fases destructivas; justo tras adquirirlo se revalida un
snapshot completo: si la generación cambió, se rehúsa con `RECOVERY_PENDING` (un episodio
más nuevo ya superó a este); si sigue la misma generación pero ya no está parado, se
responde éxito sin tocar nada (otra llamada ya rearmó este episodio exacto). Nueva prueba
determinista
(`a_delayed_clear_never_revokes_a_grant_authorized_after_a_concurrent_rearm_already_succeeded`)
mantiene el lock en el hilo de prueba (simulando una primera llamada en curso), deja una
segunda llamada real encolada, rearma y autoriza una sesión nueva, y confirma que la llamada
encolada reporta éxito sin revocar el grant recién emitido.

Además, `admit()` (el contador de admisión que usa `clear_emergency_stop`) se movió
DENTRO de la misma adquisición del lock de `State` que confirma `begin_action` — antes se
llamaba después de soltar ese lock, dejando una ventana real (aunque estrecha) en la que
una acción ya figuraba `Pending` en la tabla de deduplicación sin que el contador de
admisión aún lo reflejara. Nueva prueba
(`admission_count_and_the_dedup_pending_entry_become_observable_together`) confirma que, en
el instante en que `admitted_count()` es observable como no-cero, la tabla de deduplicación
ya muestra la acción como `InFlight` — nunca uno sin el otro.

### 4. Arranque del supervisor fail-closed

`spawn_supervisor` descartaba el `Result` de `thread::Builder::spawn` — si el hilo
supervisor no llegaba a arrancar, el monitor publicaba `healthy` igualmente, sin ninguna
supervisión real en marcha. Corregido propagando ese `Result` (`spawn_supervisor(...)?`
dentro de `run_monitor`, antes de `mark_monitor_healthy`). Además, `monitor_healthy` pasa de
un `AtomicBool` simple a un estado de tres valores (`MONITOR_NEVER_STARTED` /
`MONITOR_HEALTHY` / `MONITOR_FAILED`) con una compare-exchange de un solo sentido:
`mark_monitor_healthy` solo puede avanzar desde `NEVER_STARTED`, así que una publicación
tardía de "sano" nunca puede sobrescribir un fallo permanente que ya haya llegado primero
(p. ej. si el supervisor falla antes de que el hilo principal del monitor llegue a publicar
sano) — `mark_monitor_unhealthy_and_stop` sigue siendo una escritura incondicional que
siempre gana, igual que `trigger_stop`. Dos pruebas nuevas: una puramente a nivel de
`EmergencyState` (`a_late_publish_of_healthy_can_never_overwrite_a_permanent_failure`)
simulando exactamente esa carrera, y una de integración real bajo Xvfb
(`a_supervisor_that_fails_to_spawn_never_lets_the_monitor_publish_healthy`) que fuerza, vía
un seam de pruebas exclusivo (`FORCE_SUPERVISOR_SPAWN_FAILURE` — no hay forma portable de
forzar un fallo real de `thread::Builder::spawn` a demanda), el fallo real del arranque del
supervisor a través de `spawn_monitor`/`run_monitor` reales, confirmando que `monitor_healthy`
nunca llega a ser `true`.

### Validación de esta ronda

- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`: limpio.
- `cargo test --locked`: 81 unitarios + 5 de integración + 1 de compatibilidad Node = 87 en
  total bajo Xvfb; cero regresión sobre los 81 previos.
- Regresión completa del cliente real de AIVOR CLI (24 pruebas) sin cambios: cero
  regresión.
- Se conservan todas las aserciones y límites de validación honestos de las rondas
  anteriores (Xvfb no puede producir una pulsación genuinamente física, documentado sin
  cambios).

## Cuarta ronda de correcciones tras revisión del commit f3fa337 (antes de mergear)

Confirmadas las cuatro correcciones de la ronda anterior sin necesidad de nuevo refactor
arquitectónico. Dos puntos concretos, ambos dentro del propio mecanismo de rearme.

### 1. Limpieza diferida tras timeout de `clear_emergency_stop`

`bounded_backend_release` puede devolver `false` (su propio límite de espera expiró)
mientras su hilo trabajador interno sigue vivo, reintentando `try_lock` indefinidamente
(ver su propio comentario de diseño, ronda 2). El cierre que la Fase 2 de
`clear_emergency_stop` le pasaba no tenía ninguna comprobación de generación — a diferencia
de `spawn_emergency_cleanup`, que sí la tiene desde la ronda 2 — así que un intento de
`clear_emergency_stop` que expira por timeout podía dejar un hilo huérfano que, más tarde,
al fin conseguir el lock, liberaba el backend INCONDICIONALMENTE, sin importar si para
entonces pertenecía a un rearme posterior ya exitoso. El cierre se extrajo a una función
nombrada, `clear_emergency_release_closure` (mismo motivo que `spawn_emergency_cleanup`:
permite probarlo directamente), y ahora comprueba `emergency.generation() != generation ||
!emergency.is_stopped()` antes de liberar — exactamente la misma guarda, revisada fresca
solo tras adquirir realmente el lock del backend (lo que la hace libre de carreras frente a
un rearme concurrente, que necesita ese mismo lock para confirmar).

### 2. Sincronización admisión-rearme

`admit()` corre dentro del mismo lock de `State` que `begin_action` (fijado en la ronda 3),
pero la Fase 1 de `clear_emergency_stop` leía `admitted_count()` como un átomo suelto, sin
relación alguna con ese lock — una acción que ya había validado su ticket (sujetando ese
lock) pero que aún no había llegado a su propia llamada a `admit()`, unas líneas más
adelante, se leía como "0 admitidas" en ese instante. El bucle de espera de la Fase 1 ahora,
al observar `admitted_count() == 0`, adquiere y libera inmediatamente el lock de `State`
como barrera: como la sección crítica completa de `actuate()` (validación de ticket hasta
`admit()`) sujeta ese mismo lock durante todo su tramo, esta barrera bloquea hasta que
cualquier admisión en curso termine de contabilizarse, y solo entonces vuelve a comprobar
`admitted_count()`. Nunca toca `trigger_stop` ni al monitor — solo el propio rearme, que ya
tiene esperas acotadas, está dispuesto a bloquearse aquí.

### Validación de esta ronda

- **Ambas regresiones nuevas se verificaron explícitamente contra commit `f3fa337`**
  (revirtiendo temporalmente las dos correcciones de arriba, dejando las pruebas intactas):
  ambas fallan — `an_orphaned_phase_2_release_from_a_timed_out_clear_never_touches_a_later_successful_rearm`
  reproduce con backend X11 real un timeout genuino de `clear_emergency_stop` (lock del
  backend retenido deliberadamente más allá de `wire::IO_TIMEOUT`) seguido de un segundo
  episodio de parada+rearme real e independiente, y confirma que el hilo huérfano de la
  Fase 2 original no toca el botón retenido de ese episodio posterior;
  `clear_emergency_stop_s_admitted_wait_fences_against_an_in_flight_ticket_validation`
  mantiene el lock de `State` desde el hilo de prueba (como sustituto exacto de la sección
  crítica de `actuate()`) y confirma que `clear_emergency_stop` no llega a ejecutar su Fase
  2 (observable vía un botón retenido real que de otro modo se liberaría casi al instante)
  mientras ese lock sigue sujeto. Revertidas las correcciones, ambas pruebas fallan tal
  como se esperaba; reaplicadas, ambas pasan.
- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`: limpio.
- `cargo test --locked`: 83 unitarios + 5 de integración + 1 de compatibilidad Node = 89 en
  total bajo Xvfb; cero regresión sobre los 87 previos.
- Regresión completa del cliente real de AIVOR CLI (24 pruebas) sin cambios: cero
  regresión.
- Sin cambios de alcance, sin rediseño arquitectónico, sin nuevas capacidades — ambas
  correcciones son estrictamente internas al mecanismo de rearme de 1.1c.

## Validación física real (sesión XFCE/X11, post-merge, 2026-12-28)

Tras el merge de Drive 1.1c (commit `89503fc` en `main`), se ejecutó una validación manual,
interactiva y no reproducible automáticamente — complementaria a la suite Xvfb, nunca un
sustituto de ella — contra una sesión XFCE/X11 real del operador, para confirmar lo que
Xvfb honestamente no puede probar por sí solo: que un doble-Escape **físico genuino**
dispara la parada.

**Entorno**: XFCE sobre X11 local (`:0.0`), sesión de escritorio real del operador.
**Objetivo**: una única ventana de laboratorio GTK ("Ultra Click Target", creada por
`tests/x11_click_fixture.py`, el mismo fixture ya usado en los tests automáticos),
vinculada en exclusiva vía `--x11 :0.0 <XID>` — el backend nunca pudo alcanzar ninguna otra
ventana del escritorio del operador. `aivor-vision` se lanzó con `--enable-actuation`
directamente desde un binario de depuración (`cargo build`), sin tocar la configuración
habitual del usuario ni ninguna otra aplicación.

**Método**: un cliente IPC mínimo y autónomo (script de un solo uso, fuera del repositorio,
sin relación con `ultra-ipc.js`/AIVOR CLI) habló el protocolo crudo de `docs/IPC-v1.md`
directamente sobre el socket Unix, ejecutando la secuencia completa descrita más abajo. La
inyección sintética usó `xdotool key Escape` (vía XTEST), exactamente el mismo mecanismo
que ya cubre `emergency::xvfb_tests::the_real_monitor_ignores_a_double_escape_delivered_via_xtest`
bajo Xvfb — aquí repetido contra el monitor real, no simulado.

**Resultados** (todos confirmados):

| Comprobación | Resultado |
|---|---|
| Autorización de captura y actuación, arranque del monitor real | OK |
| Clic real de referencia sobre el botón de la ventana de laboratorio | OK |
| Doble-Escape **sintético** (XTEST, vía `xdotool`) — debe ignorarse | Ignorado correctamente |
| Doble-Escape **físico real** (teclado del operador) — debe disparar la parada | Disparó la parada |
| `capabilities` tras la parada: `emergencyStopped: true`, `actuationSupported: false` | OK |
| Continuidad de Vision: `observe` sigue funcionando durante la parada | OK |
| `act_click` durante la parada → `EMERGENCY_STOPPED`, sin evento físico alguno | OK |
| `authorize_actuation` durante la parada → `EMERGENCY_STOPPED` | OK |
| `clear_emergency_stop` (rearme) tras la parada → éxito | OK |
| Tras el rearme: `actuationSupported: true`, pero la sesión existente necesita autorización nueva | OK |
| `act_click` sin reautorizar tras el rearme → `ACTUATION_NOT_AUTHORIZED` | OK |
| `authorize_actuation` explícito tras el rearme → éxito, y el clic final funciona | OK |

**Incidente operativo durante la sesión, sin relación con el servicio bajo prueba**: la
primera ejecución completa agotó la conexión de control por el `IDLE_TIMEOUT` de 30s del
propio servicio (comportamiento correcto y documentado) porque el script de validación no
mantuvo esa conexión activa durante la espera larga del gesto físico — un `BrokenPipeError`
en el cliente de prueba, no un fallo de Drive 1.1c. Se completó el resto de la secuencia
(rearme y reautorización) con una segunda conexión fresca, sin necesidad de repetir el
gesto físico, ya que la parada real ya había quedado demostrada y registrada antes del
fallo del script.

**Limpieza**: la ventana de laboratorio y el proceso `aivor-vision` se cerraron al terminar;
no quedó ningún proceso, ventana ni socket residual. La sesión del operador quedó intacta.

**Lo que esta validación NO prueba** (honestamente, igual que el resto del proyecto):
no sustituye la suite Xvfb (que sigue siendo la referencia reproducible y la que corre en
CI); no cubre fallos abruptos del proceso o del servidor X (ver limitaciones ya documentadas
en el diseño congelado de 1.1c); fue una sesión manual de un operador, no un test
automatizado — no se añade al repositorio ni a la suite de pruebas.

## Diseño congelado — estado final

Los dos puntos que 1.1a dejó pendientes y 1.1b congeló quedan resueltos en esta entrega:

1. ~~**Protección frente al reenvío de solicitudes antiguas bajo una nueva generación de
   autorización.**~~ **Implementado y corregido en 1.1b.**
2. ~~**Cancelación efectiva del worker al alcanzar su deadline.**~~ **Implementado en
   1.1b.**
3. ~~**Prohibición del rearme mientras existan operaciones antiguas o recursos
   pendientes de liberar.**~~ **Implementado en 1.1c** — ver «Máquina de estados» y
   «Validación» arriba.
4. ~~**Si el monitor de emergencia deja de funcionar, la actuación debe deshabilitarse de
   forma segura.**~~ **Implementado en 1.1c** — `mark_monitor_unhealthy_and_stop`.

No implementado todavía, explícitamente fuera de alcance de 1.1c: teclado, escritura,
scroll, actuación AT-SPI. Ningún cambio en AIVOR CLI ni Runtime 2.2.

## Atribución

**Sin nuevas entradas en `THIRD_PARTY_NOTICES.md` en esta entrega (tampoco en 1.1c).** El
backend XTest de 1.1b, y el monitor XInput2 de 1.1c, se implementaron directamente contra
los protocolos públicos XTEST/XInput2 (vía `x11rb`, ya dependencia del proyecto desde
Vision 3) usando conocimiento general del protocolo, **sin leer ni portar el código Rust
real de Freefall para ninguna de las dos partes** (`XTestInput`/`keysyms.rs`/`monitor.rs`
de la auditoría original) — el diseño está *informado* por los patrones que esa auditoría
describió (seguimiento de botones retenidos, verificación de objetivo, exclusión de
dispositivos XTEST en la monitorización de entrada, etc.), pero el código en sí es nuevo,
no adaptado. Si una fase posterior sí porta código Freefall concreto línea por línea, esa
entrega añadirá su propia fila a `THIRD_PARTY_NOTICES.md` en ese momento, con la misma
disciplina que Vision 3 ya estableció — no se declara una atribución que no corresponde.

## Archivos de 1.1a (histórico)

**Modificados**: `src/main.rs` (flag `--enable-actuation`), `src/state.rs` (ticket de
actuación independiente + tests), `src/server.rs` (control-plane ops, `capabilities`,
nuevo código de error, tests), `docs/IPC-v1.md` (contrato normativo ampliado).

**Nuevo**: `tests/node_compatibility.rs`, este documento.

**Sin tocar**: `src/capture/*`, `src/fixture.rs`, `src/wire.rs`, cualquier fichero de
`AIVOR_CLI/`, cualquier fichero de Runtime 2.2.

## Archivos de esta entrega (1.1b)

**Modificados**: `Cargo.toml` (feature `xtest`), `src/capture/mod.rs` (`ActuationTarget`,
`Button`, `ActuationFailure`, dispatch de `Backend`), `src/capture/x11.rs`
(`act_move`/`act_click`/`release_all`, resolución de geometría/receptor, tests Xvfb),
`src/state.rs` (anclaje de coordenadas por frame, tabla de deduplicación + tests),
`src/server.rs` (dispatch de actuación, `actuate()`, gate de disponibilidad física,
tests), `docs/IPC-v1.md` (nuevas operaciones), este documento.

**Nuevo**: `tests/x11_click_fixture.py` (fixture GTK con botón reactivo).

**Sin tocar**: `src/fixture.rs`, `src/wire.rs`, `src/main.rs`, cualquier fichero de
`AIVOR_CLI/`, cualquier fichero de Runtime 2.2, `THIRD_PARTY_NOTICES.md`.

## Archivos de esta entrega (1.1c)

**Nuevo**: `src/emergency.rs` (`EmergencyState`, `EscapeGestureDetector`, hilo monitor
XInput2, limpieza de emergencia, tests puros + Xvfb).

**Modificados**: `Cargo.toml` (feature `xinput`), `src/main.rs` (captura el display para
el monitor, lo pasa a `serve`), `src/server.rs` (`Service::emergency`,
`actuation_backend_present`/`actuation_physically_available` reales,
`clear_emergency_stop`, `bounded_backend_release` compartido, limpieza en
`revoke_actuation`, admisión en `actuate()`, nuevos códigos de error, `capabilities`,
tests), `src/state.rs` (`revoke_all_act_grants` + test), `src/capture/mod.rs`/`x11.rs`
(`emergency_release`, seam de pruebas `arm_mid_click_gate`/`test_checkpoint`),
`docs/IPC-v1.md` (`clear_emergency_stop`, `emergencyStopped`, nuevos códigos), este
documento.

**Sin tocar**: `src/fixture.rs`, `src/wire.rs`, cualquier fichero de `AIVOR_CLI/`,
cualquier fichero de Runtime 2.2, `THIRD_PARTY_NOTICES.md`. Sin teclado, escritura,
scroll ni actuación AT-SPI. Ninguna actuación realizada sobre un escritorio real en
ningún momento de esta entrega — toda la validación ocurrió exclusivamente bajo Xvfb.

### Segunda ronda de correcciones (mismo PR #4)

**Modificados**: `src/emergency.rs` (`FailClosed`, `spawn_supervisor`/`probe_once`,
redetección de keycode en `MappingNotify`, comprobación de generación en
`spawn_emergency_cleanup`, tests puros + Xvfb nuevos), `src/server.rs`
(`backend_is_x11` sin lock, `bounded_backend_release` reescrito con hilo acotado interno,
`clear_emergency_stop` en dos fases, invalidación por epoch en `authorize_actuation` y
`actuate()`, tests nuevos), `src/state.rs` (`act_grant_epoch`,
`set_act_grant_at_epoch`/`act_ticket_valid_at`, tests), este documento.

**Sin tocar**: el resto de la lista "Sin tocar" de 1.1c sigue aplicando sin excepción.

### Tercera ronda de correcciones (mismo PR #4)

**Modificados**: `src/emergency.rs` (`FailClosed` ya no captura una generación obsoleta,
`EmergencyState::snapshot`, `monitor_status` de tres estados con CAS de un solo sentido,
`spawn_supervisor` propaga su `Result`, seam de pruebas `FORCE_SUPERVISOR_SPAWN_FAILURE`,
tests nuevos), `src/server.rs` (`Service::rearm_lock`, `clear_emergency_stop` revalida un
snapshot completo tras adquirirlo, `admit()` movido dentro del lock de `begin_action`,
`authorize_actuation` usa `snapshot()` coherente + nuevo seam
`authorize_actuation_gate`, tests nuevos), este documento.

**Sin tocar**: el resto de la lista "Sin tocar" de 1.1c sigue aplicando sin excepción.

### Cuarta ronda de correcciones (mismo PR #4)

**Modificados**: `src/server.rs` (`clear_emergency_release_closure` extraída y con guarda
de generación, barrera de `State::lock()` en la Fase 1 de `clear_emergency_stop`, tests
nuevos verificados contra `f3fa337`), este documento.

**Sin tocar**: el resto de la lista "Sin tocar" de 1.1c sigue aplicando sin excepción. Sin
cambios de arquitectura, sin nuevas capacidades.
