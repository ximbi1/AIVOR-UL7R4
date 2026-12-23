# Drive 1.1 · Backend de actuación segura sobre el escritorio Linux

Handbook de arquitectura, implementación y validación de la serie Drive 1.1. El contrato
público normativo vive en [`docs/IPC-v1.md`](IPC-v1.md) — este documento no lo duplica,
solo explica por qué está diseñado así y cómo se ha validado.

## Alcance de esta entrega: Drive 1.1a

Solo esta primera entrega está implementada. **Cero actuación física. Cero cambios en
AIVOR CLI. Cero cambios en Runtime 2.2.** El resto de la serie (1.1b–1.1e) está diseñada
pero no implementada — ver «Diseño congelado para PRs futuros» al final.

| PR | Contenido | Estado |
|---|---|---|
| **1.1a** | Permisos de actuación independientes + plano de control + interruptor de modo Drive | **Esta entrega** |
| 1.1b | XTest clic/movimiento, inalcanzable por IPC hasta 1.1c | Diseño, no implementado |
| 1.1c | Parada de emergencia (XInput2 + doble-Escape) | Diseño, no implementado |
| 1.1d | Teclado (XTest + `keysyms`) | Diseño, no implementado |
| 1.1e | Scroll + AT-SPI `act_invoke` | Diseño, no implementado |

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

## Diseño congelado para PRs futuros (no implementado en 1.1a)

Puntos explícitamente identificados en la revisión de este plan, documentados aquí para
que el PR correspondiente los implemente — ninguno se resuelve en 1.1a:

1. **Protección frente al reenvío de solicitudes antiguas bajo una nueva generación de
   autorización.** La deduplicación de `clientActionId` (1.1b+) debe indexarse por
   `(generación_de_ticket, clientActionId)`, nunca solo por `clientActionId` — al revocar
   y volver a autorizar (nueva generación), ninguna entrada de la generación anterior
   puede influir sobre la nueva, ni como "ya ejecutado" ni como licencia para repetir una
   acción de resultado incierto.
2. **Cancelación efectiva del worker al alcanzar su deadline, no solo del consumidor que
   espera el resultado.** `recv_timeout`/un timeout del lado del dispatcher IPC no detiene
   un hilo de Rust — un worker de actuación (1.1b+) debe comprobar una bandera de parada
   cooperativa y el ticket vigente (epoch) antes de **cada evento físico individual**, no
   solo una vez al principio del lote, y debe completar su propia secuencia de liberación
   de forma independiente de si alguien sigue esperando su respuesta.
3. **Prohibición del rearme mientras existan operaciones antiguas o recursos pendientes de
   liberar.** `clear_emergency_stop` (1.1c) no debe poder ejecutarse mientras haya
   workers de actuación todavía en curso o recursos (teclas/botones) retenidos sin
   liberar — el rearme debe esperar (o forzar) esa liberación primero, nunca reabrir el
   permiso de actuar con retenciones físicas aún pendientes.
4. **Si el monitor de emergencia deja de funcionar, la actuación debe deshabilitarse de
   forma segura.** El hilo de monitorización XInput2 (1.1c) es, por diseño, la única
   garantía de parada independiente de AIVOR CLI/IPC/modelo. Si ese hilo muere, se
   desconecta de X11, o deja de poder leer eventos raw, el servicio debe tratarlo como un
   fallo de seguridad y deshabilitar la actuación (equivalente a una parada de emergencia
   permanente hasta reinicio), nunca continuar operando "como si" el kill-switch siguiera
   activo.

Ninguno de estos cuatro puntos se implementa por adelantado en 1.1a — quedan como
requisitos de diseño vinculantes para el PR que corresponda (2 y 4 para 1.1c, 1 y 3
también para 1.1c en la parte de rearme, 1 además relevante desde 1.1b).

## Atribución

Sin cambios de atribución en 1.1a — no se ha portado ningún fichero/patrón de Freefall
todavía (eso empieza en 1.1b con XTest). `THIRD_PARTY_NOTICES.md` no se modifica en esta
entrega.

## Archivos de esta entrega

**Modificados**: `src/main.rs` (flag `--enable-actuation`), `src/state.rs` (ticket de
actuación independiente + tests), `src/server.rs` (control-plane ops, `capabilities`,
nuevo código de error, tests), `docs/IPC-v1.md` (contrato normativo ampliado).

**Nuevo**: `tests/node_compatibility.rs`, este documento.

**Sin tocar**: `src/capture/*`, `src/fixture.rs`, `src/wire.rs`, cualquier fichero de
`AIVOR_CLI/`, cualquier fichero de Runtime 2.2.
