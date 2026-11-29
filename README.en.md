# wl_shimeji-rust

[Spanish version](README.md) · English version

A Rust port of the [wl_shimeji](https://github.com/CluelessCatBurger/wl_shimeji) mascot overlay for Wayland. It displays animated mascots (Shimeji-EE style) on the desktop in transparent layers and lets you interact with them: drag them, change their behavior, make them breed, or have them interact with windows.

The IPC protocol, configuration format and `.wlshm` prototype format are those of the original project, so the same files and clients work with this port. The internal implementation is new: there is no FFI to the C code, only native Rust crates.

![image](assets/image.png)

## Requirements

- Rust with edition 2021 (a recent stable toolchain is recommended) and Cargo.
- A Wayland compositor providing `wl_compositor`, `wl_shm`, `wl_subcompositor` and `zwlr_layer_shell_v1`. Optional, but used when available: `xdg-output`, `wp-fractional-scale-v1` and `wp-cursor-shape`.
- On KDE, optionally: the session D-Bus and KWin, for `kwinsupport`.
- On Umbriel, optionally: the compositor's IPC socket and `WINDOW_INTERACTIONS=true` for window interactions.

If the compositor does not provide `zwlr_layer_shell_v1`, the daemon starts but cannot create the overlay surfaces.

## Building and installing

```sh
# Binaries in target/release/
make                       # same as cargo build --release --workspace
make debug                 # debug profile in target/debug/

# Install into ~/.local by default (no root required)
make install
make install PREFIX=/usr   # or use DESTDIR for staged installs
make install OFFLINE=1     # adds --offline to Cargo
```

Three binaries are installed: `shimeji-overlayd`, `shimejictl` and `kwinsupport`. If a `systemd/` directory exists, `make install` also installs its user units into `$PREFIX/share/systemd/user/`.

You can also use Cargo directly:

```sh
cargo build --release --workspace
cargo test --workspace
```

## Usage

`shimejictl` connects to the daemon and starts it automatically if it is not running (the daemon stays alive while clients are connected).

```sh
shimejictl list                          # list available prototypes
shimejictl prototypes list -d            # show prototype details
shimejictl summon Cat                    # summon a mascot
shimejictl summon Cat -s                 # pick a position with a click
shimejictl summon Cat -e eDP-1 -x 200 -y 100
shimejictl mascot dismiss -a             # dismiss all mascots
shimejictl mascot dismiss -s -o          # select one and dismiss the others
shimejictl mascot set-behavior -s Fall
shimejictl environment list
shimejictl config list
shimejictl config set MASCOT_LIMIT 64
shimejictl stop                          # stop the daemon
```

Notes on the options:

- `-S` / `--socket` selects the socket; `-s` inside subcommands means `--select` (interactive selection), as in the original CLI.
- `--do-start` forces the daemon to start, while `--do-not-start` prevents it from starting.
- `config` also works without a daemon, editing the local file directly.
- `shimejictl convert <Shimeji-EE-instance> -O <directory>` converts Shimeji-EE mascots to `.wlshm` (it asks on stdin which prototypes to convert; `A` selects all). The output is a `WLPK` header followed by a TAR containing the JSON files and the QOI sprites. The resulting files can be loaded with `shimejictl prototypes import` or copied into the prototypes directory.

The daemon can also be launched directly:

```sh
shimeji-overlayd --help
shimeji-overlayd -se                     # spawn one mascot of each prototype
```

| Daemon option | Description |
| --- | --- |
| `-s`, `--socket-path` | IPC socket path |
| `-c`, `--config-file` | Configuration file |
| `-cd`, `--configuration-root` | Configuration root directory |
| `-pr`, `--prototypes-location` | Prototypes directory |
| `-pl`, `--plugins-location` | Plugins directory |
| `-cfd`, `--caller-fd` | Fd inherited from the CLI to keep the daemon alive |
| `-se`, `--spawn-everything` | Spawn one mascot of each prototype at startup |

### Default paths

| Resource | Path |
| --- | --- |
| IPC socket | `$XDG_RUNTIME_DIR/shimeji-overlayd.sock` |
| Configuration | `$HOME/.local/share/wl_shimeji/shimeji-overlayd.conf` |
| Prototypes | `$HOME/.local/share/wl_shimeji/shimejis/` |
| Umbriel backend | `$HOME/.config/wl_shimeji/umbriel-support.conf` |

All of them can be changed with the options above or with the global `shimejictl` options (`-S`, `-c`, `-C`).

### Configuration

The configuration file uses lowercase internal keys, for example:

```conf
dragging=true
breeding=true
ie_interactions=false
ie_throwing=false
mascot_limit=512
overlay_layer=overlay
```

The CLI and the IPC protocol use the 31 public uppercase keys (`DRAGGING`, `BREEDING`, `WINDOW_INTERACTIONS`, `MASCOT_LIMIT`, ...). `shimejictl config list` shows all available names and values.

### KDE (KWin)

`kwinsupport` is a standalone binary that exposes over D-Bus the same service, object path and interfaces as the original C plugin (`com.github.CluelessCatBurger.WlShimeji.KWinSupport` at `/`). It injects the JavaScript scripts from `crates/kwinsupport/scripts/` into KWin via `memfd` to move windows, activate them and restore them. No `*.so` needs to be loaded.

```sh
kwinsupport                 # registers on the session bus and waits for Ctrl-C
```

## Architecture

The workspace consists of 12 crates:

| Crate | Purpose |
| --- | --- |
| `common` | Shared constants, default paths and types |
| `wl-ipc` | IPC protocol codec (8-byte header, `SCM_RIGHTS`, messages) |
| `wl-config` | Keys, defaults and configuration file handling |
| `wl-expressions` | Compiler and VM for prototype expression bytecode |
| `wl-physics` | Collisions and borders, translated from `physics.c` |
| `wl-mascot` | Mascot model, QOI atlas and `.wlshm` prototype parser |
| `wl-actions` | Behavior selection, actions and per-tick physics |
| `wl-environment` | Native Wayland backend: outputs, layer surfaces, subsurfaces, pointer |
| `wl-umbriel` | Umbriel IPC client for window interactions (IE) |
| `shimeji-overlayd` | Daemon: main loop, IPC and shared state |
| `shimejictl` | CLI client and Shimeji-EE mascot converter |
| `kwinsupport` | D-Bus service for KWin |

The daemon connects to Wayland before accepting clients, keeps its state in a `Mutex` shared between the event loop and the IPC threads, and runs a simulation tick every 40 ms. Window changes are published from Umbriel or KWin as the geometry of the active window (IE); mascot actions request moves from the compositor through a channel.

## Development

```sh
make test      # cargo test --workspace
make check     # cargo check --workspace
make fmt       # check formatting (cargo fmt --all -- --check)
make clippy    # clippy with -D warnings
make clean     # cargo clean and remove build stamps
```

`make` uses a single build stamp so Cargo is not launched several times with `-j`. If an expected binary is missing even though the stamp is up to date, a rebuild is forced.

## License

GPL-2.0-or-later. See [LICENSE.md](LICENSE.md) for the full text.
