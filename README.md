# Aivor Ultra · Vision 1

Servicio local de Aivor Ultra para validar observación visual y permisos en Linux. Esta versión sirve exclusivamente una imagen sintética determinista de 64 × 48 píxeles. Compila sin bibliotecas gráficas ni sesión de escritorio.

```sh
cargo build --locked
cargo test --locked
```

El ejecutable `target/debug/aivor-vision --socket /ruta/privada/vision.sock` recibe por stdin una línea de 64 dígitos hexadecimales generada con un CSPRNG. El operador conserva ese secreto fuera del proceso consumidor de imágenes. El [handbook](docs/HANDBOOK.md) incluye un ejemplo reproducible y las decisiones de implementación. El [contrato IPC v1](docs/IPC-v1.md) documenta cada mensaje y límite.
