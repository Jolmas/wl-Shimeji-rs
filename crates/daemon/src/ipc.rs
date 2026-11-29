//! Servidor IPC: transporte seqpacket, handshake, handlers y broadcast.

use anyhow::Result;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;

use wl_ipc::{Message, ObjectType, Packet, Reader, Writer, PROTOCOL_VERSION};

use crate::state::{ClientHandle, SharedClients, SharedState};
use crate::transport::Seqpacket;

fn send_packet(socket: &Seqpacket, packet: &Packet) -> Result<()> {
    socket.send_packet(packet)
}

fn recv_packet(socket: &Seqpacket) -> Result<Option<Packet>> {
    socket.recv_packet()
}

/// Envía un mensaje a un cliente, permitiendo fijar el `object_id` de la cabecera.
pub fn send_to(
    client: &ClientHandle,
    message: &Message,
    object_id: u32,
    fds: &[RawFd],
) -> Result<()> {
    let mut packet = message.to_packet();
    if object_id != 0 || packet.object_id == 0 {
        packet.object_id = object_id;
    }
    packet.fds = fds.to_vec();
    send_packet(&client.socket, &packet)
}

pub fn send(client: &ClientHandle, message: &Message) -> Result<()> {
    let object_id = message.to_packet().object_id;
    send_to(client, message, object_id, &[])
}

/// Difunde un mensaje a todos los clientes (opcionalmente excluyendo al autor).
pub fn broadcast(clients: &SharedClients, message: &Message, object_id: u32, exclude: Option<u64>) {
    let clients = clients.lock().unwrap();
    for client in clients.iter() {
        if Some(client.id) == exclude {
            continue;
        }
        if let Err(err) = send_to(client, message, object_id, &[]) {
            log::debug!("broadcast to client {} failed: {err}", client.id);
        }
    }
}

fn notice(client: &ClientHandle, severity: u8, key: &str, parts: &[&str], alert: bool) {
    let _ = send(
        client,
        &Message::Notice {
            severity,
            alert: alert as u8,
            message: key.to_string(),
            parts: parts.iter().map(|s| s.to_string()).collect(),
        },
    );
}

fn announce_prototype(
    client: &ClientHandle,
    prototype: &wl_mascot::model::Prototype,
    root: &std::path::Path,
) {
    let id = wl_ipc::tagged(prototype.id, ObjectType::Prototype);
    let _ = send(client, &Message::StartPrototype { id });
    let _ = send_to(
        client,
        &Message::PrototypeName {
            name: prototype.name.clone(),
        },
        id,
        &[],
    );
    let _ = send_to(
        client,
        &Message::PrototypeDisplayName {
            name: prototype.display_name.clone(),
        },
        id,
        &[],
    );
    // El C anuncia la ruta relativa al store; la ruta absoluta es un detalle
    // interno de este port y no debe filtrarse al protocolo.
    let relative = prototype.path.strip_prefix(root).unwrap_or(&prototype.path);
    let _ = send_to(
        client,
        &Message::PrototypePath {
            path: relative.to_string_lossy().replace('\\', "/"),
        },
        id,
        &[],
    );
    for action in &prototype.actions {
        let _ = send_to(
            client,
            &Message::PrototypeAddAction {
                name: action.name.clone(),
                action_type: action.kind as u32,
                embedded_type: action.embedded as u32,
                border_type: action.border_type as u32,
            },
            id,
            &[],
        );
    }
    for behavior in &prototype.behaviors {
        let _ = send_to(
            client,
            &Message::PrototypeAddBehavior {
                name: behavior.name.clone(),
                is_condition: behavior.is_condition as u8,
                frequency: behavior.frequency as u64,
            },
            id,
            &[],
        );
    }
}

fn announce_environment(client: &ClientHandle, env: &wl_environment::Environment) {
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
    let id = wl_ipc::tagged(env.id, ObjectType::Environment);
    let _ = send_to(
        client,
        &Message::EnvironmentAnnouncement(announcement),
        id,
        &[],
    );
}

fn handshake(
    state: &SharedState,
    clients: &SharedClients,
    client: &ClientHandle,
    version: u64,
) -> bool {
    if version > PROTOCOL_VERSION || version < 1 {
        let key = if version > PROTOCOL_VERSION {
            "connector.error.version.too_new"
        } else {
            "connector.error.version.too_old"
        };
        notice(client, 2, key, &[], false);
        return false;
    }
    let _ = send(client, &Message::ServerHello);
    {
        let state = state.lock().unwrap();
        for prototype in state.prototypes.iter() {
            announce_prototype(client, prototype, &state.prototypes_root);
        }
    }
    let _ = send(client, &Message::CommitPrototypes);
    {
        let state = state.lock().unwrap();
        for env in &state.environments {
            announce_environment(client, env);
            let env_tag = wl_ipc::tagged(env.id, ObjectType::Environment);
            for mascot in state.mascots.values() {
                if mascot.environment_id == env.id {
                    let _ = send_to(
                        client,
                        &Message::EnvironmentMascot {
                            mascot_id: wl_ipc::tagged(mascot.id, ObjectType::Mascot),
                            prototype_id: wl_ipc::tagged(
                                mascot.prototype.id,
                                ObjectType::Prototype,
                            ),
                        },
                        env_tag,
                        &[],
                    );
                }
            }
        }
    }
    *client.initialized.lock().unwrap() = true;
    let _ = send(client, &Message::StartSession);
    let _ = clients;
    true
}

/// Construye el payload exacto de `MascotInfo 0x17` (incluye la peculiaridad
/// del original: `u8` de conteo seguido de 25 registros).
fn mascot_info_payload(mascot: &wl_mascot::model::Mascot) -> Vec<u8> {
    use wl_mascot::model::{var, VariableKind, LOCAL_VARIABLE_NAMES};
    let mut w = Writer::new();
    w.u32(wl_ipc::tagged(mascot.prototype.id, ObjectType::Prototype));
    w.u32(wl_ipc::tagged(
        mascot.environment_id,
        ObjectType::Environment,
    ));
    w.u32(mascot.state as u32);
    let action_name = mascot
        .current_action
        .as_ref()
        .and_then(|r| mascot.prototype.actions.get(r.action))
        .map(|a| a.name.clone())
        .unwrap_or_default();
    w.string(&action_name);
    w.u16(mascot.animation_index as u16);
    let behavior_name = mascot
        .current_behavior
        .and_then(|i| mascot.prototype.behaviors.get(i))
        .map(|b| b.name.clone())
        .unwrap_or_default();
    w.string(&behavior_name);
    w.string(mascot.current_affordance.as_deref().unwrap_or(""));
    w.u8((mascot.action_stack.len() & 0xff) as u8);
    for reference in &mascot.action_stack {
        let name = mascot
            .prototype
            .actions
            .get(reference.action)
            .map(|a| a.name.clone())
            .unwrap_or_default();
        w.string(&name);
        w.u32(reference.action as u32);
    }
    w.u8(0); // behavior_pool_len: el port no mantiene un pool separado.
    w.u8(var::COUNT as u8);
    for index in 0..=var::COUNT {
        let name = LOCAL_VARIABLE_NAMES.get(index).copied().unwrap_or("");
        let kind = mascot
            .prototype
            .variable_by_name
            .get(name)
            .and_then(|id| mascot.prototype.variables.get(*id as usize))
            .map(|v| v.kind)
            .unwrap_or(VariableKind::Int);
        w.u8(if kind == VariableKind::Float { 1 } else { 0 });
        let value = mascot.variables.get(index).copied().unwrap_or(0.0);
        if kind == VariableKind::Float {
            w.u32(value.to_bits());
        } else {
            w.u32((value as i32) as u32);
        }
        w.u8(0); // used
        w.u8(0); // evaluate_once
        w.u16(0); // script_id
    }
    w.finish()
}

fn send_mascot_info(state: &SharedState, client: &ClientHandle, id: u32) {
    let state = state.lock().unwrap();
    let mascot = wl_ipc::untagged(id);
    let Some(mascot) = state.mascots.get(&mascot) else {
        notice(client, 2, "information.mascot.error.not_found", &[], false);
        return;
    };
    let payload = mascot_info_payload(mascot);
    let mut packet = Packet::new(wl_ipc::op::MASCOT_INFO, id);
    packet.payload = payload;
    let _ = send_packet(&client.socket, &packet);
}

/// Crea una mascota. Devuelve la clave del `Notice` a enviar si falla, para
/// que la CLI no reciba un `exit 0` silencioso cuando no se ha creado nada.
fn spawn_mascot(
    state: &SharedState,
    clients: &SharedClients,
    prototype_id: u32,
    environment_id: u32,
    x: i32,
    y: i32,
    behavior: &str,
) -> std::result::Result<(), &'static str> {
    let mut state = state.lock().unwrap();
    let prototype = state.prototypes.get_by_id(wl_ipc::untagged(prototype_id));
    let Some(prototype) = prototype else {
        return Err("spawn.error.prototype.not_found");
    };
    let env = state.environment(wl_ipc::untagged(environment_id));
    let Some(env) = env.cloned() else {
        return Err("spawn.error.environment.not_found");
    };
    let config = &state.config;
    let limit = config
        .get("MASCOT_LIMIT")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(512);
    if state.mascots.len() >= limit {
        return Err("spawn.error.mascot_limit");
    }
    let parse = |key: &str, default: f32| {
        config
            .get(key)
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(default)
    };
    let gravity = parse("GRAVITY", 0.5);
    let drag_x = parse("AIR_DRAG_X", 1.0);
    let drag_y = parse("AIR_DRAG_Y", 1.0);
    // Un comportamiento desconocido dejaría la mascota sin animación ni pose,
    // es decir, creada pero invisible; se cae a `Fall` como el original.
    let behavior_id = if behavior.is_empty() {
        prototype.behavior("Fall")
    } else {
        prototype
            .behavior(behavior)
            .or_else(|| prototype.behavior("Fall"))
    };
    let mascot = wl_mascot::model::Mascot::new(
        prototype.clone(),
        behavior_id,
        x,
        y,
        0.0,
        0.0,
        gravity,
        drag_x,
        drag_y,
        // `environment_summon_mascot` del C crea las mascotas mirando a la
        // izquierda (`looking_right = false`).
        false,
        env.id,
    );
    let id = wl_ipc::tagged(mascot.id, ObjectType::Mascot);
    state.mascots.insert(mascot.id, mascot);
    let message = Message::EnvironmentMascot {
        mascot_id: id,
        prototype_id: wl_ipc::tagged(prototype.id, ObjectType::Prototype),
    };
    broadcast(
        clients,
        &message,
        wl_ipc::tagged(env.id, ObjectType::Environment),
        None,
    );
    Ok(())
}

fn dispose_mascot(state: &SharedState, clients: &SharedClients, id: u32) {
    let mut state = state.lock().unwrap();
    let id = wl_ipc::untagged(id);
    if state.mascots.remove(&id).is_none() {
        return;
    }
    broadcast(
        clients,
        &Message::MascotDisposed,
        wl_ipc::tagged(id, ObjectType::Mascot),
        None,
    );
}

fn import_prototype(state: &SharedState, clients: &SharedClients, fd: RawFd, force: bool, id: u32) {
    let id = wl_ipc::untagged(id);
    let tag = wl_ipc::tagged(id, ObjectType::Import);
    broadcast(clients, &Message::ImportStarted, tag, None);
    let result = (|| -> Result<String> {
        let file = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut file = std::fs::File::from(file);
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes)?;
        if bytes.len() < 512 || &bytes[..4] != b"WLPK" {
            anyhow::bail!("code=1");
        }
        let name_len = bytes[4] as usize;
        let name =
            String::from_utf8_lossy(&bytes[5..5 + name_len.min(bytes.len() - 5)]).into_owned();
        if name.is_empty() || name.contains('/') || name.contains("..") {
            anyhow::bail!("code=1");
        }
        let payload = &bytes[512..];
        let tar_bytes = if payload.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
            zstd::stream::decode_all(payload).map_err(|_| anyhow::anyhow!("code=4"))?
        } else {
            payload.to_vec()
        };
        let state = state.lock().unwrap();
        let destination = state.prototypes_root.join(&name);
        if destination.exists() && !force {
            anyhow::bail!("code=3");
        }
        if destination.exists() {
            std::fs::remove_dir_all(&destination)
                .or_else(|_| std::fs::remove_file(&destination))?;
        }
        std::fs::create_dir_all(&destination)?;
        let mut archive = tar::Archive::new(std::io::Cursor::new(tar_bytes));
        for entry in archive.entries().map_err(|_| anyhow::anyhow!("code=4"))? {
            let mut entry = entry.map_err(|_| anyhow::anyhow!("code=4"))?;
            let path = entry
                .path()
                .map_err(|_| anyhow::anyhow!("code=4"))?
                .into_owned();
            let clean: std::path::PathBuf = path
                .components()
                .filter(|c| matches!(c, std::path::Component::Normal(_)))
                .collect();
            if clean.as_os_str().is_empty() {
                continue;
            }
            let target = destination.join(clean);
            if entry.header().entry_type().is_dir() {
                std::fs::create_dir_all(&target)?;
            } else {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut out = std::fs::File::create(&target)?;
                std::io::copy(&mut entry, &mut out)?;
            }
        }
        Ok(name)
    })();
    match result {
        Ok(name) => {
            broadcast(clients, &Message::ImportFinished { path: name }, tag, None);
        }
        Err(err) => {
            let code = err
                .to_string()
                .strip_prefix("code=")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            broadcast(clients, &Message::ImportFailed { code }, tag, None);
        }
    }
}

/// El exportador C sólo mete archivos en el TAR; las carpetas se reconstruyen
/// con `io_buildtreeat` durante la importación.
fn append_directory_files<W: std::io::Write>(
    tar: &mut tar::Builder<W>,
    root: &std::path::Path,
    relative: &std::path::Path,
) -> Result<()> {
    for entry in std::fs::read_dir(root.join(relative))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        let child = relative.join(name);
        if kind.is_dir() {
            append_directory_files(tar, root, &child)?;
        } else if kind.is_file() {
            tar.append_path_with_name(entry.path(), &child)?;
        }
    }
    Ok(())
}

fn export_prototype(
    state: &SharedState,
    clients: &SharedClients,
    fd: RawFd,
    prototype_id: u32,
    id: u32,
) {
    let id = wl_ipc::untagged(id);
    let tag = wl_ipc::tagged(id, ObjectType::Export);
    let result = (|| -> Result<()> {
        let state = state.lock().unwrap();
        let prototype = state
            .prototypes
            .get_by_id(wl_ipc::untagged(prototype_id))
            .ok_or_else(|| anyhow::anyhow!("code=6"))?;
        let file = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut file = std::fs::File::from(file);
        let mut header = Vec::with_capacity(512);
        header.extend_from_slice(b"WLPK");
        let name = prototype.name.as_bytes();
        header.push(name.len().min(255) as u8);
        header.extend_from_slice(&name[..name.len().min(255)]);
        // `version_to_i64` del original: 21 bits por componente, minor en << 21.
        let major = (prototype.version >> 42) & 0x1f_ffff;
        let minor = (prototype.version >> 21) & 0x1f_ffff;
        let patch = prototype.version & 0x1f_ffff;
        let version = format!("{major}.{minor}.{patch}");
        header.push(version.len().min(255) as u8);
        header.extend_from_slice(&version.as_bytes()[..version.len().min(255)]);
        header.resize(512, 0);
        std::io::Write::write_all(&mut file, &header)?;

        // El exportador C usa un TAR pax comprimido con zstd. Comprimimos el
        // TAR completo (incluido manifest.json y los assets) para que el
        // archivo pueda volver a importarse tal cual.
        let mut encoder = zstd::stream::write::Encoder::new(&mut file, 0)?;
        {
            let mut tar = tar::Builder::new(&mut encoder);
            if prototype.path.is_dir() {
                append_directory_files(&mut tar, &prototype.path, std::path::Path::new("."))?;
            } else {
                tar.append_path_with_name(&prototype.path, "manifest.json")?;
            }
            tar.finish()?;
        }
        encoder.finish()?;
        std::io::Write::flush(&mut file)?;
        Ok(())
    })();
    if let Err(err) = result {
        let code = err
            .to_string()
            .strip_prefix("code=")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        broadcast(clients, &Message::ExportFailed { code }, tag, None);
    } else {
        broadcast(clients, &Message::ExportFinished, tag, None);
    }
}

/// Maneja un paquete. Devuelve `false` cuando la conexión debe cerrarse.
pub fn handle_packet(
    state: &SharedState,
    clients: &SharedClients,
    client: &ClientHandle,
    packet: Packet,
) -> bool {
    let message = match Message::from_packet(&packet) {
        Ok(message) => message,
        Err(err) => {
            log::debug!("malformed IPC packet: {err}");
            return false;
        }
    };
    let initialized = *client.initialized.lock().unwrap();
    if !initialized && !matches!(message, Message::ClientHello { .. }) {
        return false;
    }
    match message {
        Message::ClientHello { version } => handshake(state, clients, client, version),
        Message::MascotGetInfo => {
            send_mascot_info(state, client, packet.object_id);
            true
        }
        Message::Spawn {
            prototype_id,
            environment_id,
            x,
            y,
            behavior,
        } => {
            if let Err(key) = spawn_mascot(
                state,
                clients,
                prototype_id,
                environment_id,
                x,
                y,
                &behavior,
            ) {
                notice(client, 2, key, &[], true);
            }
            true
        }
        Message::Dispose => {
            dispose_mascot(state, clients, packet.object_id);
            true
        }
        Message::ApplyBehavior { behavior } => {
            let mut state = state.lock().unwrap();
            let id = wl_ipc::untagged(packet.object_id);
            let Some(mascot) = state.mascots.get_mut(&id) else {
                notice(client, 1, "apply_behavior.error.no_mascot", &[], true);
                return true;
            };
            if mascot.prototype.behavior(&behavior).is_none() {
                notice(client, 1, "prototype.error.no_behavior", &[&behavior], true);
            } else {
                wl_actions::set_behavior(mascot, &behavior);
            }
            true
        }
        Message::EnvironmentClose => {
            let mut state = state.lock().unwrap();
            let id = wl_ipc::untagged(packet.object_id);
            let Some(index) = state.environments.iter().position(|e| e.id == id) else {
                notice(client, 2, "environment.close.error.not_found", &[], false);
                return true;
            };
            let env = state.environments.remove(index);
            for mascot in state.mascots.values_mut() {
                if mascot.environment_id == env.id {
                    mascot.hide = true;
                }
            }
            broadcast(
                clients,
                &Message::EnvironmentWithdrawn,
                wl_ipc::tagged(env.id, ObjectType::Environment),
                None,
            );
            true
        }
        Message::Select {
            new_id,
            environments,
        } => {
            // Como el servidor C: el id debe pertenecer a un objeto Selection
            // y no pode ser el 0 (que se reserva como "sin objeto").
            if ObjectType::from_tag((new_id >> 24) as u8) != Some(ObjectType::Selection)
                || wl_ipc::untagged(new_id) == 0
            {
                notice(client, 2, "protocol.core.error.invalid.object", &[], false);
                return true;
            }
            let mut state = state.lock().unwrap();
            let id = wl_ipc::untagged(new_id);
            if state.selections.contains_key(&id) {
                notice(
                    client,
                    2,
                    "protocol.core.error.duplicate.object",
                    &[],
                    false,
                );
                return true;
            }
            for (old, selection) in state.selections.iter() {
                if selection.author == client.id {
                    let tag = wl_ipc::tagged(*old, ObjectType::Selection);
                    let _ = send_to(client, &Message::SelectionCanceled, tag, &[]);
                }
            }
            state
                .selections
                .retain(|_, selection| selection.author != client.id);
            state.selections.insert(
                id,
                crate::state::Selection {
                    author: client.id,
                    environments: environments.into_iter().map(wl_ipc::untagged).collect(),
                },
            );
            true
        }
        Message::SelectionCancel => {
            let mut state = state.lock().unwrap();
            let id = wl_ipc::untagged(packet.object_id);
            if state.selections.remove(&id).is_none() {
                return false;
            }
            let tag = wl_ipc::tagged(id, ObjectType::Selection);
            let _ = send_to(client, &Message::SelectionCanceled, tag, &[]);
            true
        }
        Message::ReloadPrototype { path } => {
            let mut state = state.lock().unwrap();
            let reloaded = if path.is_empty() {
                wl_mascot::parser::reload_prototypes(&mut state.prototypes)
            } else {
                let target = state.prototypes_root.join(&path);
                match wl_mascot::parser::load_prototype(&target) {
                    Ok(prototype) => {
                        let old = state.prototypes.get(&prototype.name);
                        if let Some(old) = old {
                            state.prototypes.remove(&old.name);
                        }
                        if state.prototypes.add(prototype).is_some() {
                            1
                        } else {
                            0
                        }
                    }
                    Err(err) => {
                        notice(client, 1, "prototypes.error.unknown", &[], true);
                        log::warn!("reload of {path} failed: {err}");
                        0
                    }
                }
            };
            for prototype in state.prototypes.iter() {
                let id = wl_ipc::tagged(prototype.id, ObjectType::Prototype);
                let _ = send_to(client, &Message::StartPrototype { id }, 0, &[]);
                announce_prototype(client, prototype, &state.prototypes_root);
                let _ = send(client, &Message::CommitPrototypes);
                broadcast(clients, &Message::CommitPrototypes, 0, None);
            }
            drop(state);
            let _ = reloaded;
            true
        }
        Message::ImportPrototype { new_id } => {
            if let Some(&fd) = packet.fds.first() {
                let force = packet.flags & 1 != 0;
                import_prototype(state, clients, fd, force, new_id);
            }
            true
        }
        Message::ExportPrototype {
            new_id,
            prototype_id,
        } => {
            if let Some(&fd) = packet.fds.first() {
                export_prototype(state, clients, fd, prototype_id, new_id);
            }
            true
        }
        Message::GetConfigKey { key } => {
            let state = state.lock().unwrap();
            match state.config.get(&key) {
                Some(value) => {
                    let _ = send(
                        client,
                        &Message::ConfigKey {
                            key,
                            value: value.to_string(),
                        },
                    );
                }
                None => notice(client, 2, "config.warning.get", &[&key], true),
            }
            true
        }
        Message::SetConfigKey { key, value } => {
            let mut state = state.lock().unwrap();
            if state.config.set(&key, &value) {
                let _ = send(client, &Message::ConfigKey { key, value });
            } else {
                notice(client, 2, "config.warning.set", &[&key], true);
            }
            true
        }
        Message::ListConfigKeys => {
            let state = state.lock().unwrap();
            for key in wl_config::KEYS {
                match state.config.get(key.public) {
                    Some(value) => {
                        let _ = send(
                            client,
                            &Message::ConfigKey {
                                key: key.public.to_string(),
                                value: value.to_string(),
                            },
                        );
                    }
                    None => notice(client, 2, "config.warning.get", &[key.public], true),
                }
            }
            let _ = send(
                client,
                &Message::ConfigKey {
                    key: String::new(),
                    value: String::new(),
                },
            );
            true
        }
        Message::Stop => {
            broadcast(clients, &Message::Disconnect, 0, None);
            let mut state = state.lock().unwrap();
            state.stop = true;
            true
        }
        Message::PluginRestoreWindows => {
            let sender = state.lock().unwrap().ie_commands.clone();
            if let Some(sender) = sender {
                let _ = sender.send(wl_actions::IeCommand::Restore);
            }
            true
        }
        Message::Disconnect => false,
        _ => true,
    }
}

/// Hilo de un cliente: handshake, recepción y handlers.
pub fn client_loop(state: SharedState, clients: SharedClients, client: Arc<ClientHandle>) {
    loop {
        let packet = match recv_packet(&client.socket) {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(err) => {
                log::debug!("client receive failed: {err}");
                break;
            }
        };
        if !handle_packet(&state, &clients, &client, packet) {
            break;
        }
    }
    clients.lock().unwrap().retain(|c| c.id != client.id);
    // El C cancela las selecciones de un cliente al desconectarse; si no, una
    // selección huérfana seguiría capturando clics para siempre.
    state
        .lock()
        .unwrap()
        .selections
        .retain(|_, s| s.author != client.id);
    if client.id == 0 {
        // El fd heredado de la CLI que arrancó el daemon es, en el C, una
        // conexión IPC normal: al cerrarse se libera y el daemon termina si ya
        // no quedan mascotas ni clientes.
        state.lock().unwrap().caller_fd = None;
    }
    log::debug!("client {} disconnected", client.id);
}

/// Acepta conexiones mientras `running` sea verdadero; cada cliente se atiende
/// en su propio hilo.
pub fn accept_loop(
    listener: crate::transport::Listener,
    state: SharedState,
    clients: SharedClients,
    running: Arc<std::sync::atomic::AtomicBool>,
) -> Result<()> {
    let mut next_id = 1u64;
    while running.load(std::sync::atomic::Ordering::Relaxed) {
        let socket = match listener.accept() {
            Ok(socket) => socket,
            Err(err)
                if err
                    .downcast_ref::<nix::errno::Errno>()
                    .is_some_and(|e| *e == nix::errno::Errno::EAGAIN) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            Err(err) => return Err(err),
        };
        let client = Arc::new(ClientHandle::new(next_id, Arc::new(socket)));
        next_id += 1;
        clients.lock().unwrap().push((*client).clone());
        let state = state.clone();
        let clients = clients.clone();
        let client = client.clone();
        std::thread::Builder::new()
            .name(format!("ipc-client-{}", client.id))
            .spawn(move || client_loop(state, clients, client))?;
    }
    Ok(())
}

/// Notifica al autor de una selección que se ha pulsado en una de sus salidas.
pub fn complete_selection(
    state: &SharedState,
    clients: &SharedClients,
    output_id: u32,
    x: u32,
    y: u32,
    mascot_id: Option<u32>,
) {
    let mut state = state.lock().unwrap();
    let Some((&sel_id, selection)) = state
        .selections
        .iter()
        .find(|(_, s)| s.environments.is_empty() || s.environments.contains(&output_id))
    else {
        return;
    };
    let selection = selection.clone();
    let author = selection.author;
    log::debug!("completing selection {sel_id} for client {author} at ({x},{y})");
    state.selections.remove(&sel_id);
    let message = Message::SelectionDone {
        environment_id: wl_ipc::tagged(output_id, ObjectType::Environment),
        mascot_id: mascot_id
            .map(|id| wl_ipc::tagged(id, ObjectType::Mascot))
            .unwrap_or(0),
        x,
        y,
        locx: x,
        locy: y,
    };
    let clients = clients.lock().unwrap();
    if let Some(client) = clients.iter().find(|c| c.id == author) {
        let _ = send_to(
            client,
            &message,
            wl_ipc::tagged(sel_id, ObjectType::Selection),
            &[],
        );
    }
}

/// Envía un `Notice` de error de inicialización a un cliente recién conectado.
#[allow(dead_code)] // Parte de la API IPC del C, aún no llamada por el daemon.
pub fn initialization_error(client: &ClientHandle, errors: &[String]) {
    notice(
        client,
        2,
        "connector.error.initialization",
        &errors.iter().map(String::as_str).collect::<Vec<_>>(),
        false,
    );
}

/// Utilidad para cerrar los fds recibidos que no fueron consumidos.
#[allow(dead_code)] // Parte de la API IPC del C, aún no llamada por el daemon.
pub fn drop_fds(packet: &mut Packet) {
    for fd in packet.fds.drain(..) {
        let _ = unsafe { OwnedFd::from_raw_fd(fd) };
    }
}

/// Convierte un fd en `File` sin transferir la propiedad (para import/export).
#[allow(dead_code)] // Parte de la API IPC del C, aún no llamada por el daemon.
pub fn borrow_file(fd: RawFd) -> std::fs::File {
    let borrowed = unsafe { OwnedFd::from_raw_fd(fd) };
    std::fs::File::from(borrowed)
}

/// Pequeña ayuda para obtener la ruta del socket desde argumentos.
pub fn socket_path(path: Option<String>) -> std::path::PathBuf {
    path.map(std::path::PathBuf::from)
        .unwrap_or_else(common::default_socket_path)
}

#[allow(dead_code)]
fn _reader_used(r: &mut Reader<'_>) -> bool {
    r.remaining() == 0
}
