# Avisos de terceros

Aivor Ultra es un producto independiente. Freefall sirvió de referencia en la auditoría técnica. Vision 1 no incorpora archivos o fragmentos de Freefall. Vision 3 incorpora código MIT a partir del commit Freefall `8fc22dd0255aebf05d1aa777dd2920ebdcdd472a`. El aviso original completo está en [licenses/Freefall-MIT.txt](licenses/Freefall-MIT.txt).

| Origen Freefall | Adaptación |
|---|---|
| `clients/linux/src/pixels.rs` | `src/capture/pixels.rs`, conversión RGB y stride. |
| `clients/linux/src/x11.rs` | `src/capture/x11.rs`, lectura de drawable, formato y RandR. La asociación con una ventana por lanzamiento, los límites y la supervisión son de Ultra. |
| `clients/linux/src/atspi.rs`, `clients/linux/src/atspi_dbus.rs` | `src/capture/atspi.rs`, consulta de bus, PID, extents y estados. Ultra limita el catálogo de controles y omite lectura de valores y actuación. |

Las dependencias se fijan en `Cargo.lock`. Las directas de Vision 1 son `getrandom` (MIT OR Apache-2.0), `jpeg-encoder` ((MIT OR Apache-2.0) AND IJG), `libc` (MIT OR Apache-2.0), `serde_json` (MIT OR Apache-2.0) y `subtle` (BSD-3-Clause). Vision 3 añade x11rb (MIT OR Apache-2.0), zbus (MIT) y serde (MIT OR Apache-2.0). Sus distribuciones de Cargo contienen los avisos originales. Para distribuir un binario se debe incluir el inventario y los avisos aplicables también a las dependencias transitivas.
