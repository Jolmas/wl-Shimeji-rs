# wl_shimeji-rust

[English version](README.en.md) · Versión en español

Port a Rust del overlay de mascotas [wl_shimeji](https://github.com/CluelessCatBurger/wl_shimeji) para Wayland. Muestra mascotas animadas (estilo Shimeji-EE) sobre el escritorio en capas transparentes y permite interactuar con ellas: arrastrarlas, cambiar su comportamiento, hacerlas reproducirse o interactuar con ventanas.

El protocolo IPC, el formato de configuración y el formato de prototipos `.wlshm` son los del proyecto original, de forma que los mismos archivos y clientes funcionan con este port. La implementación interna es nueva: no hay FFI con el código C, sino crates Rust nativas.

![image](assets/image-2.png)

## Requisitos

- Rust con edición 2021 (se recomienda la toolchain estable reciente) y Cargo.
- Un compositor Wayland con `wl_compositor`, `wl_shm`, `wl_subcompositor` y `zwlr_layer_shell_v1`. Son opcionales, pero se usan si están disponibles: `xdg-output`, `wp-fractional-scale-v1` y `wp-cursor-shape`.
- Opcional, en KDE: D-Bus de sesión y KWin, para `kwinsupport`.
- Opcional, en Umbriel: socket IPC del compositor y `WINDOW_INTERACTIONS=true` para las interacciones con ventanas.

Si el compositor no ofrece `zwlr_layer_shell_v1`, el demonio arranca pero no puede crear las superficies del overlay.

## Compilación e instalación

```sh
# Binarios en target/release/
make                       # equivale a cargo build --release --workspace
make debug                 # perfil debug en target/debug/

# Instalación en ~/.local (por defecto, no necesita root)
make install
make install PREFIX=/usr   # o con DESTDIR para staged installs
make install OFFLINE=1     # añade --offline a Cargo
```

Se instalan tres binarios: `shimeji-overlayd`, `shimejictl` y `kwinsupport`. Si existe un directorio `systemd/`, `make install` también instala sus unidades de usuario en `$PREFIX/share/systemd/user/`.

También se puede usar Cargo directamente:

```sh
cargo build --release --workspace
cargo test --workspace
```

## Uso

`shimejictl` conecta con el demonio y lo arranca automáticamente si no está en ejecución (el daemon permanece vivo mientras haya clientes conectados).

```sh
shimejictl list                          # lista los prototipos disponibles
shimejictl prototypes list -d            # detalles de los prototipos
shimejictl summon Cat                    # invoca una mascota
shimejictl summon Cat -s                 # elige la posición haciendo clic
shimejictl summon Cat -e eDP-1 -x 200 -y 100
shimejictl mascot dismiss -a             # despide todas las mascotas
shimejictl mascot dismiss -s -o          # selecciona una y despide las demás
shimejictl mascot set-behavior -s Fall
shimejictl environment list
shimejictl config list
shimejictl config set MASCOT_LIMIT 64
shimejictl stop                          # detiene el daemon
```

Notas sobre las opciones:

- `-S` / `--socket` selecciona el socket; `-s` dentro de los subcomandos es `--select` (selección interactiva), como en el CLI original.
- `--do-start` fuerza el arranque del demonio y `--do-not-start` impide que se arranque.
- `config` funciona también sin demonio, editando el archivo local directamente.
- `shimejictl convert <instancia-Shimeji-EE> -O <directorio>` convierte mascotas Shimeji-EE a `.wlshm` (pide por stdin qué prototipos convertir; `A` selecciona todos). La salida es una cabecera `WLPK` seguida de un TAR con los JSON y los sprites en QOI. Los archivos resultantes se pueden cargar con `shimejictl prototypes import` o copiarse al directorio de prototipos.

El demonio también puede lanzarse directamente:

```sh
shimeji-overlayd --help
shimeji-overlayd -se                     # crea una mascota de cada prototipo
```

| Opción del daemon | Descripción |
| --- | --- |
| `-s`, `--socket-path` | Ruta del socket IPC |
| `-c`, `--config-file` | Archivo de configuración |
| `-cd`, `--configuration-root` | Raíz de configuración |
| `-pr`, `--prototypes-location` | Directorio de prototipos |
| `-pl`, `--plugins-location` | Directorio de plugins |
| `-cfd`, `--caller-fd` | Fd heredado por la CLI para mantener vivo el daemon |
| `-se`, `--spawn-everything` | Crea una mascota de cada prototipo al arrancar |

### Rutas por defecto

| Recurso | Ruta |
| --- | --- |
| Socket IPC | `$XDG_RUNTIME_DIR/shimeji-overlayd.sock` |
| Configuración | `$HOME/.local/share/wl_shimeji/shimeji-overlayd.conf` |
| Prototipos | `$HOME/.local/share/wl_shimeji/shimejis/` |
| Backend de Umbriel | `$HOME/.config/wl_shimeji/umbriel-support.conf` |

Todas se pueden cambiar con las opciones anteriores o con las opciones globales de `shimejictl` (`-S`, `-c`, `-C`).

### Configuración

El archivo de configuración usa claves internas en minúsculas, por ejemplo:

```conf
dragging=true
breeding=true
ie_interactions=false
ie_throwing=false
mascot_limit=512
overlay_layer=overlay
```

La CLI y el protocolo IPC usan las 31 claves públicas en mayúsculas (`DRAGGING`, `BREEDING`, `WINDOW_INTERACTIONS`, `MASCOT_LIMIT`, ...). `shimejictl config list` muestra todos los nombres y valores disponibles.

### KDE (KWin)

`kwinsupport` es un binario independiente que expone por D-Bus el mismo servicio, ruta e interfaces que el plugin C original (`com.github.CluelessCatBurger.WlShimeji.KWinSupport` en `/`). Inyecta en KWin los scripts JavaScript de `crates/kwinsupport/scripts/` mediante `memfd` para mover ventanas, activarlas y restaurarlas. No hace falta cargar ningún `*.so`.

```sh
kwinsupport                 # se registra en el bus de sesión y espera Ctrl-C
```

## Arquitectura

El workspace está formado por 12 crates:

| Crate | Función |
| --- | --- |
| `common` | Constantes, rutas por defecto y tipos compartidos |
| `wl-ipc` | Codec del protocolo IPC (cabecera de 8 bytes, `SCM_RIGHTS`, mensajes) |
| `wl-config` | Claves, valores por defecto y archivo de configuración |
| `wl-expressions` | Compilador y VM del bytecode de expresiones de los prototipos |
| `wl-physics` | Colisiones y bordes, traducción de `physics.c` |
| `wl-mascot` | Modelo de mascotas, atlas QOI y parser de prototipos `.wlshm` |
| `wl-actions` | Selección de comportamientos, acciones y física de cada tick |
| `wl-environment` | Backend Wayland nativo: outputs, layer surfaces, subsuperficies, puntero |
| `wl-umbriel` | Cliente IPC de Umbriel para interacciones con ventanas (IE) |
| `shimeji-overlayd` | Demonio: bucle principal, IPC y estado compartido |
| `shimejictl` | Cliente CLI y convertidor de mascotas Shimeji-EE |
| `kwinsupport` | Servicio D-Bus para KWin |

El demonio conecta con Wayland antes de aceptar clientes, mantiene el estado en un `Mutex` compartido entre el bucle de eventos y los hilos IPC, y ejecuta un tick de simulación cada 40 ms. Los cambios de ventana se publican desde Umbriel o KWin como geometría de la ventana activa (IE); las acciones de las mascotas solicitan movimientos al compositor a través de un canal.

## Desarrollo

```sh
make test      # cargo test --workspace
make check     # cargo check --workspace
make fmt       # comprueba el formato (cargo fmt --all -- --check)
make clippy    # clippy con -D warnings
make clean     # cargo clean y borra los sellos de compilación
```

`make` usa un único sello de compilación para no lanzar Cargo varias veces con `-j`. Si el binario esperado falta aunque el sello esté al día, se fuerza una reconstrucción.

## Licencia

GPL-2.0-or-later. Consulta [LICENSE.md](LICENSE.md) para el texto completo.
