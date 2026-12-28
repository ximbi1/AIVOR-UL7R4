# Drive 1.2a — Teclado y combinaciones (AIVOR UL7R4)

## Contexto

Drive 1.1 (a–c) está cerrado, mergeado en `main` y validado físicamente en una sesión
XFCE/X11 real (ver `docs/DRIVE-1-1.md`, sección "Validación física real"). `DRIVE-1-1.md`
queda como registro histórico de esa serie — este documento cubre, desde cero, el
teclado.

El roadmap original (congelado en el plan de Drive 1.1) agrupaba teclado y escritura de
texto en un único "Drive 1.1d". Tras revisión, se subdivide en entregas más pequeñas y
revisables por separado:

- **Drive 1.2a (cerrado, mergeado)**: pulsación de teclas individuales y combinaciones
  (atajos tipo Ctrl+C, Ctrl+Alt+K) — sin escritura de texto arbitrario.
- **Drive 1.2b (cerrado, mergeado)**: escritura de texto (`act_type`), que exige mapeo
  completo de keysyms del layout vigente y síntesis transitoria de Shift — superficie de
  riesgo distinta, deliberadamente separada de 1.2a.
- **Drive 2.1a**: compatibilidad IPC — AIVOR CLI tolera las capacidades de actuación
  reales de Ultra sin habilitar ninguna herramienta nueva.
- **Drive 2.1b**: primera herramienta nativa de actuación en AIVOR CLI y su política de
  autorización.
- **Drive 2.1c**: validación de percepción, acción y verificación con un modelo real.
- **Drive 1.2c (futura)**: scroll.
- **Drive 1.3 (futura)**: actuación semántica AT-SPI (`act_invoke`), con su propia
  revalidación de identidad de elemento.
- **Drive 2.2 (futura)**: bucle autónomo completo.

### Reordenación tras Drive 1.2b

El orden original seguía ampliando el actuador (1.2c → 1.3) antes de integrar nada de
eso con AIVOR CLI. Se decidió invertir ese orden: adelantar Drive 2.1 (a/b/c) —
compatibilidad IPC, primera herramienta real y validación con un modelo real — antes de
seguir ampliando la superficie del actuador con scroll (1.2c) y AT-SPI (1.3).
Motivación: descubrir cualquier problema de integración real (percepción, autorización,
verificación end-to-end con un modelo real) contra la superficie ya construida (clic,
movimiento, teclado, texto) antes de invertir más trabajo en ampliarla todavía más.
Ninguna entrega se elimina ni se renumera — solo cambia el ORDEN de ejecución.

Drive 2.1a es la primera entrega de esta serie en tocar `AIVOR_CLI/` — Drive 1.2c y 1.3,
cuando se retomen, seguirán sin tocarlo, igual que hasta ahora. Comportamiento por
defecto (Vision-only, sin `--enable-actuation`) intacto en todas las entregas.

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

# Drive 1.2b — Escritura de texto (`act_type`)

## Contexto

Drive 1.2a (`act_key`) está cerrado y mergeado: combinaciones de teclas cerradas
(`["ctrl","c"]`-style), resolución conservadora de keymap limitada a la posición base
(nivel 0, grupo base), sin ningún tipo de síntesis de modificador salvo los literalmente
nombrados en la combinación. El propio contrato de 1.2a ya anotaba que la escritura de
texto arbitrario, que exige mapear el layout vigente y sintetizar Shift de forma
transitoria, quedaba diferida a esta entrega.

El objetivo de 1.2b es `act_type`: escribir una cadena de texto carácter a carácter
contra la ventana vinculada, resolviendo cada carácter contra el layout **realmente
activo** (sin asumir ningún idioma ni layout concreto, sin modificar el keymap, sin
portapapeles), sintetizando Shift solo cuando ese carácter lo requiera, con la misma
disciplina de seguridad ya probada en `act_key` (foco, entrada ajena, retención nunca
silenciosa, cancelación cooperativa, parada de emergencia) aplicada por carácter en vez
de por combinación.

## Diseño

### 1. Resolución de caracteres según el layout activo

Los keysyms X11 para ASCII imprimible (`0x20`–`0x7e`) y Latin-1 Suplementario
(`0xa0`–`0xff`) son idénticos a su valor Unicode (`keysyms.rs::keysym_for_char`). Esto
cubre de forma nativa el alfabeto español y catalán básico (`ñ`/`Ñ`, `ç`/`Ç`, `¡`, `¿`,
`·`, etc.) sin ninguna tabla por idioma: cada carácter se traduce a su keysym por
igualdad numérica y se pregunta al keymap **real y vigente** (una única lectura
coherente, `KeymapSnapshot`, tomada una sola vez para toda la cadena) si existe una
tecla directa para él, en el nivel 0 (sin modificar) o el nivel 1 (con Shift) del grupo
base — nunca más allá. Ningún carácter fuera de ese rango Unicode se intenta siquiera.

### 2. Precondición de estado de teclado completo

Antes de resolver nada, `keysyms::keyboard_state_is_supported` exige, vía la extensión
XKB: el grupo activo es el grupo base (misma precondición que `act_key` ya exige para
`keycode_for_unshifted_keysym`), **y** ningún modificador está bloqueado o enganchado
(`locked_mods`/`latched_mods` a cero) — Bloq Mayús, por ejemplo, invertiría en silencio
qué nivel produce una pulsación sin que se pulse ningún Shift nuestro. Un estado no
soportado se **rechaza** (`KEYBOARD_STATE_UNSUPPORTED`), nunca se modifica ni se
compensa — este módulo no apaga el Bloq Mayús del usuario. La misma comprobación se
repite inmediatamente antes de CADA `Press` durante el envío (no solo una vez al
principio): si el estado cambia a mitad de cadena, se detiene el envío de caracteres
siguientes sin reparar nada.

### 3. Síntesis de Shift por carácter, nunca por toda la cadena

Cada carácter es autocontenido: si necesita Shift, se pulsa Shift, se pulsa la tecla, se
suelta la tecla, se suelta Shift, y `held` queda vacío otra vez antes de pasar al
siguiente carácter — a diferencia de `act_key`, donde todo el combo se retiene a la vez
porque esa es su semántica. Esto acota el daño de cualquier interrupción a, como mucho,
un carácter a medio enviar.

Un indicador acumulativo `any_press_sent` (no `held.is_empty()`, que `act_key` sí puede
usar porque mantiene el combo entero retenido) recuerda si YA se envió algún evento
físico en toda la operación, no solo en el carácter en curso — un carácter que se
completó y liberó limpiamente sigue dejando `any_press_sent = true`, porque el texto
quedó parcialmente escrito de verdad. Cualquier interrupción posterior reporta
`physical_effect: any_press_sent`, nunca `false` solo porque `held` esté vacío en ese
instante.

### 4. Revalidación antes de cada `Press`

Dentro de un mismo carácter, si hace falta Shift, se revalida cancelación + foco +
entrada ajena + estado de teclado inmediatamente antes del `Press` de Shift, y de nuevo
las CUATRO comprobaciones completas (no solo cancelación) inmediatamente antes del
`Press` del carácter — mismo nivel de paranoia que `act_click` ya aplica ante su propio
evento irreversible. La liberación defensiva nunca depende de que estas comprobaciones
pasen.

### 5. Límite de longitud y de duración

`MAX_TYPE_LEN = 64` caracteres. `actuate()` ya impone un presupuesto fijo de
`wire::IO_TIMEOUT - 150ms` (≈2.85 s) para todo el worker; no se introduce ningún
temporizador nuevo ni se amplía ese presupuesto. Una prueba Xvfb de temporización
(`the_longest_admitted_string_completes_well_within_the_actuation_deadline`) confirma
que el caso más caro (64 caracteres, todos en mayúsculas) completa muy por debajo de ese
margen. Cadena vacía o de tipo incorrecto rechazada a nivel de cable
(`server.rs::parse_text`); longitud en caracteres, dead-keys, AltGr y estado de teclado
son responsabilidad de `keysyms::resolve_text`, nunca del nivel de cable.

### 6. Limitación honesta de caracteres soportados

**No soportado en esta entrega, verificado y documentado explícitamente, nunca
simulado:**

- **Secuencias de tecla muerta.** Bajo el layout español real `es` (`setxkbmap -layout
  es`), `ñ`/`Ñ` tienen tecla directa (no son dead-key), pero los acentos `á/é/í/ó/ú` SÍ
  lo son (`dead_acute` + vocal) — confirmado leyendo
  `/usr/share/X11/xkb/symbols/es` y con la regresión Xvfb
  `spanish_es_layout_types_n_tilde_directly_and_rejects_a_dead_key_accent`. Un carácter
  así se rechaza con `TEXT_UNSUPPORTED` para la cadena ENTERA, antes de escribir nada —
  no se implementa composición de dead-keys (exigiría mantener estado entre dos
  pulsaciones y confiar en que el IM del cliente las combine, fuera de alcance).
- **AltGr / nivel 3.** Nunca se mira más allá del nivel 1 (Shift) del grupo base.
- **Identificador de layout verificado, no asumido.** El catalán **no** es un layout
  XKB de nivel superior — `ca` es Canadá. Catalán es una VARIANTE del layout español
  (`setxkbmap -layout es -variant cat`, identificador efectivo `es(cat)`), confirmado
  con `setxkbmap -query` / `localectl list-x11-keymap-variants es` y ejercitado
  literalmente así en la regresión
  `catalan_es_cat_variant_types_c_cedilla_and_inverted_punctuation_directly`. Bajo
  `es(cat)`, `ç`/`Ç` y la puntuación invertida `¡`/`¿` resuelven directamente (heredados
  de `es(basic)`); las vocales acentuadas heredan la misma limitación de dead-key que
  "es" puro.
- **Cambio de estado a mitad de escritura.** Un cambio de grupo/layout o un
  bloqueo/enganche de modificador (Bloq Mayús) detectado entre dos caracteres detiene el
  envío de los restantes, clasificando el resultado con el mismo `any_press_sent`
  acumulativo del punto 3 — nunca se repara el estado ni se reintenta automáticamente.
  Forzar un cambio de GRUPO real y reproducible bajo Xvfb no es viable (misma limitación
  ya documentada para `active_group_is_base` en la ronda 3 de Drive 1.2a); se usa el
  Bloq Mayús como proxy real y reproducible para "el estado cambió a mitad de cadena"
  (`a_keyboard_state_change_mid_string_stops_further_characters`).
- El subconjunto exacto soportado depende del layout real configurado en la sesión X11
  de destino, no de un idioma asumido — comportamiento intencional, no una limitación
  oculta.

## Validación

- **Unitario puro** (`keysyms::tests`): `keysym_for_char` cubre las fronteras exactas de
  ambos rangos admitidos; `validate_text_length` (vacía, exactamente en el límite, uno
  por encima); `lookup_in_snapshot` (nivel 0, nivel 1, ausente, no confundido con un
  nivel posterior) sobre una instantánea sintética, sin conexión.
- **Xvfb real** (`capture::x11::xvfb_tests::act_type_tests`), nuevo fixture
  `tests/x11_type_fixture.py` (un `Gtk.Entry` real, observando su contenido
  carácter a carácter vía la señal `changed`, no un contador booleano): cadena mixta
  minúsculas/mayúsculas/dígitos/espacio con contenido final verificado; `ñ`/`Ñ` bajo
  "es" real y rechazo de `á` (dead-key); `ç`/`Ç`/`¡`/`¿` bajo "es(cat)" real; foco no
  verificable antes de enviar nada; pérdida de foco a mitad de cadena con revalidación
  antes de CADA Press (incluida la tecla tras Shift); cancelación tras varios
  caracteres ya completados con `physical_effect` acumulativo correcto y prefijo exacto
  sin duplicados; entrada ajena físicamente retenida; fallo de liberación →
  `ACTION_UNCERTAIN` confirmado con `QueryKeymap` real; parada de emergencia libera una
  tecla retenida por `act_type` igual que una de `act_key`; Bloq Mayús bloqueado
  rechazado antes de enviar nada; cambio de estado a mitad de cadena detiene los
  caracteres restantes; la cadena más larga admitida (64 caracteres, todo Shift) completa
  con margen dentro del presupuesto de `actuate()`.
- **Dispatcher** (`server.rs`): `act_type_requires_an_active_actuation_ticket`,
  `act_type_rejects_malformed_text_at_the_wire_level`, extensión de
  `act_ops_refuse_physical_availability_by_default_even_with_every_other_condition_met`.
- **Regresión completa**: `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D
  warnings`, `cargo test --locked` (121 pruebas no-Xvfb), Xvfb completo
  (`--test-threads=1`, 121 pruebas), y las 24 pruebas reales de AIVOR CLI — cero
  regresión sobre Drive 1.2a.

## Segunda ronda de correcciones tras revisión del PR #6 (antes de mergear)

Dos correcciones localizadas sobre el commit `83b0437`, sin ampliar el alcance de 1.2b.

### 1. Detección de cambios de keymap durante `act_type`, no solo del estado XKB

`resolve_text` capturaba el keymap una única vez (correcto), pero `type_press` solo
revalidaba el estado XKB (grupo activo + modificadores bloqueados/enganchados) antes de
cada `Press` — nunca si el propio KEYMAP había cambiado mediante
`ChangeKeyboardMapping` entre dos caracteres, incluso con el grupo y el estado de
bloqueo exactamente iguales. En ese caso, cada keycode ya resuelto podía dejar de
significar lo que significaba cuando se resolvió, sin que ninguna comprobación existente
lo detectara. `resolve_text` ahora devuelve también la instantánea (`KeymapSnapshot`)
que usó, y `type_press` la compara contra una lectura fresca del keymap
(`keysyms::keymap_matches_live`) inmediatamente antes de cada `Press`, exactamente con
la misma disciplina que ya aplica a foco, entrada ajena y estado XKB. Un cambio
detectado detiene el envío de caracteres restantes y se clasifica con el mismo
`any_press_sent` acumulativo de la primera ronda — nuevo código de error
`KEYMAP_CHANGED`. Nueva regresión Xvfb real que remapea un keycode NO relacionado con
los caracteres en curso (`z`, mientras se escribe `"ab"`) a mitad de cadena, mediante el
seam `arm_mid_type_gate` ya existente, y restaura el keymap original al terminar —
demuestra que la comprobación compara el keymap completo, no solo lo que el carácter en
curso necesitaba.

### 2. Verificación directa y real de `Shift_L`

La resolución de `shift_keycode` encontraba `Shift_L` en el keymap pero descartaba el
booleano `needs_shift` que la propia búsqueda devuelve — si `Shift_L` solo estuviera
disponible en el nivel 1 de su propia tecla (producirlo exigiría ya tener Shift
pulsado, circular), se aceptaba igualmente. Además, una coincidencia de KEYSYM por sí
sola nunca prueba que el servidor X trate esa tecla como el modificador Shift de
verdad. Ahora se exige explícitamente: (a) `Shift_L` resuelve en el **nivel 0** de su
fila, nunca el 1; y (b) el keycode resuelto está confirmado, vía `GetModifierMapping`,
como perteneciente al grupo de modificador `Shift` del servidor — nueva función
`keycode_is_shift_modifier`. Cualquiera de las dos condiciones que falle rechaza la
cadena entera (`TEXT_UNSUPPORTED`) antes de enviar nada. Nuevas regresiones Xvfb:
`keycode_is_shift_modifier` confirma la tecla Shift real y rechaza una tecla ordinaria;
y un remapeo real que mueve `Shift_L` al nivel 1 de su propia tecla confirma que
`resolve_text` lo rechaza en vez de arriesgarse, restaurando el mapeo original después.

### Limitación documentada: Bloq Num

`keyboard_state_is_supported` rechaza cualquier modificador bloqueado o enganchado sin
distinguir cuál — esto incluye Bloq Num, que muchos teclados reales activan por defecto
al arrancar y que no tiene ninguna relación con qué nivel produce una letra o símbolo.
No existe una forma fiable, a nivel de protocolo, de distinguir "un bloqueo que importa
para la resolución de texto" de "uno que no" sin introducir suposiciones específicas
sobre nombres de modificadores concretos — exactamente el tipo de suposición que este
módulo evita deliberadamente en el resto de su diseño (ver `keysym_for_char`). Se
mantiene, por ahora, el comportamiento conservador: `act_type` se rehúsa con
`KEYBOARD_STATE_UNSUPPORTED` mientras Bloq Num esté activo, sin modificar nunca el
estado del usuario para evitarlo. Revisar en una futura entrega si conviene distinguir
modificadores irrelevantes para la resolución de texto.

### Validación de esta ronda

- Presupuesto de 64 caracteres revalidado tras ambos cambios (comprobaciones
  adicionales por `Press`): sigue completando muy por debajo del margen de `actuate()`.
  Sin ampliar `wire::IO_TIMEOUT`.
- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`: limpio.
- Regresión completa Rust + Xvfb (124 pruebas) + cliente real de AIVOR CLI (24 pruebas):
  cero regresión sobre la primera versión de esta entrega.
- Sin cambios de alcance, sin composición Unicode ni dead-keys, sin cambios en
  `AIVOR_CLI/` ni Runtime 2.2 — ambas correcciones son estrictamente internas a
  `keysyms.rs`/`capture/x11.rs`.

## Tercera ronda de correcciones tras revisión del PR #6 (antes de mergear)

Dos ajustes localizados sobre el commit `6bdc603`, sin ampliar el alcance de 1.2b.

### 1. `GetModifierMapping` pasa a formar parte de la instantánea revalidada

La detección de cambio de keymap (ronda 2) comparaba keysyms, y la verificación de
`Shift_L` (también ronda 2) consultaba `GetModifierMapping` por separado, en el momento
de resolver — pero esa segunda consulta nunca se repetía junto al resto de
comprobaciones antes de cada `Press`. Un cambio de asignación de modificadores
(`SetModifierMapping`) a mitad de escritura, que reasignara qué keycode es Shift sin
tocar ni un solo keysym, habría pasado completamente inadvertido. `KeymapSnapshot` ahora
incluye también `modifier_keycodes` (la lista cruda de `GetModifierMapping`), capturada
en la MISMA lectura coherente que ya tomaba los keysyms; `keymap_matches_live` (ya usada
por `type_press` antes de cada `Press`) compara ambos campos a la vez, así que un cambio
de asignación de modificadores se detiene y se clasifica exactamente igual que un
cambio de keysyms. `keycode_is_shift_modifier` pasó de ser una función con conexión
propia a un método de `KeymapSnapshot` que opera sobre sus propios datos ya capturados —
una sola lectura coherente para keysyms y modificadores, no dos. Presupuesto de 64
caracteres revalidado sin cambios de comportamiento (la comprobación ya viajaba junto al
resto en cada `Press`; ahora simplemente compara un campo más del mismo snapshot, sin
ronda de red adicional). Sin ampliar `wire::IO_TIMEOUT`.

### 2. Restauración segura ante pánico en las pruebas que remapean teclas

Las regresiones de la ronda 2 que remapean `z` (detección de cambio de keymap) y
`Shift_L` (verificación de modificador) restauraban el mapeo original con código manual
al final de la prueba — si una aserción intermedia fallaba, el `panic!` saltaba
directamente por encima de esa restauración, dejando el keymap real contaminado para
cualquier otra prueba Xvfb que compartiera el mismo proceso después. Nuevo tipo
`RestoreKeycodeRow` (duplicado localmente en `keysyms.rs` y `capture/x11.rs`, mismo
patrón ya establecido para pequeños helpers de prueba como `set_focus`): captura la fila
ORIGINAL completa de un keycode —su anchura (`keysyms_per_keycode`) y todos sus
keysyms, nunca asumidos como 1— y la restaura en su `Drop`, que Rust ejecuta durante el
unwind de un pánico exactamente igual que en un retorno normal. Ambas pruebas ahora usan
este guard; ninguna otra prueba se tocó (la regresión de Drive 1.2a que también remapea
`z`, de una ronda anterior ya revisada y mergeada, queda fuera de este ajuste).

### Validación de esta ronda

- Presupuesto de 64 caracteres revalidado: sigue completando muy por debajo del margen
  de `actuate()`. Sin ampliar `wire::IO_TIMEOUT`.
- `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`: limpio.
- Regresión completa Rust + Xvfb (124 pruebas) + cliente real de AIVOR CLI (24 pruebas):
  cero regresión sobre la ronda anterior.
- Sin cambios de alcance, sin composición Unicode ni dead-keys, sin cambios en
  `AIVOR_CLI/` ni Runtime 2.2 — ambos ajustes son estrictamente internos a
  `keysyms.rs`/`capture/x11.rs` (el segundo, solo en código de pruebas).

## Archivos de esta entrega

**Nuevo**: `tests/x11_type_fixture.py`.

**Modificados**: `src/keysyms.rs` (`keysym_for_char`, `KeymapSnapshot` —ahora incluye
`modifier_keycodes` y el método `keycode_is_shift_modifier`—, `read_keymap_snapshot`,
`lookup_in_snapshot`, `keyboard_state_is_supported`, `keymap_matches_live`,
`MAX_TYPE_LEN`, `resolve_text`, `RestoreKeycodeRow` en pruebas, tests),
`src/capture/x11.rs` (`act_type`, `type_press`, seam
`arm_mid_type_gate`/`test_type_checkpoint`, `Fixture::next_text`, `RestoreKeycodeRow`
en pruebas, tests), `src/capture/mod.rs` (dispatch `Backend::act_type`), `src/server.rs`
(`parse_text`, handler `act_type`, nuevos códigos de error `TEXT_UNSUPPORTED`/
`KEYBOARD_STATE_UNSUPPORTED`/`KEYMAP_CHANGED`, tests), `docs/IPC-v1.md` (contrato
normativo de `act_type`).

**Sin tocar**: cualquier fichero de `AIVOR_CLI/`, cualquier fichero de Runtime 2.2,
`src/emergency.rs` (ya cubre `held` de forma agnóstica al tipo), el mecanismo de
autorización/ticket (`act_grant` ya existente), `act_key`/`act_click`/`act_move`
(ningún cambio de comportamiento). Sin portapapeles, remapeo de teclado, dead-keys,
AltGr, scroll ni actuación AT-SPI.
