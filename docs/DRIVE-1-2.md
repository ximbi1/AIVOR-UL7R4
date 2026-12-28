# Drive 1.2a — Teclado y combinaciones (AIVOR UL7R4)

## Contexto

Drive 1.1 (a–c) está cerrado, mergeado en `main` y validado físicamente en una sesión
XFCE/X11 real (ver `docs/DRIVE-1-1.md`, sección "Validación física real"). `DRIVE-1-1.md`
queda como registro histórico de esa serie — este documento cubre, desde cero, el
teclado.

El roadmap original (congelado en el plan de Drive 1.1) agrupaba teclado y escritura de
texto en un único "Drive 1.1d". Tras revisión, se subdivide en entregas más pequeñas y
revisables por separado:

- **Drive 1.2a (este documento)**: pulsación de teclas individuales y combinaciones
  (atajos tipo Ctrl+C, Ctrl+Alt+K) — sin escritura de texto arbitrario.
- **Drive 1.2b (futura)**: escritura de texto, que exige mapeo completo de keysyms del
  layout vigente y síntesis transitoria de Shift — superficie de riesgo distinta,
  deliberadamente fuera de esta entrega.
- **Drive 1.2c (futura)**: scroll.
- **Drive 1.3 (futura)**: actuación semántica AT-SPI (`act_invoke`), con su propia
  revalidación de identidad de elemento.

Cero cambios en `AIVOR_CLI/` ni Runtime 2.2. Comportamiento por defecto (Vision-only, sin
`--enable-actuation`) intacto.

## Diseño

### 1. Contrato IPC

Ver `docs/IPC-v1.md` (normativo) para la especificación completa de `act_key`. Resumen:
una lista ordenada de 1 a 4 nombres de tecla (de 0 a 3 modificadores seguidos de
exactamente una tecla final no modificadora), de una tabla cerrada, anclada a un
`frameId` vigente (por liveness, nunca por geometría — ver más abajo).

### 2. Verificación de foco

A diferencia del clic (que actúa sobre coordenadas, independiente del foco), el teclado
exige que la ventana vinculada (o un descendiente) tenga el foco de entrada real.
`X11::focus_is_within_bound_window` consulta `GetInputFocus` y reutiliza
`is_window_or_descendant` (ya existente y probado para la resolución del receptor
efectivo de clics) en la dirección complementaria: "la ventana que tiene el foco es la
nuestra, o parte de ella". Los valores especiales `None` (0) y `PointerRoot` (1),
definidos por el propio protocolo X11, nunca se consideran verificables — se rehúsa,
nunca se interpreta como "probablemente bien". Una consulta fallida se trata igual.

**Revisado antes de CADA pulsación**, no solo la primera — una pérdida de foco a mitad de
combinación impide la siguiente tecla, pero **nunca** impide la liberación defensiva de
lo que ya estaba físicamente pulsado (ver §4).

### 3. Entrada ajena vs. propia

`foreign_input_held_excluding_self` sustituye a `foreign_input_held` (reservado para
clic/movimiento, donde `held` siempre está vacío al momento de comprobarlo) por una
versión consciente de qué retiene la propia combinación en curso:

- Botones: se comprueban directamente vía `query_pointer` — un combo de teclas nunca
  puede tener un botón propio retenido (`act_click`/`act_move` ya exigen `held` vacío
  para empezar), así que cualquier bit de botón es inequívocamente ajeno.
- Teclas, modificadoras o no: se comprueban vía `QueryKeymap` (mapa de 256 bits de todo
  lo físicamente pulsado en ese instante), excluyendo exactamente los keycodes que la
  propia combinación ya tiene en `held`. Esto es deliberado: los modificadores que
  Ultra acaba de pulsar no deben hacer que su propia combinación se rechace a sí misma.
- Ante cualquier fallo de consulta, se rehúsa — la ambigüedad nunca se trata como
  "despejado".

### 4. Retención y liberación

`X11::held` se generalizó de un único `Option<(Held, String)>` (un botón) a
`Vec<HeldEntry>` — una combinación puede dejar varias entradas retenidas a la vez.
`HeldEntry` almacena el **keycode efectivo ya enviado** (no el nombre lógico) y el
propietario; la liberación usa ese keycode capturado, nunca uno re-resuelto, así que un
cambio de keymap a mitad de combinación no afecta a la liberación de lo ya pulsado.

`release_all`/`emergency_release` comparten un helper interno (`release_owned`) que
itera la colección en **orden inverso** de adquisición, liberando cada entrada
(botón → `BUTTON_RELEASE`, tecla → `KEY_RELEASE`) con la misma disciplina tri-estado
(Confirmed/Uncertain) que ya existía para botones — nunca se declara una entrada limpia
sin una confirmación real. `act_key` reutiliza exactamente este mismo helper para su
propia liberación defensiva cuando una interrupción (pérdida de foco, cancelación,
entrada ajena, o el propio envío de un Press) ocurre a mitad de combinación: el bucle de
pulsación nunca retorna directamente en esos casos — captura el error, sale del bucle, y
SIEMPRE ejecuta la liberación de lo ya retenido antes de devolver el error original.

### 5. Mapeo de teclas

`src/keysyms.rs` (nuevo, compartido con `emergency.rs`): `keycode_for_keysym` es una
extracción sin cambio de comportamiento de la función que `emergency.rs` ya usaba
internamente para localizar el keycode de Escape — ambos módulos comparten ahora la
misma lógica de escaneo del keymap vigente, nunca cacheado. `resolve_combo` valida la
combinación completa (forma, duplicados, nombres conocidos, mapeo real bajo el keymap
actual, atajos globales excluidos) **antes de enviar cualquier evento físico** —
`validate_combo_shape`, la mitad que no necesita conexión alguna, es directamente
testeable sin Xvfb.

Diseño informado por el protocolo público de mapeo de teclado de X11 (la misma técnica
que cualquier cliente usa para traducir un keysym al keycode que lo produce en ese
momento) — no es código de Freefall adaptado ni portado.

### 6. Atajos globales — limitación honesta

Verificar el foco de entrada **no garantiza** que X11 o el gestor de ventanas entreguen
un atajo global exclusivamente a la aplicación autorizada — un atajo como Alt+Tab o
Alt+F4 puede interceptarse antes de llegar a la ventana, o surtir efecto fuera de ella
incluso con el foco verificado. La tabla de combinaciones admitidas en esta entrega
**excluye explícitamente** una lista no exhaustiva de atajos globales conocidos de
XFCE/gestores de ventanas comunes (`KNOWN_GLOBAL_SHORTCUTS` en `src/keysyms.rs`: Alt+Tab,
Alt+F4, Ctrl+Alt+T, Ctrl+Alt+Delete, Ctrl+Alt+Escape, Ctrl+Alt+L, Super+L). Un control de
alcance de escritorio completo (saber con certeza qué atajos son seguros de exponer)
queda fuera de esta entrega — requeriría su propio diseño de autorización específico.

## Validación

- **Unitario puro, sin Xvfb** (`keysyms::tests`): nombres de modificador reconocidos;
  mapeo letra/dígito → keysym ASCII; rango de teclas de función; nombres desconocidos;
  `validate_combo_shape` rechaza formas malformadas (vacía, más de 4 elementos, solo
  modificadores, modificador tras la tecla final, nombres duplicados) y atajos globales
  conocidos (en cualquier orden de modificadores) — todo sin ninguna conexión a un
  servidor X, demostrando que el rechazo ocurre antes de que pudiera enviarse cualquier
  evento físico.
- **Xvfb real** (`capture::x11::xvfb_tests::act_key_tests`, ventana GTK de laboratorio
  nueva — `tests/x11_key_fixture.py`, con un manejador real de Ctrl+K que produce un
  efecto de aplicación observable):
  - Un combo real Ctrl+K con foco correcto tiene éxito end-to-end y el manejador de la
    aplicación realmente se dispara.
  - Un combo de tres elementos (Ctrl+Alt+K) no se autorrechaza por sus propios
    modificadores ya retenidos (condición 2).
  - Sin foco verificable (foco en otra ventana real) se rehúsa antes de enviar nada.
  - Perder el foco a mitad de combinación (vía un seam de pruebas exclusivo,
    `arm_mid_key_gate`, que pausa justo tras la primera pulsación confirmada) impide la
    segunda pulsación pero libera de todas formas lo ya pulsado.
  - Una tecla ajena real retenida (inyectada en una conexión X11 independiente) bloquea
    la combinación antes de enviar nada.
  - Un fallo de liberación dejado deliberadamente a mitad de combo deja exactamente las
    entradas afectadas en `Uncertain`, bloquea nuevas acciones, y `release_all` las
    resuelve de verdad después.
  - `emergency_release` libera una tecla retenida igual que ya liberaba un botón,
    independientemente del propietario.
- **Dispatcher** (`server::tests`): `act_key` respeta el mismo gate de disponibilidad
  física que `act_move`/`act_click`/`act_release_all`; exige un ticket de actuación
  vigente; `parse_keys` rechaza a nivel de wire formas malformadas (vacío, más de 4
  elementos, elementos no-string) con `BAD_REQUEST`, antes incluso de llegar a
  `resolve_combo`.
- Regresión completa de la suite Rust + Xvfb + cliente real de AIVOR CLI (24 pruebas),
  sin cambios.
- Sin validación física adicional en escritorio real — esta entrega no toca la parada de
  emergencia ni el mecanismo de rearme.

## Segunda ronda de correcciones tras revisión del PR #5 (antes de mergear)

Cuatro ajustes concretos sobre el mismo commit, sin ampliar el alcance de 1.2a.

### 1. Resolución conservadora del keymap

`keycode_for_keysym` (compartida con `emergency.rs`) acepta una coincidencia en
**cualquier posición** de la fila del keymap — incluida una que solo se produciría con
un modificador o grupo de teclado ya activo (Shift, AltGr, un cambio de distribución).
`act_key` nunca sintetiza ninguno de esos (fuera de alcance hasta la escritura de texto,
1.2b), así que aceptar una coincidencia así enviaría silenciosamente el símbolo
EQUIVOCADO. Nueva función `keycode_for_unshifted_keysym`, usada exclusivamente por
`resolve_combo`, que solo acepta una coincidencia en la **primera posición** de la fila
(el símbolo base, sin modificar). `emergency.rs::discover_escape_keycode` sigue usando la
función original sin cambios — Escape nunca depende de un modificador en ninguna
distribución real, así que esto no altera su comportamiento; ambas funciones coexisten
deliberadamente, cada una para su propio caso de uso. Nueva regresión Xvfb real
(`keysyms::xvfb_tests`): remapea un keycode real para que su keysym objetivo solo exista
en la segunda posición de su fila, confirma que la función original SÍ lo encuentra
(prueba de que es un caso genuinamente ambiguo, no simplemente ausente) y que la función
conservadora lo rechaza, y restaura el keymap al terminar.

### 2. Comprobación de cancelación antes de cada Press

`act_key` comprobaba `cancel()` al inicio de cada iteración, pero no de nuevo entre las
consultas de foco/entrada ajena y el propio Press — ventana en la que una parada podía
aterrizar sin que la siguiente tecla se cancelara a tiempo. Añadida una comprobación
adicional, en el mismo punto donde `act_click` ya comprueba `cancel()` justo antes de su
propio `BUTTON_PRESS`. Nueva regresión determinista: un `cancel` basado en un contador de
llamadas que permanece `false` hasta la llamada exacta que esta corrección añade,
confirmando que la combinación aborta sin enviar nada (`physical_effect: false`) y sin
dejar ninguna tecla en `held`.

### 3. El bucle de liberación final reutiliza `release_owned`

El bucle de liberación normal (tras una combinación exitosa) retornaba en el primer
fallo de liberación, dejando sin intentar la liberación de las demás teclas retenidas —
un fallo al liberar la tecla final podía dejar un modificador físicamente pulsado sin
necesidad. Ahora reutiliza `release_owned` (el mismo helper que ya usan
`release_all`/`emergency_release`), que intenta liberar **todas** las entradas propias en
orden inverso incluso si alguna falla, dejando únicamente las que genuinamente no
pudieron confirmarse. Devuelve `ACTION_UNCERTAIN` cuando corresponde. Prueba existente
actualizada (`a_release_failure_on_one_key_never_leaves_another_key_pressed_unnecessarily`)
para confirmar, con una comprobación directa de `QueryKeymap` contra el servidor real,
que un fallo al liberar K ya no deja Ctrl pulsado innecesariamente.

### 4. Exclusión de Ctrl+Alt+F1–F12

Añadido el rango completo (el atajo clásico de cambio de consola virtual en Linux) a la
exclusión de atajos globales, como una comprobación de rango en vez de doce entradas
literales en la tabla. La lista sigue siendo honestamente no exhaustiva — documentado sin
cambios respecto a la primera versión de este documento.

### Validación de esta ronda

- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`: limpio.
- Regresión completa Rust + Xvfb + cliente real de AIVOR CLI (24 pruebas): cero
  regresión sobre la primera versión de esta entrega.
- Sin cambios de alcance, sin rediseño — las cuatro correcciones son estrictamente
  internas a `act_key` y `keysyms.rs`.

## Tercera ronda de correcciones tras revisión del PR #5 (antes de mergear)

Dos precisiones localizadas sobre el commit `c86a33f`, sin ampliar el alcance de 1.2a
ni implementar síntesis de layouts o escritura de texto.

### 1. Canonicalización de nombres de teclas de función antes de la denylist

El parser de nombres de tecla ya admitía `f04` como equivalente de `f4` (la resolución a
keysym tolera ceros a la izquierda), pero la comparación contra la lista de atajos
globales excluidos (`is_known_global_shortcut`, incluido el rango Ctrl+Alt+F1–F12) se
hacía sobre el nombre literal recibido, no sobre su forma canónica — un nombre no
canónico como `f04` podía evadir la exclusión de `alt+f4` o del rango de cambio de
consola virtual mientras resolvía exactamente al mismo keysym. Nueva función
`canonical_key_name`, aplicada dentro de `validate_combo_shape` **antes** de la
comprobación de duplicados y de la denylist (no solo antes de la resolución a keysym),
de modo que la deduplicación, el rechazo de modificador-como-tecla-final y la exclusión
de atajos globales operan todas sobre el nombre ya normalizado. Nueva regresión unitaria
pura (`a_non_canonical_function_key_spelling_cannot_evade_the_global_shortcut_denylist`):
`alt+f04` se rechaza igual que `alt+f4`; `ctrl+alt+f004` se rechaza igual que el rango de
cambio de consola; `ctrl+f04` (combinación no excluida) se acepta y canonicaliza
correctamente a `ctrl+f4`; `canonical_key_name` normaliza `f04`→`f4` y deja `f13` sin
tocar (fuera del rango 1–12, para que `keysym_for_name` lo rechace como siempre).

### 2. Precondición de grupo de teclado activo

`get_keyboard_mapping` devuelve, para cada tecla, una fila de keysyms indexada por
posición de **grupo** y de **nivel de modificador** — la posición `row[0]` corresponde al
símbolo del grupo **base** (índice 0) del keymap, no necesariamente al grupo
**actualmente activo** en la sesión (p. ej. tras un cambio de distribución de teclado en
tiempo de ejecución). `keycode_for_unshifted_keysym` asumía implícitamente que ambos
coinciden siempre; si no coincidieran, podría resolver un keycode que, pulsado sin
modificadores en el estado real del teclado, produce un símbolo distinto al solicitado —
exactamente el tipo de ambigüedad que esta función existe para evitar. Nueva función
`active_group_is_base`, que consulta la extensión XKB (`xkb_use_extension` +
`xkb_get_state`) y compara el grupo efectivo actual contra `xkb::Group::M1` (grupo base).
`keycode_for_unshifted_keysym` ahora exige esta precondición antes de intentar cualquier
resolución; si la consulta XKB falla o el grupo activo no es el base, se rechaza con
`None` (y por tanto `resolve_combo` con `COMBINATION_UNSUPPORTED`) en vez de arriesgar una
resolución incorrecta. No se implementa síntesis de cambio de grupo ni de layouts — fuera
de alcance, como el resto de 1.2b. Nueva regresión Xvfb (`keysyms::xvfb_tests`) que
confirma el camino feliz: bajo la sesión Xvfb por defecto, de una única distribución sin
ningún cambio de grupo activo, `active_group_is_base` devuelve `Some(true)`, probando que
la nueva precondición no rompe ninguno de los casos ya cubiertos por el resto de la suite
`act_key_tests`. Forzar de forma fiable un grupo activo no-base (un segundo layout XKB
realmente conmutado) no es reproducible en este entorno Xvfb, así que el camino negativo
queda cubierto solo por el razonamiento de la implementación y por la regresión ya
existente de la ronda anterior (keysym disponible únicamente en una posición no base),
no por una prueba Xvfb dedicada — documentado aquí honestamente en vez de simular una
cobertura que no existe.

### Validación de esta ronda

- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`: limpio.
- Regresión completa Rust + Xvfb + cliente real de AIVOR CLI (24 pruebas): cero
  regresión sobre la ronda anterior.
- Sin cambios de alcance, sin rediseño — ambas correcciones son estrictamente internas
  a `keysyms.rs` (más la activación del feature `xkb` de `x11rb` en `Cargo.toml`,
  necesaria para la nueva consulta de grupo activo).

## Archivos de esta entrega

**Nuevo**: `src/keysyms.rs`, `tests/x11_key_fixture.py`, este documento.

**Modificados**: `src/capture/x11.rs` (`HeldEntry`/`HeldKind` generalizados,
`focus_is_within_bound_window`, `foreign_input_held_excluding_self`, `act_key`, seam de
pruebas `arm_mid_key_gate`/`test_key_checkpoint`, tests), `src/capture/mod.rs`
(dispatch de `Backend::act_key`), `src/server.rs` (`parse_keys`, handler `act_key`,
nuevos códigos de error, tests), `src/emergency.rs` (`discover_escape_keycode` delega en
`keysyms::keycode_for_keysym`, comportamiento sin cambios), `src/main.rs` (declara el
nuevo módulo), `docs/IPC-v1.md` (contrato normativo de `act_key`).

**Sin tocar**: cualquier fichero de `AIVOR_CLI/`, cualquier fichero de Runtime 2.2,
`docs/DRIVE-1-1.md` (registro histórico de 1.1a–1.1c), `THIRD_PARTY_NOTICES.md`. Sin
escritura de texto, scroll ni actuación AT-SPI.
