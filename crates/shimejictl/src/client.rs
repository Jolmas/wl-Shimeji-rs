//! Cliente del socket IPC: handshake, envío/recepción de paquetes y fds.

use anyhow::{anyhow, Context, Result};
use nix::sys::socket::{
    connect, recvmsg, sendmsg, socket, socketpair, AddressFamily, ControlMessage,
    ControlMessageOwned, MsgFlags, SockFlag, SockType, UnixAddr,
};
use std::io::IoSlice;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use wl_ipc::{Message, Packet, PROTOCOL_VERSION};

/// Ruta por defecto del socket (`$XDG_RUNTIME_DIR/shimeji-overlayd.sock`).
pub fn default_socket_path() -> PathBuf {
    common::default_socket_path()
}

/// Ruta por defecto del archivo de configuración.
pub fn default_config_path() -> PathBuf {
    common::config_file(&common::default_config_root())
}

/// Envoltorio minimalista sobre `socket(AF_UNIX, SOCK_SEQPACKET)`.
struct Seqpacket(OwnedFd);

impl Seqpacket {
    fn connect(path: &Path) -> Result<Self> {
        let fd = socket(
            AddressFamily::Unix,
            SockType::SeqPacket,
            SockFlag::empty(),
            None,
        )?;
        let addr = UnixAddr::new(path)?;
        connect(fd.as_raw_fd(), &addr)?;
        Ok(Self(fd))
    }

    fn pair() -> Result<(Self, Self)> {
        let (a, b) = socketpair(
            AddressFamily::Unix,
            SockType::SeqPacket,
            None,
            SockFlag::empty(),
        )?;
        Ok((Self(a), Self(b)))
    }
}

impl AsRawFd for Seqpacket {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Estado que el cliente obtiene durante el handshake.
#[derive(Clone, Debug, Default)]
pub struct Session {
    pub initialized: bool,
    pub protocols: Vec<Protocol>,
    pub environments: Vec<wl_ipc::EnvironmentAnnouncement>,
    pub mascots: Vec<(u32, u32, u32)>, // (environment_id, mascot_id, prototype_id)
    pub initialized_errors: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Protocol {
    pub id: u32,
    pub name: String,
    pub display_name: String,
    pub path: String,
    pub actions: Vec<String>,
    pub behaviors: Vec<(String, u64)>,
}

/// Modo de arranque del daemon, equivalente a los flags `--do-start`/`--do-not-start`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StartMode {
    /// Conecta si está corriendo; si no, lo lanza.
    #[default]
    Auto,
    /// Nunca lo lanza (falla si no está corriendo).
    Never,
    /// Lo lanza; falla si ya estaba corriendo.
    Always,
}

/// Opciones de arranque del daemon delegado.
#[derive(Clone, Debug, Default)]
pub struct StartOptions {
    pub mode: StartMode,
    pub socket: Option<PathBuf>,
    pub config: Option<PathBuf>,
    pub config_root: Option<PathBuf>,
    pub verbose: bool,
}

pub struct Client {
    socket: Seqpacket,
    pub session: Session,
}

impl Client {
    /// Conecta al daemon. Si no está y el modo lo permite, lo lanza con `-cfd`.
    pub fn connect(path: &Path, options: &StartOptions) -> Result<Self> {
        let socket = match Seqpacket::connect(path) {
            Ok(s) => {
                if options.mode == StartMode::Always {
                    return Err(anyhow!("Overlay is already running"));
                }
                s
            }
            Err(_err) if options.mode != StartMode::Never => {
                let (ours, theirs) = Seqpacket::pair()?;
                // Al ejecutar desde `target/release` (sin `make install`), el
                // daemon está junto a este binario pero no en el `PATH`.
                let sibling = std::env::current_exe()
                    .ok()
                    .and_then(|exe| exe.parent().map(|dir| dir.join("shimeji-overlayd")))
                    .filter(|path| path.is_file());
                let program = sibling.unwrap_or_else(|| PathBuf::from("shimeji-overlayd"));
                let mut cmd = Command::new(&program);
                if let Some(socket) = &options.socket {
                    cmd.arg("-s").arg(socket);
                }
                if let Some(config) = &options.config {
                    cmd.arg("-c").arg(config);
                }
                if let Some(root) = &options.config_root {
                    cmd.arg("-cd").arg(root);
                }
                // Rust cierra todos los fds en `exec`; `pre_exec` se ejecuta
                // justo antes, en el hijo, y reaparece el socket como fd 3.
                let inherited = theirs.as_raw_fd();
                unsafe {
                    cmd.pre_exec(move || {
                        if inherited != 3 {
                            let borrowed = nix::libc::dup(inherited);
                            if borrowed < 0 {
                                return Err(std::io::Error::last_os_error());
                            }
                            if borrowed != 3 {
                                nix::libc::dup2(borrowed, 3);
                                nix::libc::close(borrowed);
                            }
                        }
                        nix::libc::fcntl(3, nix::libc::F_SETFD, 0);
                        Ok(())
                    });
                }
                cmd.arg("-cfd").arg("3");
                if !options.verbose {
                    cmd.stdout(Stdio::null()).stderr(Stdio::null());
                }
                let mut child = cmd
                    .spawn()
                    .with_context(|| format!("Failed to start overlay: {}", program.display()))?;
                std::thread::sleep(Duration::from_millis(1000));
                if let Some(status) = child.try_wait()? {
                    return Err(anyhow!("Failed to start overlay: exited with {status}"));
                }
                drop(theirs);
                ours
            }
            Err(err) => {
                let _ = err;
                return Err(anyhow!("Overlay is not running"));
            }
        };

        let mut client = Self {
            socket,
            session: Session::default(),
        };
        client.send(
            Message::ClientHello {
                version: PROTOCOL_VERSION,
            },
            &[],
        )?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !client.session.initialized && Instant::now() < deadline {
            let packet = client.recv()?;
            client.apply_handshake(&packet)?;
        }
        if !client.session.initialized {
            return Err(anyhow!("Handshake timed out"));
        }
        Ok(client)
    }

    fn apply_handshake(&mut self, packet: &Packet) -> Result<()> {
        let msg = Message::from_packet(packet)?;
        match msg {
            Message::ServerHello => {}
            Message::StartSession => self.session.initialized = true,
            Message::StartPrototype { id } => self.session.protocols.push(Protocol {
                id,
                name: String::new(),
                display_name: String::new(),
                path: String::new(),
                actions: Vec::new(),
                behaviors: Vec::new(),
            }),
            Message::PrototypeName { name } => {
                if let Some(p) = self.session.protocols.last_mut() {
                    p.name = name;
                }
            }
            Message::PrototypeDisplayName { name } => {
                if let Some(p) = self.session.protocols.last_mut() {
                    p.display_name = name;
                }
            }
            Message::PrototypePath { path } => {
                if let Some(p) = self.session.protocols.last_mut() {
                    p.path = path;
                }
            }
            Message::PrototypeAddAction { name, .. } => {
                if let Some(p) = self.session.protocols.last_mut() {
                    p.actions.push(name);
                }
            }
            Message::PrototypeAddBehavior {
                name, frequency, ..
            } => {
                if let Some(p) = self.session.protocols.last_mut() {
                    p.behaviors.push((name, frequency));
                }
            }
            Message::EnvironmentAnnouncement(env) => {
                self.session.environments.push(env);
            }
            Message::EnvironmentMascot {
                mascot_id,
                prototype_id,
            } => {
                let env = self.session.environments.last().map(|e| e.id).unwrap_or(0);
                self.session.mascots.push((env, mascot_id, prototype_id));
            }
            Message::Notice { message, parts, .. } => {
                self.session
                    .initialized_errors
                    .push(format!("{message} {:?}", parts));
            }
            _ => {}
        }
        Ok(())
    }

    /// Envía un mensaje con un `object_id` explícito.
    pub fn send_with_object(&self, message: Message, object_id: u32, fds: &[RawFd]) -> Result<()> {
        let mut packet = message.to_packet();
        packet.object_id = object_id;
        self.send_packet(packet, fds)
    }

    /// Envía un mensaje, pasando los fds en `SCM_RIGHTS`.
    pub fn send(&self, message: Message, fds: &[RawFd]) -> Result<()> {
        self.send_packet(message.to_packet(), fds)
    }

    /// Envía un mensaje con un `object_id` y `flags` explícitos (importación).
    pub fn send_flagged(
        &self,
        message: Message,
        object_id: u32,
        flags: u8,
        fds: &[RawFd],
    ) -> Result<()> {
        let mut packet = message.to_packet();
        packet.object_id = object_id;
        packet.flags = flags;
        self.send_packet(packet, fds)
    }

    fn send_packet(&self, mut packet: Packet, fds: &[RawFd]) -> Result<()> {
        packet.fds = fds.to_vec();
        let bytes = packet.encode();
        let iov = [IoSlice::new(&bytes)];
        let cmsgs = if fds.is_empty() {
            Vec::new()
        } else {
            vec![ControlMessage::ScmRights(fds)]
        };
        sendmsg::<UnixAddr>(
            self.socket.as_raw_fd(),
            &iov,
            &cmsgs,
            MsgFlags::empty(),
            None,
        )
        .context("Failed to send IPC packet")?;
        Ok(())
    }

    /// Recibe un paquete y sus fds (máximo 10, como el original).
    pub fn recv(&self) -> Result<Packet> {
        self.recv_with_flags(MsgFlags::empty())?
            .ok_or_else(|| anyhow!("No IPC packet available"))
    }

    /// Sondea un paquete sin bloquear; `None` si no hay nada pendiente.
    pub fn try_recv(&self) -> Result<Option<Packet>> {
        self.recv_with_flags(MsgFlags::MSG_DONTWAIT)
    }

    fn recv_with_flags(&self, flags: MsgFlags) -> Result<Option<Packet>> {
        let mut buf = vec![0u8; 65_536];
        let mut iov = [std::io::IoSliceMut::new(&mut buf)];
        let mut control = vec![0u8; nix::sys::socket::cmsg_space::<RawFd>() * 10];
        let received =
            match recvmsg::<UnixAddr>(self.socket.as_raw_fd(), &mut iov, Some(&mut control), flags)
            {
                Ok(received) => received,
                Err(nix::errno::Errno::EAGAIN) => return Ok(None),
                Err(err) => return Err(err).context("Failed to receive IPC packet"),
            };
        let received_len = received.bytes;
        let cmsgs: Vec<_> = received.cmsgs()?.collect();
        let mut packet = Packet::decode(&buf[..received_len])?;
        for cmsg in cmsgs {
            if let ControlMessageOwned::ScmRights(fds) = cmsg {
                packet.fds.extend(fds);
            }
        }
        Ok(Some(packet))
    }

    /// Despacha paquetes hasta que `predicate` sea verdadero o venza `timeout`.
    pub fn dispatch_until(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&Packet) -> bool,
    ) -> Result<Vec<Packet>> {
        let deadline = Instant::now() + timeout;
        let mut out = Vec::new();
        while Instant::now() < deadline {
            let packet = self.recv()?;
            let done = predicate(&packet);
            out.push(packet);
            if done {
                break;
            }
        }
        Ok(out)
    }
}

/// Imprime una `Notice` con el formato del logger Python.
pub fn print_notice(msg: &wl_ipc::Message) {
    if let wl_ipc::Message::Notice {
        severity,
        message,
        parts,
        ..
    } = msg
    {
        // El cliente Python traduce sólo estos dos avisos de configuración; el
        // resto llega ya con texto legible desde el daemon.
        let template = match message.as_str() {
            "config.warning.get" | "config.warning.set" => "Config has no key named \"{}\"",
            other => other,
        };
        let rendered = render_notice(template, parts);
        let prefix = match severity {
            0 => "INFO",
            1 => "WARNING",
            _ => "ERROR",
        };
        eprintln!("{prefix}:__main__:{rendered}");
    }
}

/// Equivalente a `str.format(*values)` del cliente Python.
pub fn render_notice(template: &str, parts: &[String]) -> String {
    let mut out = String::new();
    let mut chars = template.chars().peekable();
    let mut index = 0;
    while let Some(c) = chars.next() {
        if c == '{' {
            let mut field = String::new();
            while let Some(&next) = chars.peek() {
                chars.next();
                if next == '}' {
                    break;
                }
                field.push(next);
            }
            if let Ok(i) = field.parse::<usize>() {
                out.push_str(parts.get(i).map(String::as_str).unwrap_or(""));
            } else {
                out.push_str(parts.get(index).map(String::as_str).unwrap_or(""));
                index += 1;
            }
        } else {
            out.push(c);
        }
    }
    out
}
