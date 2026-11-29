//! Codec del protocolo IPC de wl_shimeji.
//!
//! El wire es nativo-endian (x86-64 little endian en la práctica), con cabecera fija
//! de 8 bytes: `u8 type`, `u8 flags`, `u16 length` (incluye cabecera), `u32 object_id`.
//! Los strings llevan prefijo `u8` de longitud, sin terminador NUL. Los descriptores
//! viajan en `SCM_RIGHTS` y no ocupan bytes en el payload.
//!
//! Referencia: `rust/research/ipc-protocol.md`.

use std::io;
use std::os::fd::RawFd;

/// Versión del protocolo (`WL_SHIMEJI_PROTOCOL_VERSION` = 0.0.1).
pub const PROTOCOL_VERSION: u64 = 1;

/// Etiqueta del byte alto del `object_id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ObjectType {
    None = 0,
    Environment = 1,
    Mascot = 2,
    Plugin = 3,
    Prototype = 4,
    Selection = 5,
    Import = 6,
    Export = 7,
    ShmPool = 8,
    Buffer = 9,
    Popup = 10,
    Click = 11,
}

impl ObjectType {
    pub fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::None),
            1 => Some(Self::Environment),
            2 => Some(Self::Mascot),
            3 => Some(Self::Plugin),
            4 => Some(Self::Prototype),
            5 => Some(Self::Selection),
            6 => Some(Self::Import),
            7 => Some(Self::Export),
            8 => Some(Self::ShmPool),
            9 => Some(Self::Buffer),
            10 => Some(Self::Popup),
            11 => Some(Self::Click),
            _ => None,
        }
    }
}

pub fn tagged(id: u32, kind: ObjectType) -> u32 {
    (id & 0x00ff_ffff) | ((kind as u32) << 24)
}

pub fn untagged(id: u32) -> u32 {
    id & 0x00ff_ffff
}

/// Paquete sin decodificar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub kind: u8,
    pub flags: u8,
    pub object_id: u32,
    pub payload: Vec<u8>,
    pub fds: Vec<RawFd>,
}

impl Packet {
    pub fn new(kind: u8, object_id: u32) -> Self {
        Self {
            kind,
            flags: 0,
            object_id,
            payload: Vec::new(),
            fds: Vec::new(),
        }
    }

    /// Serializa la cabecera y el payload, con la longitud total en offset 2.
    pub fn encode(&self) -> Vec<u8> {
        let length = 8 + self.payload.len();
        let mut out = Vec::with_capacity(length);
        out.push(self.kind);
        out.push(self.flags);
        out.extend_from_slice(&(length as u16).to_ne_bytes());
        out.extend_from_slice(&self.object_id.to_ne_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    /// Parsea un datagrama. No toma posesión de los fds (los gestiona el transporte).
    pub fn decode(data: &[u8]) -> io::Result<Self> {
        if data.len() < 8 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "packet shorter than header",
            ));
        }
        let declared = u16::from_ne_bytes([data[2], data[3]]) as usize;
        if declared < 8 || declared > data.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid packet length",
            ));
        }
        Ok(Self {
            kind: data[0],
            flags: data[1],
            object_id: u32::from_ne_bytes(data[4..8].try_into().unwrap()),
            payload: data[8..declared].to_vec(),
            fds: Vec::new(),
        })
    }
}

/// Escritor de payload con la semántica de `ipc_connector_write_*`.
#[derive(Default, Debug)]
pub struct Writer {
    pub buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    pub fn u16(&mut self, value: u16) {
        self.buf.extend_from_slice(&value.to_ne_bytes());
    }

    pub fn u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_ne_bytes());
    }

    pub fn u64(&mut self, value: u64) {
        self.buf.extend_from_slice(&value.to_ne_bytes());
    }

    pub fn i32(&mut self, value: i32) {
        self.buf.extend_from_slice(&value.to_ne_bytes());
    }

    pub fn f32(&mut self, value: f32) {
        self.buf.extend_from_slice(&value.to_bits().to_ne_bytes());
    }

    /// `uint8 length` + bytes UTF-8, sin NUL.
    pub fn string(&mut self, value: &str) {
        let bytes = value.as_bytes();
        self.u8((bytes.len() & 0xff) as u8);
        self.buf.extend_from_slice(&bytes[..bytes.len().min(255)]);
    }

    /// `uint16 length` + bytes (no usado por los mensajes actuales).
    pub fn bytes(&mut self, value: &[u8]) {
        self.u16((value.len() & 0xffff) as u16);
        self.buf.extend_from_slice(value);
    }

    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

/// Lector de payload con límites estrictos.
#[derive(Debug)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(io::ErrorKind::InvalidData)?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated IPC payload"))?;
        self.pos = end;
        Ok(slice)
    }

    pub fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> io::Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_ne_bytes([b[0], b[1]]))
    }

    pub fn u32(&mut self) -> io::Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_ne_bytes(b.try_into().unwrap()))
    }

    pub fn u64(&mut self) -> io::Result<u64> {
        let b = self.take(8)?;
        Ok(u64::from_ne_bytes(b.try_into().unwrap()))
    }

    pub fn i32(&mut self) -> io::Result<i32> {
        Ok(self.u32()? as i32)
    }

    pub fn f32(&mut self) -> io::Result<f32> {
        Ok(f32::from_bits(self.u32()?))
    }

    pub fn string(&mut self) -> io::Result<String> {
        let len = self.u8()? as usize;
        let bytes = self.take(len)?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
}

/// Opcodes usados por el protocolo (los mismos valores que el C y el cliente Python).
pub mod op {
    pub const CLIENT_HELLO: u8 = 0x00;
    pub const SERVER_HELLO: u8 = 0x01;
    pub const DISCONNECT: u8 = 0x02;
    pub const NOTICE: u8 = 0x03;
    pub const START_SESSION: u8 = 0x04;
    pub const ENVIRONMENT_ANNOUNCEMENT: u8 = 0x05;
    pub const ENVIRONMENT_CHANGED: u8 = 0x06;
    pub const ENVIRONMENT_MASCOT: u8 = 0x07;
    pub const ENVIRONMENT_WITHDRAWN: u8 = 0x08;
    pub const START_PROTOTYPE: u8 = 0x09;
    pub const PROTOTYPE_NAME: u8 = 0x0a;
    pub const PROTOTYPE_DISPLAY_NAME: u8 = 0x0b;
    pub const PROTOTYPE_PATH: u8 = 0x0c;
    pub const PROTOTYPE_FD: u8 = 0x0d;
    pub const PROTOTYPE_ADD_ACTION: u8 = 0x0e;
    pub const PROTOTYPE_ADD_BEHAVIOR: u8 = 0x0f;
    pub const COMMIT_PROTOTYPES: u8 = 0x13;
    pub const MASCOT_MIGRATED: u8 = 0x14;
    pub const MASCOT_DISPOSED: u8 = 0x15;
    pub const MASCOT_GET_INFO: u8 = 0x16;
    pub const MASCOT_INFO: u8 = 0x17;
    pub const SELECT: u8 = 0x1e;
    pub const SELECTION_DONE: u8 = 0x1f;
    pub const SELECTION_CANCELED: u8 = 0x20;
    pub const RELOAD_PROTOTYPE: u8 = 0x21;
    pub const IMPORT_PROTOTYPE: u8 = 0x22;
    pub const IMPORT_FAILED: u8 = 0x23;
    pub const IMPORT_STARTED: u8 = 0x24;
    pub const IMPORT_FINISHED: u8 = 0x25;
    pub const EXPORT_PROTOTYPE: u8 = 0x27;
    pub const EXPORT_FAILED: u8 = 0x28;
    pub const EXPORT_FINISHED: u8 = 0x29;
    pub const SPAWN: u8 = 0x2a;
    pub const DISPOSE: u8 = 0x2b;
    pub const ENVIRONMENT_CLOSE: u8 = 0x2e;
    pub const PLUGIN_RESTORE_WINDOWS: u8 = 0x2f;
    pub const SELECTION_CANCEL: u8 = 0x3d;
    pub const APPLY_BEHAVIOR: u8 = 0x50;
    pub const GET_CONFIG_KEY: u8 = 0x51;
    pub const SET_CONFIG_KEY: u8 = 0x52;
    pub const LIST_CONFIG_KEYS: u8 = 0x53;
    pub const CONFIG_KEY: u8 = 0x54;
    pub const STOP: u8 = 0x56;
}

/// Datos de una petición de selección.
#[derive(Clone, Debug, PartialEq)]
pub struct EnvironmentAnnouncement {
    pub id: u32,
    pub name: String,
    pub description: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
}

/// Mensaje tipado, con la misma representación en ambos lados del socket.
#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    ClientHello {
        version: u64,
    },
    ServerHello,
    Disconnect,
    Notice {
        severity: u8,
        alert: u8,
        message: String,
        parts: Vec<String>,
    },
    StartSession,
    EnvironmentAnnouncement(EnvironmentAnnouncement),
    EnvironmentChanged(EnvironmentAnnouncement),
    EnvironmentMascot {
        mascot_id: u32,
        prototype_id: u32,
    },
    EnvironmentWithdrawn,
    StartPrototype {
        id: u32,
    },
    PrototypeName {
        name: String,
    },
    PrototypeDisplayName {
        name: String,
    },
    PrototypePath {
        path: String,
    },
    PrototypeFd,
    PrototypeAddAction {
        name: String,
        action_type: u32,
        embedded_type: u32,
        border_type: u32,
    },
    PrototypeAddBehavior {
        name: String,
        is_condition: u8,
        frequency: u64,
    },
    CommitPrototypes,
    MascotMigrated {
        environment_id: u32,
    },
    MascotDisposed,
    MascotInfoRaw(Vec<u8>),
    MascotGetInfo,
    SelectionDone {
        environment_id: u32,
        mascot_id: u32,
        x: u32,
        y: u32,
        locx: u32,
        locy: u32,
    },
    SelectionCanceled,
    ReloadPrototype {
        path: String,
    },
    ImportPrototype {
        new_id: u32,
    },
    ImportStarted,
    ImportFinished {
        path: String,
    },
    ImportFailed {
        code: u32,
    },
    ExportPrototype {
        new_id: u32,
        prototype_id: u32,
    },
    ExportFinished,
    ExportFailed {
        code: u32,
    },
    Spawn {
        prototype_id: u32,
        environment_id: u32,
        x: i32,
        y: i32,
        behavior: String,
    },
    Dispose,
    ApplyBehavior {
        behavior: String,
    },
    EnvironmentClose,
    PluginRestoreWindows,
    Select {
        new_id: u32,
        environments: Vec<u32>,
    },
    SelectionCancel,
    GetConfigKey {
        key: String,
    },
    SetConfigKey {
        key: String,
        value: String,
    },
    ListConfigKeys,
    ConfigKey {
        key: String,
        value: String,
    },
    Stop,
    /// Mensaje desconocido: se conserva para no perder información al reenviar.
    Raw {
        kind: u8,
        object_id: u32,
        flags: u8,
        payload: Vec<u8>,
    },
}

impl Message {
    /// Codifica el mensaje como paquete. Los fds se añaden aparte con `Packet::fds`.
    pub fn to_packet(&self) -> Packet {
        let mut w = Writer::new();
        let (kind, object_id) = match self {
            Self::ClientHello { version } => {
                w.u64(*version);
                (op::CLIENT_HELLO, 0)
            }
            Self::ServerHello => (op::SERVER_HELLO, 0),
            Self::Disconnect => (op::DISCONNECT, 0),
            Self::Notice {
                severity,
                alert,
                message,
                parts,
            } => {
                w.u8(*severity);
                w.u8(*alert);
                w.string(message);
                w.u8((parts.len() & 0xff) as u8);
                for part in parts {
                    w.string(part);
                }
                (op::NOTICE, 0)
            }
            Self::StartSession => (op::START_SESSION, 0),
            Self::EnvironmentAnnouncement(e) | Self::EnvironmentChanged(e) => {
                let kind = if matches!(self, Self::EnvironmentAnnouncement(_)) {
                    op::ENVIRONMENT_ANNOUNCEMENT
                } else {
                    op::ENVIRONMENT_CHANGED
                };
                w.u32(e.id);
                w.string(&e.name);
                w.string(&e.description);
                w.u32(e.x);
                w.u32(e.y);
                w.u32(e.width);
                w.u32(e.height);
                w.f32(e.scale);
                (kind, 0)
            }
            Self::EnvironmentMascot {
                mascot_id,
                prototype_id,
            } => {
                w.u32(*mascot_id);
                w.u32(*prototype_id);
                (op::ENVIRONMENT_MASCOT, 0)
            }
            Self::EnvironmentWithdrawn => (op::ENVIRONMENT_WITHDRAWN, 0),
            Self::StartPrototype { id } => {
                w.u32(*id);
                (op::START_PROTOTYPE, 0)
            }
            Self::PrototypeName { name }
            | Self::PrototypeDisplayName { name }
            | Self::PrototypePath { path: name } => {
                w.string(name);
                let kind = match self {
                    Self::PrototypeName { .. } => op::PROTOTYPE_NAME,
                    Self::PrototypeDisplayName { .. } => op::PROTOTYPE_DISPLAY_NAME,
                    _ => op::PROTOTYPE_PATH,
                };
                (kind, 0)
            }
            Self::PrototypeFd => (op::PROTOTYPE_FD, 0),
            Self::PrototypeAddAction {
                name,
                action_type,
                embedded_type,
                border_type,
            } => {
                w.string(name);
                w.u32(*action_type);
                w.u32(*embedded_type);
                w.u32(*border_type);
                (op::PROTOTYPE_ADD_ACTION, 0)
            }
            Self::PrototypeAddBehavior {
                name,
                is_condition,
                frequency,
            } => {
                w.string(name);
                w.u8(*is_condition);
                w.u8(0);
                w.u64(*frequency);
                (op::PROTOTYPE_ADD_BEHAVIOR, 0)
            }
            Self::CommitPrototypes => (op::COMMIT_PROTOTYPES, 0),
            Self::MascotMigrated { environment_id } => {
                w.u32(*environment_id);
                (op::MASCOT_MIGRATED, 0)
            }
            Self::MascotDisposed => (op::MASCOT_DISPOSED, 0),
            Self::MascotInfoRaw(payload) => {
                let kind = op::MASCOT_INFO;
                return Packet {
                    kind,
                    flags: 0,
                    object_id: 0,
                    payload: payload.clone(),
                    fds: Vec::new(),
                };
            }
            Self::MascotGetInfo => (op::MASCOT_GET_INFO, 0),
            Self::SelectionDone {
                environment_id,
                mascot_id,
                x,
                y,
                locx,
                locy,
            } => {
                w.u32(*environment_id);
                w.u32(*mascot_id);
                w.u32(*x);
                w.u32(*y);
                w.u32(*locx);
                w.u32(*locy);
                (op::SELECTION_DONE, 0)
            }
            Self::SelectionCanceled => (op::SELECTION_CANCELED, 0),
            Self::ReloadPrototype { path } => {
                w.string(path);
                (op::RELOAD_PROTOTYPE, 0)
            }
            Self::ImportPrototype { new_id } => {
                w.u32(*new_id);
                (op::IMPORT_PROTOTYPE, 0)
            }
            Self::ImportStarted => (op::IMPORT_STARTED, 0),
            Self::ImportFinished { path } => {
                w.string(path);
                (op::IMPORT_FINISHED, 0)
            }
            Self::ImportFailed { code } => {
                w.u32(*code);
                (op::IMPORT_FAILED, 0)
            }
            Self::ExportPrototype {
                new_id,
                prototype_id,
            } => {
                w.u32(*new_id);
                w.u32(*prototype_id);
                (op::EXPORT_PROTOTYPE, 0)
            }
            Self::ExportFinished => (op::EXPORT_FINISHED, 0),
            Self::ExportFailed { code } => {
                w.u32(*code);
                (op::EXPORT_FAILED, 0)
            }
            Self::Spawn {
                prototype_id,
                environment_id,
                x,
                y,
                behavior,
            } => {
                w.u32(*prototype_id);
                w.u32(*environment_id);
                w.i32(*x);
                w.i32(*y);
                w.string(behavior);
                (op::SPAWN, 0)
            }
            Self::Dispose => (op::DISPOSE, 0),
            Self::ApplyBehavior { behavior } => {
                w.string(behavior);
                (op::APPLY_BEHAVIOR, 0)
            }
            Self::EnvironmentClose => (op::ENVIRONMENT_CLOSE, 0),
            Self::PluginRestoreWindows => (op::PLUGIN_RESTORE_WINDOWS, 0),
            Self::Select {
                new_id,
                environments,
            } => {
                w.u32(*new_id);
                w.u8((environments.len() & 0xff) as u8);
                for env in environments {
                    w.u32(*env);
                }
                (op::SELECT, 0)
            }
            Self::SelectionCancel => (op::SELECTION_CANCEL, 0),
            Self::GetConfigKey { key } => {
                w.string(key);
                (op::GET_CONFIG_KEY, 0)
            }
            Self::SetConfigKey { key, value } => {
                w.string(key);
                w.string(value);
                (op::SET_CONFIG_KEY, 0)
            }
            Self::ListConfigKeys => (op::LIST_CONFIG_KEYS, 0),
            Self::ConfigKey { key, value } => {
                w.string(key);
                w.string(value);
                (op::CONFIG_KEY, 0)
            }
            Self::Stop => (op::STOP, 0),
            Self::Raw {
                kind,
                object_id,
                flags,
                payload,
            } => {
                return Packet {
                    kind: *kind,
                    flags: *flags,
                    object_id: *object_id,
                    payload: payload.clone(),
                    fds: Vec::new(),
                };
            }
        };
        Packet {
            kind,
            flags: 0,
            object_id,
            payload: w.finish(),
            fds: Vec::new(),
        }
    }

    /// Decodifica un paquete recibido.
    pub fn from_packet(packet: &Packet) -> io::Result<Self> {
        let mut r = Reader::new(&packet.payload);
        let msg = match packet.kind {
            op::CLIENT_HELLO => Self::ClientHello { version: r.u64()? },
            op::SERVER_HELLO => Self::ServerHello,
            op::DISCONNECT => Self::Disconnect,
            op::NOTICE => {
                let severity = r.u8()?;
                let alert = r.u8()?;
                let message = r.string()?;
                let count = r.u8()? as usize;
                let mut parts = Vec::with_capacity(count);
                for _ in 0..count {
                    parts.push(r.string()?);
                }
                Self::Notice {
                    severity,
                    alert,
                    message,
                    parts,
                }
            }
            op::START_SESSION => Self::StartSession,
            op::ENVIRONMENT_ANNOUNCEMENT | op::ENVIRONMENT_CHANGED => {
                let e = EnvironmentAnnouncement {
                    id: r.u32()?,
                    name: r.string()?,
                    description: r.string()?,
                    x: r.u32()?,
                    y: r.u32()?,
                    width: r.u32()?,
                    height: r.u32()?,
                    scale: r.f32()?,
                };
                if packet.kind == op::ENVIRONMENT_ANNOUNCEMENT {
                    Self::EnvironmentAnnouncement(e)
                } else {
                    Self::EnvironmentChanged(e)
                }
            }
            op::ENVIRONMENT_MASCOT => Self::EnvironmentMascot {
                mascot_id: r.u32()?,
                prototype_id: r.u32()?,
            },
            op::ENVIRONMENT_WITHDRAWN => Self::EnvironmentWithdrawn,
            op::START_PROTOTYPE => Self::StartPrototype { id: r.u32()? },
            op::PROTOTYPE_NAME => Self::PrototypeName { name: r.string()? },
            op::PROTOTYPE_DISPLAY_NAME => Self::PrototypeDisplayName { name: r.string()? },
            op::PROTOTYPE_PATH => Self::PrototypePath { path: r.string()? },
            op::PROTOTYPE_FD => Self::PrototypeFd,
            op::PROTOTYPE_ADD_ACTION => Self::PrototypeAddAction {
                name: r.string()?,
                action_type: r.u32()?,
                embedded_type: r.u32()?,
                border_type: r.u32()?,
            },
            op::PROTOTYPE_ADD_BEHAVIOR => {
                let name = r.string()?;
                let is_condition = r.u8()?;
                let _padding = r.u8()?;
                Self::PrototypeAddBehavior {
                    name,
                    is_condition,
                    frequency: r.u64()?,
                }
            }
            op::COMMIT_PROTOTYPES => Self::CommitPrototypes,
            op::MASCOT_MIGRATED => Self::MascotMigrated {
                environment_id: r.u32()?,
            },
            op::MASCOT_DISPOSED => Self::MascotDisposed,
            op::MASCOT_INFO => Self::MascotInfoRaw(packet.payload.clone()),
            op::MASCOT_GET_INFO => Self::MascotGetInfo,
            op::SELECTION_DONE => Self::SelectionDone {
                environment_id: r.u32()?,
                mascot_id: r.u32()?,
                x: r.u32()?,
                y: r.u32()?,
                locx: r.u32()?,
                locy: r.u32()?,
            },
            op::SELECTION_CANCELED => Self::SelectionCanceled,
            op::RELOAD_PROTOTYPE => Self::ReloadPrototype { path: r.string()? },
            op::IMPORT_PROTOTYPE => Self::ImportPrototype { new_id: r.u32()? },
            op::IMPORT_STARTED => Self::ImportStarted,
            op::IMPORT_FINISHED => Self::ImportFinished { path: r.string()? },
            op::IMPORT_FAILED => Self::ImportFailed { code: r.u32()? },
            op::EXPORT_PROTOTYPE => Self::ExportPrototype {
                new_id: r.u32()?,
                prototype_id: r.u32()?,
            },
            op::EXPORT_FINISHED => Self::ExportFinished,
            op::EXPORT_FAILED => Self::ExportFailed { code: r.u32()? },
            op::SPAWN => Self::Spawn {
                prototype_id: r.u32()?,
                environment_id: r.u32()?,
                x: r.i32()?,
                y: r.i32()?,
                behavior: r.string()?,
            },
            op::DISPOSE => Self::Dispose,
            op::APPLY_BEHAVIOR => Self::ApplyBehavior {
                behavior: r.string()?,
            },
            op::ENVIRONMENT_CLOSE => Self::EnvironmentClose,
            op::PLUGIN_RESTORE_WINDOWS => Self::PluginRestoreWindows,
            op::SELECT => {
                let new_id = r.u32()?;
                let count = r.u8()? as usize;
                let mut environments = Vec::with_capacity(count);
                for _ in 0..count {
                    environments.push(r.u32()?);
                }
                Self::Select {
                    new_id,
                    environments,
                }
            }
            op::SELECTION_CANCEL => Self::SelectionCancel,
            op::GET_CONFIG_KEY => Self::GetConfigKey { key: r.string()? },
            op::SET_CONFIG_KEY => Self::SetConfigKey {
                key: r.string()?,
                value: r.string()?,
            },
            op::LIST_CONFIG_KEYS => Self::ListConfigKeys,
            op::CONFIG_KEY => Self::ConfigKey {
                key: r.string()?,
                value: r.string()?,
            },
            op::STOP => Self::Stop,
            other => Self::Raw {
                kind: other,
                object_id: packet.object_id,
                flags: packet.flags,
                payload: packet.payload.clone(),
            },
        };
        Ok(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_is_eight_bytes() {
        let p = Packet::new(op::STOP, 0);
        let bytes = p.encode();
        assert_eq!(bytes.len(), 8);
        assert_eq!(bytes[0], op::STOP);
        assert_eq!(u16::from_ne_bytes([bytes[2], bytes[3]]), 8);
    }

    #[test]
    fn string_roundtrip() {
        let msg = Message::SetConfigKey {
            key: "DRAGGING".into(),
            value: "true".into(),
        };
        let p = msg.to_packet();
        assert_eq!(Message::from_packet(&p).unwrap(), msg);
    }

    #[test]
    fn hello_roundtrip() {
        let msg = Message::ClientHello { version: 1 };
        let p = msg.to_packet();
        assert_eq!(p.payload, 1u64.to_ne_bytes());
        assert_eq!(Message::from_packet(&p).unwrap(), msg);
    }

    #[test]
    fn truncated_packet_is_rejected() {
        assert!(Packet::decode(&[0, 0, 8, 0]).is_err());
    }

    #[test]
    fn tagged_ids() {
        assert_eq!(tagged(7, ObjectType::Mascot), 0x0200_0007);
        assert_eq!(untagged(0x0200_0007), 7);
    }
}
