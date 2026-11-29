//! `shimeji-overlayd`: demonio Wayland del port Rust.
//!
//! Mantiene el protocolo IPC, las rutas por defecto y el formato de
//! configuración del original. La estructura interna (hilos, estado compartido,
//! Wayland nativo) es propia del port.

mod ipc;
mod state;
mod transport;

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use wl_environment::WaylandEvent;
use wl_ipc::{Message, ObjectType};
use wl_mascot::model::Mascot;

use state::{DaemonState, SharedClients, SharedState};

#[derive(Debug, Default)]
struct Args {
    socket: Option<String>,
    config_root: Option<PathBuf>,
    config_file: Option<PathBuf>,
    prototypes_location: Option<PathBuf>,
    plugins_location: Option<PathBuf>,
    caller_fd: Option<RawFd>,
    spawn_everything: bool,
    version: bool,
    help: bool,
}

type RawFd = i32;

fn parse_args() -> Args {
    let mut args = Args::default();
    let argv: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < argv.len() {
        let arg = argv[i].as_str();
        let next = || argv.get(i + 1).cloned().unwrap_or_default();
        match arg {
            "-s" | "--socket-path" => {
                args.socket = Some(next());
                i += 1;
            }
            "-cd" | "--configuration-root" => {
                args.config_root = Some(PathBuf::from(next()));
                i += 1;
            }
            "-c" | "--config-file" => {
                args.config_file = Some(PathBuf::from(next()));
                i += 1;
            }
            "-pr" | "--prototypes-location" => {
                args.prototypes_location = Some(PathBuf::from(next()));
                i += 1;
            }
            "-pl" | "--plugins-location" => {
                args.plugins_location = Some(PathBuf::from(next()));
                i += 1;
            }
            "-cfd" | "--caller-fd" => {
                args.caller_fd = next().parse().ok();
                i += 1;
            }
            "-se" | "--spawn-everything" => args.spawn_everything = true,
            "-v" | "--version" => args.version = true,
            "-h" | "--help" => args.help = true,
            _ => {
                if arg.starts_with('-') {
                    eprintln!("Error: unknown argument {arg}");
                }
            }
        }
        i += 1;
    }
    args
}

/// Si el socket ya está activo, el nuevo proceso se comporta como cliente para
/// mantener el daemon original vivo, igual que hace el C con `caller-fd`.
fn attach_to_running(socket: &std::path::Path) -> Result<()> {
    use wl_ipc::{Message as M, Packet};
    let client = transport::Seqpacket::connect(socket)?;
    let mut hello = Packet::new(wl_ipc::op::CLIENT_HELLO, 0);
    let mut w = wl_ipc::Writer::new();
    w.u64(wl_ipc::PROTOCOL_VERSION);
    hello.payload = w.finish();
    client.send(&hello.encode())?;
    let mut buf = [0u8; 65_536];
    loop {
        let received = client.recv(&mut buf)?;
        if received == 0 {
            break;
        }
        let packet = Packet::decode(&buf[..received])?;
        if let Ok(M::StartSession) = M::from_packet(&packet) {
            log::info!("Conectado a un daemon ya en ejecución");
        }
        if let Ok(M::Disconnect) = M::from_packet(&packet) {
            break;
        }
    }
    Ok(())
}

fn options_from(config: &wl_config::Config) -> wl_actions::Options {
    let get = |key: &str, default: bool| {
        config
            .get(key)
            .map(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
            .unwrap_or(default)
    };
    wl_actions::Options {
        dragging: get("DRAGGING", true),
        breeding: get("BREEDING", true),
        window_interactions: get("WINDOW_INTERACTIONS", false),
        window_throwing: get("WINDOW_THROWING", false),
        affordances: get("AFFORDANCES", true),
        dismiss_animations: get("DISMISS_ANIMATIONS", true),
        mascot_limit: config
            .get("MASCOT_LIMIT")
            .and_then(|v| v.parse().ok())
            .unwrap_or(512),
    }
}

/// Tabla de globales en el orden de `globals_n_funcs` del C. Los valores
/// dependientes del entorno los resuelve `wl_actions` por nombre.
fn globals(state: &DaemonState) -> Vec<f32> {
    let mut globals = wl_expressions::vm::math_globals();
    globals[76] = state.mascots.len() as f32; // mascot.count
    globals[77] = wl_mascot::model::MASCOT_TOTAL_COUNT.load(Ordering::Relaxed) as f32;
    // `mascot.environment.activeie.*` (índices 64..=70 del C). Son
    // coordenadas globales; `wl_actions` los re-localiza por salida al
    // construir los valores de `symtab_g`.
    let (left, top, right, bottom, width, height, visible) = match state.active_ie {
        Some(ie) => (
            ie.x as f32,
            ie.y as f32,
            ie.x.saturating_add(ie.width) as f32,
            ie.y.saturating_add(ie.height) as f32,
            ie.width as f32,
            ie.height as f32,
            1.0,
        ),
        None => (0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0),
    };
    globals[64] = right;
    globals[65] = left;
    globals[66] = top;
    globals[67] = bottom;
    globals[68] = width;
    globals[69] = height;
    globals[70] = visible;
    globals
}

/// Publica en el estado compartido la geometría IE que observó el backend.
fn publish_ie_snapshot(state: &SharedState, snapshot: wl_umbriel::IeSnapshot) {
    if !snapshot.changed {
        return;
    }
    let mut state = state.lock().unwrap();
    if state.active_ie != snapshot.active_ie || state.ie_workarea != snapshot.workarea {
        log::debug!(
            "IE de Umbriel actualizada: {:?} (área útil {:?})",
            snapshot.active_ie,
            snapshot.workarea
        );
        state.active_ie = snapshot.active_ie;
        state.ie_workarea = snapshot.workarea;
    }
}

fn tick_all(state: &SharedState, clients: &SharedClients) {
    let mut state = state.lock().unwrap();
    state.tick += 1;
    let tick = state.tick;
    let options = options_from(&state.config);
    let globals = globals(&state);
    let active_ie = state.active_ie;
    let ie_workarea = state.ie_workarea;
    let ie_sender = state.ie_commands.clone();
    let snapshot: Vec<wl_actions::MascotSnapshot> = state
        .mascots
        .values()
        .map(|m| wl_actions::MascotSnapshot {
            id: m.id,
            x: m.x(),
            y: m.y(),
            prototype: m.prototype.name.clone(),
            affordance: m.current_affordance.clone(),
            dragged: m.dragged,
        })
        .collect();
    let screens: std::collections::HashMap<u32, common::Rect> =
        state.environments.iter().map(|e| (e.id, e.rect)).collect();
    let ids: Vec<u32> = state.mascots.keys().copied().collect();
    let mut to_remove = Vec::new();
    let mut to_transform = Vec::new();
    let mut to_spawn = Vec::new();
    for id in ids {
        let env_id = state
            .mascots
            .get(&id)
            .map(|m| m.environment_id)
            .unwrap_or(0);
        let pointer = state.pointer.get(&env_id).copied();
        let Some(mascot) = state.mascots.get_mut(&id) else {
            continue;
        };
        let screen = screens
            .get(&mascot.environment_id)
            .copied()
            .unwrap_or(common::Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            });
        let ctx = wl_actions::TickContext {
            tick,
            screen,
            globals: &globals,
            others: snapshot.clone(),
            options: &options,
            pointer_x: pointer.map(|p| p.0).unwrap_or(mascot.pointer_x),
            pointer_y: pointer.map(|p| p.1).unwrap_or(mascot.pointer_y),
            active_ie,
            ie_workarea,
            ie_commands: ie_sender.as_ref(),
        };
        let result = wl_actions::tick_mascot(mascot, &ctx);
        match result {
            wl_actions::TickResult::Dispose => to_remove.push(id),
            wl_actions::TickResult::Transform(target) => {
                let old = mascot.clone();
                to_transform.push((target, old.x(), old.y(), old.environment_id));
                to_remove.push(id);
            }
            wl_actions::TickResult::Clone | wl_actions::TickResult::CloneAndNext => {
                let prototype = mascot.prototype.clone();
                let x = mascot.x();
                let y = mascot.y();
                let env = mascot.environment_id;
                to_spawn.push((prototype, x, y, env));
            }
            _ => {}
        }
    }
    for (target, x, y, env) in to_transform {
        if let Some(prototype) = state.prototypes.get(&target) {
            to_spawn.push((prototype, x, y, env));
        }
    }
    for id in to_remove {
        state.mascots.remove(&id);
        ipc::broadcast(
            clients,
            &Message::MascotDisposed,
            wl_ipc::tagged(id, ObjectType::Mascot),
            None,
        );
    }
    for (prototype, x, y, env) in to_spawn {
        let behavior = prototype.behavior("Fall");
        let mascot = Mascot::new(
            prototype.clone(),
            behavior,
            x,
            y,
            0.0,
            0.0,
            0.5,
            1.0,
            1.0,
            true,
            env,
        );
        let message = Message::EnvironmentMascot {
            mascot_id: wl_ipc::tagged(mascot.id, ObjectType::Mascot),
            prototype_id: wl_ipc::tagged(prototype.id, ObjectType::Prototype),
        };
        state.mascots.insert(mascot.id, mascot);
        ipc::broadcast(
            clients,
            &message,
            wl_ipc::tagged(env, ObjectType::Environment),
            None,
        );
    }
}

/// `(id de mascota, origen renderizado, coordenadas locales al sprite)`.
type MascotHit = (u32, (i32, i32), (i32, i32));

/// Mascotas que tenían superficie en el frame anterior y ya no están en el
/// estado. Se usa para ocultar las subsuperficies de mascotas descartadas.
fn vanished_mascots(
    rendered: &HashSet<(u32, u32)>,
    current: &HashSet<(u32, u32)>,
) -> Vec<(u32, u32)> {
    rendered.difference(current).copied().collect()
}

/// Busca la mascota bajo `(x, y)` en coordenadas de salida. Devuelve su id,
/// el origen renderizado y las coordenadas locales al sprite (píxeles de buffer),
/// que es lo que esperan los hotspots. El hit-test usa la caja opaca del sprite
/// y la misma posición de renderizado que `wl_environment`.
fn mascot_at(state: &DaemonState, output: u32, x: i32, y: i32) -> Option<MascotHit> {
    let screen = state.environments.iter().find(|e| e.id == output)?;
    let scale = if screen.scale > 0.0 {
        screen.scale
    } else {
        1.0
    };
    for mascot in state.mascots.values() {
        if mascot.environment_id != output {
            continue;
        }
        let Some(sprite) = mascot.sprite() else {
            continue;
        };
        let Some((rx, ry)) = mascot.render_position(screen.rect.height, scale) else {
            continue;
        };
        let ireg = sprite.input_region;
        if ireg.width <= 0 || ireg.height <= 0 {
            continue;
        }
        let ix = rx + (ireg.x as f32 / scale).round() as i32;
        let iy = ry + (ireg.y as f32 / scale).round() as i32;
        let iw = (ireg.width as f32 / scale).round() as i32;
        let ih = (ireg.height as f32 / scale).round() as i32;
        if x >= ix && x < ix + iw && y >= iy && y < iy + ih {
            let local_x = ((x - rx) as f32 * scale).round() as i32;
            let local_y = ((y - ry) as f32 * scale).round() as i32;
            return Some((mascot.id, (rx, ry), (local_x, local_y)));
        }
    }
    None
}

fn on_wayland_event(
    state: &SharedState,
    clients: &SharedClients,
    outputs: &[wl_environment::Environment],
    event: WaylandEvent,
) {
    match event {
        WaylandEvent::Pointer { x, y, output } => {
            let mut state = state.lock().unwrap();
            state.pointer.insert(output, (x, y));
            if let Some((id, dx, dy)) = state.drag_target.get(&output).copied() {
                let screen = state.environments.iter().find(|e| e.id == output).cloned();
                if let (Some(mascot), Some(screen)) = (state.mascots.get_mut(&id), screen) {
                    let scale = if screen.scale > 0.0 {
                        screen.scale
                    } else {
                        1.0
                    };
                    // Conserva el punto exacto por el que se agarró la mascota:
                    // convierte el objetivo de pantalla a coordenadas del modelo.
                    if let Some((rx, ry)) = mascot.render_position(screen.rect.height, scale) {
                        let anchor_dx = rx - mascot.x();
                        let anchor_dy = ry - (screen.rect.height - mascot.y());
                        let target_rx = x - dx;
                        let target_ry = y - dy;
                        mascot.set_x(target_rx - anchor_dx);
                        mascot.set_y(screen.rect.height - target_ry + anchor_dy);
                    }
                }
            }
        }
        WaylandEvent::Button {
            button,
            pressed,
            output,
        } => {
            let (x, y) = state
                .lock()
                .unwrap()
                .pointer
                .get(&output)
                .copied()
                .unwrap_or((0, 0));
            log::debug!("button button={button} pressed={pressed} output={output} at ({x},{y})");
            // El C completa la selección sólo con el botón primario y al
            // pulsar (no al soltar), y envía la mascota bajo el cursor.
            if pressed && button == 0 {
                let hit = {
                    let state = state.lock().unwrap();
                    mascot_at(&state, output, x, y).map(|(id, _, _)| id)
                };
                log::debug!("selection click on output {output} at ({x},{y}), mascot={hit:?}");
                ipc::complete_selection(state, clients, output, x as u32, y as u32, hit);
            }
            let mut state = state.lock().unwrap();
            let dragging = options_from(&state.config).dragging;
            if pressed {
                let Some((id, origin, local)) = mascot_at(&state, output, x, y) else {
                    return;
                };
                if !dragging {
                    return;
                }
                let mascot = state.mascots.get_mut(&id).unwrap();
                // Los hotspots tienen prioridad sobre el arrastre, como en el C.
                if !wl_actions::hotspot_click(mascot, local.0, local.1, button)
                    && button == 0
                    && wl_actions::drag_start(mascot, x, y)
                {
                    state
                        .drag_target
                        .insert(output, (id, x - origin.0, y - origin.1));
                }
            } else if let Some((id, _, _)) = state.drag_target.remove(&output) {
                if let Some(mascot) = state.mascots.get_mut(&id) {
                    // Como en `mascot_on_pointer_button` del C, soltar tras
                    // arrastrar lanza la mascota con el delta del puntero.
                    let dx = x - mascot.pointer_x;
                    let dy = y - mascot.pointer_y;
                    wl_actions::drag_end(mascot, true, dx, dy);
                }
            }
        }
        WaylandEvent::OutputsChanged => {
            let outputs: Vec<_> = outputs.to_vec();
            let mut state = state.lock().unwrap();
            let old_ids: Vec<u32> = state.environments.iter().map(|e| e.id).collect();
            let new_ids: Vec<u32> = outputs.iter().map(|e| e.id).collect();
            for id in old_ids.iter().filter(|id| !new_ids.contains(id)) {
                ipc::broadcast(
                    clients,
                    &Message::EnvironmentWithdrawn,
                    wl_ipc::tagged(*id, ObjectType::Environment),
                    None,
                );
            }
            state.environments = outputs;
            for env in &state.environments {
                let announcement = wl_ipc::EnvironmentAnnouncement {
                    id: wl_ipc::tagged(env.id, ObjectType::Environment),
                    name: env.name.clone(),
                    description: String::new(),
                    x: env.rect.x.max(0) as u32,
                    y: env.rect.y.max(0) as u32,
                    width: env.rect.width.max(0) as u32,
                    height: env.rect.height.max(0) as u32,
                    scale: env.scale,
                };
                ipc::broadcast(
                    clients,
                    &Message::EnvironmentChanged(announcement),
                    wl_ipc::tagged(env.id, ObjectType::Environment),
                    None,
                );
            }
        }
        WaylandEvent::Close => {
            state.lock().unwrap().stop = true;
        }
    }
}

fn spawn_everything(state: &SharedState, clients: &SharedClients) {
    let mut new_mascots = Vec::new();
    {
        let state = state.lock().unwrap();
        let Some(env) = state.environments.first().cloned() else {
            return;
        };
        let prototypes: Vec<_> = state.prototypes.iter().cloned().collect();
        for prototype in prototypes {
            let behavior = prototype.behavior("Fall");
            let mascot = Mascot::new(
                prototype.clone(),
                behavior,
                env.rect.width / 2,
                env.rect.height / 4,
                0.0,
                0.0,
                0.5,
                1.0,
                1.0,
                true,
                env.id,
            );
            let message = Message::EnvironmentMascot {
                mascot_id: wl_ipc::tagged(mascot.id, ObjectType::Mascot),
                prototype_id: wl_ipc::tagged(prototype.id, ObjectType::Prototype),
            };
            let env_tag = wl_ipc::tagged(env.id, ObjectType::Environment);
            ipc::broadcast(clients, &message, env_tag, None);
            new_mascots.push(mascot);
        }
    }
    let mut state = state.lock().unwrap();
    for mascot in new_mascots {
        state.mascots.insert(mascot.id, mascot);
    }
}

/// Bloquea `SIGINT`/`SIGTERM` y espera cualquiera en un hilo dedicado, para
/// que el bucle principal pueda cerrar el socket y los hilos IPC con orden.
fn install_signal_handler(stop: Arc<AtomicBool>) -> Result<()> {
    use nix::sys::signal::{pthread_sigmask, SigSet, SigmaskHow, Signal};

    let mut set = SigSet::empty();
    set.add(Signal::SIGINT);
    set.add(Signal::SIGTERM);
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&set), None)?;
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            if let Ok(signal) = set.wait() {
                log::info!("Señal {signal} recibida; cerrando daemon");
                stop.store(true, Ordering::Relaxed);
            }
        })?;
    Ok(())
}

fn main() -> Result<()> {
    env_logger::init();
    let args = parse_args();
    if args.help {
        println!("Usage: shimeji-overlayd [options]");
        println!("  -s, --socket-path PATH       Ruta del socket IPC");
        println!("  -c, --config-file PATH       Archivo de configuración");
        println!("  -cd, --configuration-root DIR  Raíz de configuración");
        println!("  -pr, --prototypes-location DIR  Directorio de prototipos");
        println!("  -pl, --plugins-location DIR  Directorio de plugins");
        println!("  -cfd, --caller-fd FD         Fd heredado de la CLI");
        println!("  -se, --spawn-everything      Crea una mascota de cada prototipo");
        println!("  -v, --version                Muestra la versión");
        return Ok(());
    }
    if args.version {
        println!("wl_shimeji 0.0.1 (Rust port)");
        return Ok(());
    }

    let config_root = args
        .config_root
        .clone()
        .unwrap_or_else(common::default_config_root);
    let config_file = args
        .config_file
        .clone()
        .unwrap_or_else(|| common::config_file(&config_root));
    let prototypes_root = args
        .prototypes_location
        .clone()
        .unwrap_or_else(|| common::prototypes_dir(&config_root));
    std::fs::create_dir_all(&config_root).ok();
    std::fs::create_dir_all(&prototypes_root).ok();

    let socket = ipc::socket_path(args.socket.clone());
    if socket.exists() && UnixSeqpacketConnect::can_connect(&socket) {
        return attach_to_running(&socket);
    }
    if socket.exists() {
        std::fs::remove_file(&socket).context("Cannot remove stale socket")?;
    }
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let listener = transport::Listener::bind(&socket)
        .with_context(|| format!("Cannot bind {}", socket.display()))?;

    let caller_fd = args
        .caller_fd
        .map(|fd| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) });
    // El original registra el `-cfd` heredado como una conexión IPC más: es el
    // canal por el que la CLI que arrancó el daemon hace el handshake y envía
    // sus comandos. Conservamos otro duplicado en `DaemonState` para mantener
    // el daemon vivo mientras la CLI siga abierta. Un fd que no sea socket (por
    // ejemplo un archivo usado como "keepalive" en arranques manuales) no puede
    // hacer handshake: en ese caso sólo sirve para mantener el daemon vivo.
    let caller_is_socket = caller_fd
        .as_ref()
        .and_then(|fd| nix::sys::stat::fstat(fd).ok())
        .is_some_and(|stat| {
            (stat.st_mode as nix::libc::mode_t & nix::libc::S_IFMT) == nix::libc::S_IFSOCK
        });
    let caller_ipc = if caller_is_socket {
        caller_fd.as_ref().and_then(|fd| {
            let raw = unsafe { nix::libc::dup(fd.as_raw_fd()) };
            (raw >= 0).then(|| {
                transport::Seqpacket::from_owned(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) })
            })
        })
    } else {
        None
    };
    let mut config = wl_config::Config::load_with_defaults(&config_file);
    config.set_location(config_file.clone());
    let ie_enabled = options_from(&config).window_interactions;
    let mut umbriel = wl_umbriel::Backend::from_environment();
    let mut state = DaemonState::new(config, config_root, prototypes_root.clone(), caller_fd);
    let (ie_tx, ie_rx) = mpsc::channel();
    state.ie_commands = Some(ie_tx);
    let loaded = wl_mascot::parser::reload_prototypes(&mut state.prototypes);
    log::info!(
        "Cargados {loaded} prototipos desde {}",
        prototypes_root.display()
    );

    // Conectar a Wayland antes de aceptar clientes: el handshake IPC anuncia
    // las salidas que existan en ese momento. Si el demonio arranca desde
    // `shimejictl`, el cliente hace el handshake nada más recibir el fd
    // heredado; conectar después dejaba `state.environments` vacío y `summon`
    // fallaba con "No environments available".
    let mut wayland = match wl_environment::Wayland::connect() {
        Ok(wayland) => Some(wayland),
        Err(err) => {
            log::warn!("Wayland no disponible: {err}");
            None
        }
    };
    if let Some(wayland) = &wayland {
        state.environments = wayland.outputs().to_vec();
    }

    let state = Arc::new(std::sync::Mutex::new(state));
    let clients: SharedClients = Arc::new(std::sync::Mutex::new(Vec::new()));
    let running = Arc::new(AtomicBool::new(true));
    let signal_stop = Arc::new(AtomicBool::new(false));
    install_signal_handler(signal_stop.clone())?;
    let accept_thread = {
        let state = state.clone();
        let clients = clients.clone();
        let running = running.clone();
        std::thread::Builder::new()
            .name("ipc-accept".into())
            .spawn(move || ipc::accept_loop(listener, state, clients, running))?
    };
    if let Some(socket) = caller_ipc {
        let client = Arc::new(state::ClientHandle::new(0, Arc::new(socket)));
        clients.lock().unwrap().push((*client).clone());
        let state = state.clone();
        let clients = clients.clone();
        let client_for_thread = client.clone();
        std::thread::Builder::new()
            .name("ipc-caller".into())
            .spawn(move || ipc::client_loop(state, clients, client_for_thread))?;
    }

    if args.spawn_everything {
        spawn_everything(&state, &clients);
    }

    let mut last_tick = Instant::now();
    let mut selection_mode = false;
    // Mascotas que ya tienen subsuperficie en Wayland. Se compara con el
    // estado en cada iteración para ocultar las que se descartan por IPC, por
    // una acción `Dispose` o por una transformación; antes el último frame
    // seguía visible aunque la mascota ya no existiera.
    let mut rendered: HashSet<(u32, u32)> = HashSet::new();
    loop {
        if let Some(wayland) = &mut wayland {
            // Cualquier selección pendiente debe hacer clicable la superposición.
            // La CLI que arranca el daemon se registra como cliente 0, así que
            // excluir ese autor dejaba la selección interactiva (Descartar uno,
            // Invocar en posición, etc.) permanentemente invisible al puntero.
            let selecting = !state.lock().unwrap().selections.is_empty();
            if selecting != selection_mode {
                selection_mode = selecting;
                log::debug!("Wayland selection mode: {selection_mode}");
                wayland.set_selection_mode(selection_mode);
            }
            let state = state.clone();
            let clients = clients.clone();
            let outputs: Vec<_> = wayland.outputs().to_vec();
            wayland.poll(20, |event| {
                on_wayland_event(&state, &clients, &outputs, event)
            });
        } else {
            std::thread::sleep(Duration::from_millis(20));
        }
        // El backend de Umbriel es no bloqueante; se sondea cada iteración
        // para que la IE esté actualizada antes del siguiente tick de mascotas.
        if ie_enabled && umbriel.enabled() {
            let snapshot = umbriel.tick();
            publish_ie_snapshot(&state, snapshot);
        }
        if last_tick.elapsed() >= Duration::from_micros(common::TICK_MICROS) {
            last_tick = Instant::now();
            tick_all(&state, &clients);
        }
        // Las acciones IE no hablan directamente con Umbriel: entregan los
        // comandos por canal y el bucle los aplica al backend.
        while let Ok(command) = ie_rx.try_recv() {
            match command {
                wl_actions::IeCommand::Move { x, y } => {
                    if umbriel.move_ie(x, y) {
                        log::debug!("IE movida por mascota a ({x},{y})");
                        // Procesa la confirmación del compositor cuanto antes para
                        // que el siguiente tick vea ya la nueva geometría.
                        let snapshot = umbriel.tick();
                        publish_ie_snapshot(&state, snapshot);
                    }
                }
                wl_actions::IeCommand::Restore => {
                    log::debug!("Restaurando ventanas de Umbriel");
                    umbriel.restore_ies();
                }
            }
        }
        if let Some(wayland) = &mut wayland {
            let mascots: Vec<Mascot> = state.lock().unwrap().mascots.values().cloned().collect();
            let current: HashSet<(u32, u32)> =
                mascots.iter().map(|m| (m.environment_id, m.id)).collect();
            for (env_id, mascot_id) in vanished_mascots(&rendered, &current) {
                wayland.remove_mascot(env_id, mascot_id);
            }
            for mascot in &mascots {
                wayland.render(mascot.environment_id, mascot);
            }
            rendered = current;
        }
        if signal_stop.load(Ordering::Relaxed) {
            state.lock().unwrap().stop = true;
        }
        let state = state.lock().unwrap();
        let should_stop = state.stop;
        let empty = clients.lock().unwrap().is_empty()
            && state.mascots.is_empty()
            && state.caller_fd.is_none();
        drop(state);
        if should_stop || empty {
            break;
        }
    }
    running.store(false, Ordering::Relaxed);
    let _ = accept_thread.join();
    let _ = std::fs::remove_file(&socket);
    Ok(())
}

/// Comprobación de si另一个 daemon está escuchando en el socket.
struct UnixSeqpacketConnect;

impl UnixSeqpacketConnect {
    fn can_connect(path: &std::path::Path) -> bool {
        transport::Seqpacket::connect(path).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::vanished_mascots;
    use std::collections::HashSet;

    #[test]
    fn disposed_mascots_are_vanished_but_surviving_ones_are_not() {
        let rendered: HashSet<(u32, u32)> = [(1, 10), (1, 11), (2, 20)].into_iter().collect();
        let current: HashSet<(u32, u32)> = [(1, 10), (2, 20), (2, 21)].into_iter().collect();
        let vanished: HashSet<(u32, u32)> =
            vanished_mascots(&rendered, &current).into_iter().collect();
        assert_eq!(vanished, HashSet::from([(1, 11)]));
    }
}
