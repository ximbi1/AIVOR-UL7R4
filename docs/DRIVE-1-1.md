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

## Diseño congelado para PRs futuros (no implementado todavía)

Puntos identificados en la revisión de 1.1a, todos ya implementados en 1.1b (ver arriba):

1. ~~**Protección frente al reenvío de solicitudes antiguas bajo una nueva generación de
   autorización.**~~ **Implementado y corregido en 1.1b** — ver sección de Deduplicación.
2. ~~**Cancelación efectiva del worker al alcanzar su deadline.**~~ **Implementado en
   1.1b** — ver «Cancelación cooperativa real» arriba, verificado de extremo a extremo
   contra un timeout real, no simulado.
3. **Prohibición del rearme mientras existan operaciones antiguas o recursos pendientes de
   liberar.** `clear_emergency_stop` (1.1c) no debe poder ejecutarse mientras haya
   workers de actuación todavía en curso o recursos (teclas/botones) retenidos sin
   liberar — el rearme debe esperar (o forzar) esa liberación primero, nunca reabrir el
   permiso de actuar con retenciones físicas aún pendientes. Sigue pendiente: 1.1b no
   tiene ningún concepto de "rearme" todavía.
4. **Si el monitor de emergencia deja de funcionar, la actuación debe deshabilitarse de
   forma segura.** El hilo de monitorización XInput2 (1.1c) es, por diseño, la única
   garantía de parada independiente de AIVOR CLI/IPC/modelo. Si ese hilo muere, se
   desconecta de X11, o deja de poder leer eventos raw, el servicio debe tratarlo como un
   fallo de seguridad y deshabilitar la actuación (equivalente a una parada de emergencia
   permanente hasta reinicio), nunca continuar operando "como si" el kill-switch siguiera
   activo. Sigue pendiente: no existe ningún monitor todavía en 1.1b.

## Atribución

**Sin nuevas entradas en `THIRD_PARTY_NOTICES.md` en esta entrega.** El backend XTest de
1.1b se implementó directamente contra el protocolo XTEST público (vía `x11rb`, ya
dependencia del proyecto desde Vision 3) usando conocimiento general del protocolo, **sin
leer ni portar el código Rust real de Freefall para esta parte** (`XTestInput`/
`keysyms.rs`/`monitor.rs` de la auditoría original) — el diseño está *informado* por los
patrones que esa auditoría describió (seguimiento de botones retenidos, verificación de
objetivo, etc.), pero el código en sí es nuevo, no adaptado. Si una fase posterior
(1.1c en adelante) sí porta código Freefall concreto línea por línea, esa entrega añadirá
su propia fila a `THIRD_PARTY_NOTICES.md` en ese momento, con la misma disciplina que
Vision 3 ya estableció — no se declara una atribución que no corresponde.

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
