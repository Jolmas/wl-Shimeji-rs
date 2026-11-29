//! Conversión de sprites y creación de buffers `wl_shm`.
//!
//! El original C decodifica QOI a RGBA y escribe los bytes en orden
//! `B, G, R, A` (ARGB8888 nativo little-endian) premultiplicando por alfa con
//! `(canal * alfa + 127) / 255`. Mantener esa fórmula es importante: cualquier
//! otro redondeo cambia el color de los sprites semi-transparentes.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;

use anyhow::{anyhow, Result};
use rustix::fs::{memfd_create, MemfdFlags};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::{
    wl_shm::{self, WlShm},
    wl_shm_pool::WlShmPool,
};
use wayland_client::QueueHandle;

use crate::state::{App, BufferUdata};

/// Convierte un sprite RGBA a bytes listos para `WL_SHM_FORMAT_ARGB8888`.
///
/// El valor devuelto tiene exactamente `width * height * 4` bytes. Se comprueba
/// la longitud para no crear un buffer Wayland con un stride incorrecto.
pub(crate) fn rgba_to_argb8888_premul(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| anyhow!("sprite dimensions overflow"))?;
    if rgba.len() != expected {
        return Err(anyhow!(
            "sprite RGBA length {} does not match {}x{} ({} bytes)",
            rgba.len(),
            width,
            height,
            expected
        ));
    }

    let mut out = Vec::with_capacity(expected);
    for px in rgba.as_chunks::<4>().0 {
        let (r, g, b, a) = (px[0] as u32, px[1] as u32, px[2] as u32, px[3] as u32);
        out.push(((b * a + 127) / 255) as u8);
        out.push(((g * a + 127) / 255) as u8);
        out.push(((r * a + 127) / 255) as u8);
        out.push(a as u8);
    }
    Ok(out)
}

/// Crea un memfd, un `wl_shm_pool` y un `wl_buffer` ARGB8888.
///
/// El pool se destruye inmediatamente después de crear el buffer, igual que en
/// `layer_surface.c`: el buffer conserva su referencia al pool y el `File` se
/// mantiene vivo mientras el buffer exista. El identificador del slot se
/// asigna en `App` porque depende del índice en `App::buffers`.
pub(crate) fn create_shm_buffer(
    shm: &WlShm,
    qh: &QueueHandle<App>,
    width: i32,
    height: i32,
    bytes: &[u8],
    udata: BufferUdata,
) -> Option<(WlBuffer, File)> {
    if width <= 0 || height <= 0 || bytes.len() != (width as usize) * (height as usize) * 4 {
        return None;
    }

    let fd = memfd_create(
        "environment_factory_buffer",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )
    .ok()?;
    let mut file = File::from(fd);
    file.set_len(bytes.len() as u64).ok()?;
    file.seek(SeekFrom::Start(0)).ok()?;
    file.write_all(bytes).ok()?;
    file.seek(SeekFrom::Start(0)).ok()?;

    let pool: WlShmPool = shm.create_pool(file.as_fd(), bytes.len() as i32, qh, ());
    let buffer = pool.create_buffer(
        0,
        width,
        height,
        width * 4,
        wl_shm::Format::Argb8888,
        qh,
        udata,
    );
    pool.destroy();
    Some((buffer, file))
}

/// Reescribe un memfd ya existente sin crear un `wl_shm_pool` nuevo ni enviar
/// otro fd al compositor. Solo se usa después de `wl_buffer.release`, cuando el
/// compositor ya no está leyendo ese buffer. Evita que Umbriel acumule un fd
/// nuevo por frame (no cierra los que recibe y su memoria crece sin límite).
pub(crate) fn rewrite_shm_buffer(file: &File, bytes: &[u8]) -> Result<()> {
    file.write_all_at(bytes, 0)?;
    Ok(())
}
