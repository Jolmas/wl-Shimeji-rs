//! Backend Wayland nativo para `wl_shimeji`.
//!
//! Esta crate sustituye `src/environment.c` y `src/layer_surface.c` usando
//! `wayland-client`/`wayland-protocols` sin FFI. Expone una única estructura
//! [`Wayland`] que concentra la conexión, la cola de eventos y el estado de
//! superficies. El llamador (el demonio) es dueño del bucle principal: llama a
//! [`Wayland::poll`] con un timeout y a [`Wayland::render`] cuando una mascota
//! cambia de sprite o de posición.
//!
//! Notas de contrato:
//!
//! * `Environment::rect` es la geometría **lógica global** de la salida (con
//!   `xdg-output` cuando está disponible; si no, `wl_output.geometry / scale`).
//! * `WaylandEvent::Pointer` usa coordenadas locales de la salida, con el
//!   origen en la esquina superior izquierda. Súmale `Environment::rect.x/y`
//!   para obtener coordenadas globales.
//! * `WaylandEvent::Button::button` sigue la convención de
//!   `wl_actions::hotspot_click`: 0 izquierdo, 1 medio, 2 derecho.
//! * Las salidas se descubren en el registry inicial y también en altas/bajas
//!   dinámicas; un cambio emite `WaylandEvent::OutputsChanged`.

mod shm;
mod state;

use anyhow::Result;
use common::Rect;
use rustix::event::{poll as os_poll, PollFd, PollFlags, Timespec};
use std::time::Duration;
use wl_mascot::model::Mascot;

/// Información pública de una salida Wayland (`wl_output`).
#[derive(Clone, Debug, PartialEq)]
pub struct Environment {
    pub id: u32,
    pub name: String,
    /// Geometría lógica global (posición relativa incluida).
    pub rect: Rect,
    /// Escala efectiva usada para convertir píxeles de sprite a píxeles
    /// lógicos. Prefiere `wp_fractional_scale_v1` y cae a `wl_output.scale`.
    pub scale: f32,
}

/// Eventos entregados por [`Wayland::poll`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaylandEvent {
    /// Movimiento o entrada del puntero sobre una superficie del overlay.
    Pointer { x: i32, y: i32, output: u32 },
    /// Pulsación o liberación de botón. `button`: 0 izquierdo, 1 medio, 2 derecho.
    Button {
        button: u8,
        pressed: bool,
        output: u32,
    },
    /// Cambió el conjunto de salidas o su geometría.
    OutputsChanged,
    /// El compositor cerró una layer surface.
    Close,
}

/// Cliente Wayland: conexión, cola de eventos, salidas y superficies.
pub struct Wayland {
    queue: wayland_client::EventQueue<state::App>,
    state: state::App,
}

impl Wayland {
    /// Conecta con `$WAYLAND_DISPLAY`, enlaza los globals y espera el primer
    /// roundtrip para conocer tamaños y escalas de las salidas.
    ///
    /// Falla si faltan globals imprescindibles (`wl_compositor`, `wl_shm`,
    /// `wl_subcompositor`, `zwlr_layer_shell_v1`). El resto de protocolos son
    /// opcionales y su ausencia se degrada sin error.
    pub fn connect() -> Result<Self> {
        let (queue, state) = state::connect()?;
        Ok(Self { queue, state })
    }

    /// Despacha eventos pendientes durante como máximo `timeout_ms`.
    ///
    /// `timeout_ms < 0` espera hasta que haya eventos; `0` sondea sin bloquear.
    /// La llamada nunca bloquea más allá del timeout y no hace `busy-loop`:
    /// usa `prepare_read()` + `poll(2)` sobre el socket Wayland y aplica un
    /// fallback de 40 ms para los frames de mascotas.
    pub fn poll(&mut self, timeout_ms: i32, mut callback: impl FnMut(WaylandEvent)) {
        let _ = self.queue.flush();
        if self.queue.dispatch_pending(&mut self.state).is_err() {
            self.state.close();
        }
        self.deliver_events(&mut callback);

        if !self.state.closed {
            self.wait_and_dispatch(timeout_ms);
        }

        self.state.expire_frames();
        self.deliver_events(&mut callback);
        let _ = self.queue.flush();
    }

    /// Devuelve las salidas activas en el momento actual.
    pub fn outputs(&self) -> &[Environment] {
        self.state.outputs()
    }

    /// Dibuja una mascota en la salida `env_id`.
    ///
    /// El sprite se convierte a ARGB8888 premultiplicado en un buffer shm,
    /// se ata a la subsuperficie de esa mascota y se envía con `damage_buffer`.
    /// Los commits se agrupan por frame callback para no saturar al
    /// compositor; la posición se calcula en coordenadas locales de salida.
    pub fn render(&mut self, env_id: u32, mascot: &Mascot) {
        self.state.render(env_id, mascot);
        let _ = self.queue.flush();
    }

    /// Elimina la subsuperficie de una mascota descartada. El bucle del daemon
    /// detecta las mascotas que desaparecen del estado y llama a esto antes de
    /// renderizar las que quedan.
    pub fn remove_mascot(&mut self, env_id: u32, mascot_id: u32) {
        self.state.remove_mascot(env_id, mascot_id);
        let _ = self.queue.flush();
    }

    /// Activa/desactiva el modo selección: la capa pasa a capturar clics en
    /// toda la pantalla y el cursor se cambia a `crosshair`. Es lo equivalente
    /// a `environment_select_position()` del backend C.
    pub fn set_selection_mode(&mut self, active: bool) {
        self.state.set_selection_mode(active);
        let shape = if active { "crosshair" } else { "default" };
        let ids: Vec<u32> = self.state.outputs().iter().map(|e| e.id).collect();
        for id in ids {
            self.state.set_cursor(id, shape);
        }
        let _ = self.queue.flush();
    }

    /// Cambia la forma del cursor del puntero (wp-cursor-shape).
    ///
    /// Nombres aceptados: `default`, `pointer`, `hand`/`grab`, `grabbing`,
    /// `crosshair`, `text`, `move`, `wait`, `help`, `progress` y
    /// `deny`/`no_drop`. Si el protocolo no está disponible no hace nada.
    /// `env_id` se usa para ignorar llamadas a salidas que ya no existen.
    pub fn set_cursor(&mut self, env_id: u32, shape: &str) {
        self.state.set_cursor(env_id, shape);
        let _ = self.queue.flush();
    }

    fn deliver_events(&mut self, callback: &mut impl FnMut(WaylandEvent)) {
        for event in self.state.take_events() {
            callback(event);
        }
    }

    fn wait_and_dispatch(&mut self, timeout_ms: i32) {
        // El guard se crea antes de poll: sin él, otro lector podría consumir
        // el socket mientras tanto (ver docs de EventQueue::prepare_read).
        let Some(guard) = self.queue.prepare_read() else {
            // Otro lector tiene el guard: solo descargamos lo ya leído y
            // dormimos un poco para evitar un bucle activo.
            if timeout_ms != 0 {
                let ms = if timeout_ms < 0 {
                    1
                } else {
                    timeout_ms.min(10)
                } as u64;
                std::thread::sleep(Duration::from_millis(ms));
            }
            return;
        };

        let fd = guard.connection_fd();
        let mut fds = [PollFd::new(
            &fd,
            PollFlags::IN | PollFlags::ERR | PollFlags::HUP,
        )];
        let timeout = if timeout_ms < 0 {
            None
        } else {
            Some(Timespec {
                tv_sec: (timeout_ms / 1000) as i64,
                tv_nsec: ((timeout_ms % 1000) as i64) * 1_000_000,
            })
        };

        let ready = match os_poll(&mut fds, timeout.as_ref()) {
            Ok(n) => n > 0,
            Err(e) => {
                log::debug!("Wayland poll failed: {e}");
                false
            }
        };

        if ready {
            if let Err(e) = guard.read() {
                log::debug!("Wayland socket read failed: {e}");
                return;
            }
        } else {
            drop(guard); // cancela la lectura preparada
        }

        if self.queue.dispatch_pending(&mut self.state).is_err() {
            self.state.close();
        }
    }
}
