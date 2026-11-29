//! Transporte `AF_UNIX`/`SOCK_SEQPACKET` con `SCM_RIGHTS`.

use anyhow::{Context, Result};
use nix::sys::socket::{
    accept, bind, cmsg_space, listen, recvmsg, sendmsg, socket, AddressFamily, ControlMessage,
    ControlMessageOwned, MsgFlags, SockFlag, SockType, UnixAddr,
};
use std::io::IoSlice;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use wl_ipc::Packet;

/// Extremo de un socket seqpacket.
#[derive(Clone, Debug)]
pub struct Seqpacket {
    fd: std::sync::Arc<OwnedFd>,
}

impl AsRawFd for Seqpacket {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl Seqpacket {
    /// Envuelve un fd ya abierto (por ejemplo el `-cfd` heredado de la CLI).
    pub fn from_owned(fd: OwnedFd) -> Self {
        Self {
            fd: std::sync::Arc::new(fd),
        }
    }

    fn from_raw(fd: RawFd) -> Self {
        Self::from_owned(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub fn connect(path: &Path) -> Result<Self> {
        let fd = socket(
            AddressFamily::Unix,
            SockType::SeqPacket,
            SockFlag::empty(),
            None,
        )?;
        nix::sys::socket::connect(fd.as_raw_fd(), &UnixAddr::new(path)?)?;
        // Conservar la propiedad del fd: `from_raw(fd.as_raw_fd())` dejaría
        // que el `OwnedFd` original cerrara el socket al salir de esta función.
        Ok(Self::from_owned(fd))
    }

    pub fn send_packet(&self, packet: &Packet) -> Result<()> {
        let data = packet.encode();
        let mut cmsgs = Vec::new();
        if !packet.fds.is_empty() {
            cmsgs.push(ControlMessage::ScmRights(&packet.fds));
        }
        sendmsg::<UnixAddr>(
            self.as_raw_fd(),
            &[IoSlice::new(&data)],
            &cmsgs,
            MsgFlags::empty(),
            None,
        )
        .context("sendmsg failed")?;
        Ok(())
    }

    /// Lee un datagrama. Devuelve `None` si no hay datos disponibles.
    pub fn recv_packet(&self) -> Result<Option<Packet>> {
        let mut buf = [0u8; 65_536];
        let mut iov = [std::io::IoSliceMut::new(&mut buf)];
        let mut cmsg = vec![0u8; cmsg_space::<RawFd>() * 10];
        let (len, fds) = {
            let received = match recvmsg::<UnixAddr>(
                self.as_raw_fd(),
                &mut iov,
                Some(&mut cmsg[..]),
                MsgFlags::empty(),
            ) {
                Ok(received) => received,
                Err(nix::errno::Errno::EAGAIN) => return Ok(None),
                Err(err) => return Err(err.into()),
            };
            let mut fds = Vec::new();
            for message in received.cmsgs()? {
                if let ControlMessageOwned::ScmRights(received_fds) = message {
                    fds.extend(received_fds);
                }
            }
            (received.bytes, fds)
        };
        if len < 8 {
            anyhow::bail!("short IPC header");
        }
        let mut packet = Packet::decode(&buf[..len])?;
        packet.fds = fds;
        Ok(Some(packet))
    }

    pub fn send(&self, data: &[u8]) -> Result<()> {
        use std::os::unix::io::AsRawFd;
        nix::sys::socket::send(self.as_raw_fd(), data, MsgFlags::empty()).context("send failed")?;
        Ok(())
    }

    pub fn recv(&self, buf: &mut [u8]) -> Result<usize> {
        use std::os::unix::io::AsRawFd;
        let received = nix::sys::socket::recv(self.as_raw_fd(), buf, MsgFlags::empty())
            .context("recv failed")?;
        Ok(received)
    }
}

/// Extremo servidor del socket.
pub struct Listener {
    fd: OwnedFd,
}

impl Listener {
    pub fn bind(path: &Path) -> Result<Self> {
        let fd = socket(
            AddressFamily::Unix,
            SockType::SeqPacket,
            SockFlag::empty(),
            None,
        )?;
        bind(fd.as_raw_fd(), &UnixAddr::new(path)?)?;
        listen(&fd, nix::sys::socket::Backlog::new(128)?)?;
        use nix::fcntl::{fcntl, FcntlArg::F_SETFL, OFlag};
        let flags = fcntl(&fd, nix::fcntl::FcntlArg::F_GETFL)?;
        fcntl(
            &fd,
            F_SETFL(OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK),
        )?;
        Ok(Self { fd })
    }

    pub fn accept(&self) -> Result<Seqpacket> {
        let fd = accept(self.fd.as_raw_fd()).context("accept failed")?;
        Ok(Seqpacket::from_raw(fd))
    }
}
