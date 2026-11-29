//! Estado interno del cliente Wayland.
//!
//! Diseño (equivalente al C de referencia, sin FFI):
//!
//! * Se crea un `zwlr_layer_surface_v1` anclado a los cuatro bordes por cada
//!   `wl_output`. Esa superficie es transparente y no recibe eventos; sirve de
//!   padre de las subsuperficies de las mascotas.
//! * Cada mascota renderizada obtiene una `wl_subsurface` desincronizada sobre
//!   esa superficie, con su propio `wp_viewport` opcional y un `wl_buffer`
//!   ARGB8888 premultiplicado creado en un memfd.
//! * Los eventos de entrada se traducen a `WaylandEvent` en cola; `poll` vacía
//!   la cola con un timeout real usando `EventQueue::prepare_read()` + `poll`.
//! * `wl_surface.frame` limita los commits a la cadencia del compositor. Como
//!   el C original era dirigido por un timer de 40 ms, ese mismo valor se usa
//!   como fallback si el compositor no envía callbacks.

use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use common::Rect;
use log::{debug, warn};
use wayland_client::globals::{registry_queue_init, GlobalList, GlobalListContents};
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_compositor::{self, WlCompositor};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_region::{self, WlRegion};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool;
use wayland_client::protocol::wl_subcompositor::{self, WlSubcompositor};
use wayland_client::protocol::wl_subsurface::{self, WlSubsurface};
use wayland_client::protocol::wl_surface::{self, WlSurface};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};

use wayland_protocols::wp::alpha_modifier::v1::client::{
    wp_alpha_modifier_surface_v1::{self, WpAlphaModifierSurfaceV1},
    wp_alpha_modifier_v1::{self, WpAlphaModifierV1},
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{self, Shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::{self, WpCursorShapeManagerV1},
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::{self, WpFractionalScaleManagerV1},
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::{self, WpViewport},
    wp_viewporter::{self, WpViewporter},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::{self, ZxdgOutputManagerV1},
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, ZwlrLayerSurfaceV1},
};

use wl_mascot::model::{Mascot, Sprite};

use crate::shm::{create_shm_buffer, rewrite_shm_buffer, rgba_to_argb8888_premul};
use crate::{Environment, WaylandEvent};

const WLR_NAMESPACE: &str = "wl_shimeji";
const FULL_OUTPUT_ANCHORS: Anchor = Anchor::Top
    .union(Anchor::Bottom)
    .union(Anchor::Left)
    .union(Anchor::Right);
const FRACTIONAL_SCALE_DENOM: f32 = 120.0;
const FRAME_FALLBACK: Duration = Duration::from_micros(40_000);
/// Marcador usado en `SurfaceUdata`/`FrameUdata` para la superficie de capa.
const ROOT_MASCOT: u32 = u32::MAX;

/// Conecta con `$WAYLAND_DISPLAY`, descubre globals y espera la primera ronda
/// de eventos (configuración de salidas y tamaños de layer surface).
pub(crate) fn connect() -> Result<(EventQueue<App>, App)> {
    let conn = Connection::connect_to_env().context("cannot connect to WAYLAND_DISPLAY")?;
    let (globals, mut queue) =
        registry_queue_init::<App>(&conn).context("cannot initialize Wayland registry")?;
    let qh = queue.handle();

    let compositor: WlCompositor =
        bind(&globals, &qh, ()).context("required global wl_compositor is missing")?;
    let shm: WlShm = bind(&globals, &qh, ()).context("required global wl_shm is missing")?;
    let subcompositor: WlSubcompositor =
        bind(&globals, &qh, ()).context("required global wl_subcompositor is missing")?;
    let layer_shell: ZwlrLayerShellV1 =
        bind(&globals, &qh, ()).context("required global zwlr_layer_shell_v1 is missing")?;

    // Opcionales: si no están, se degradan a escala entera / sin viewporter.
    let viewporter: Option<WpViewporter> = bind(&globals, &qh, ()).ok();
    let fractional_manager: Option<WpFractionalScaleManagerV1> = bind(&globals, &qh, ()).ok();
    let cursor_shape_manager: Option<WpCursorShapeManagerV1> = bind(&globals, &qh, ()).ok();
    let xdg_output_manager: Option<ZxdgOutputManagerV1> = bind(&globals, &qh, ()).ok();
    let alpha_modifier: Option<WpAlphaModifierV1> = bind(&globals, &qh, ()).ok();

    let empty_region = compositor.create_region(&qh, ());
    // Región vacía: el overlay no captura clics salvo en las mascotas.
    empty_region.subtract(0, 0, i32::MAX, i32::MAX);
    let selection_region = compositor.create_region(&qh, ());
    // `i32::MAX / 2` evita desbordar al sumar x + width en el compositor.
    selection_region.add(0, 0, i32::MAX / 2, i32::MAX / 2);

    let registry = globals.registry().clone();
    let mut app = App {
        registry,
        qh: qh.clone(),
        compositor,
        shm,
        subcompositor,
        layer_shell,
        viewporter,
        fractional_manager,
        cursor_shape_manager,
        xdg_output_manager,
        alpha_modifier,
        empty_region,
        selection_region,
        selection_active: false,
        public_outputs: Vec::new(),
        outputs: Vec::new(),
        buffers: Vec::new(),
        seats: Vec::new(),
        pointers: Vec::new(),
        events: VecDeque::new(),
        outputs_dirty: false,
        closed: false,
        close_queued: false,
        next_output_id: 0,
        unified: Rect::default(),
    };

    // `wl_output` y `wl_seat` pueden tener varias instancias: se enlazan por
    // nombre de global, no con `GlobalList::bind`.
    for global in globals.contents().clone_list() {
        if global.interface == WlOutput::interface().name {
            app.add_output(global.name, global.version);
        } else if global.interface == WlSeat::interface().name {
            app.add_seat(global.name, global.version);
        }
    }

    queue
        .roundtrip(&mut app)
        .context("initial Wayland roundtrip failed")?;
    Ok((queue, app))
}

fn bind<I, U>(globals: &GlobalList, qh: &QueueHandle<App>, udata: U) -> Result<I>
where
    I: Proxy + 'static,
    U: Send + Sync + 'static,
    App: Dispatch<I, U> + 'static,
{
    globals
        .bind(qh, 1..=I::interface().version, udata)
        .map_err(|e| anyhow!(e))
}

// ---------------------------------------------------------------------------
// Userdata
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub(crate) struct OutputUdata(pub(crate) u32);
#[derive(Clone, Copy, Debug)]
struct LayerUdata(u32);
#[derive(Clone, Copy, Debug)]
pub(crate) struct BufferUdata(pub(crate) usize);
#[derive(Clone, Copy, Debug)]
struct SeatUdata(usize);
#[derive(Clone, Copy, Debug)]
struct PointerUdata(usize);
#[derive(Clone, Copy, Debug)]
struct FrameUdata {
    output: u32,
    mascot: u32,
}
#[derive(Clone, Copy, Debug)]
struct SurfaceUdata {
    output: u32,
    mascot: u32,
}

impl fmt::Display for OutputUdata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "output#{}", self.0)
    }
}

// ---------------------------------------------------------------------------
// Estado
// ---------------------------------------------------------------------------

pub(crate) struct App {
    /// Registro del display, para enlazar salidas/seats dinámicos por nombre.
    registry: WlRegistry,
    qh: QueueHandle<App>,
    compositor: WlCompositor,
    shm: WlShm,
    subcompositor: WlSubcompositor,
    layer_shell: ZwlrLayerShellV1,
    viewporter: Option<WpViewporter>,
    fractional_manager: Option<WpFractionalScaleManagerV1>,
    cursor_shape_manager: Option<WpCursorShapeManagerV1>,
    xdg_output_manager: Option<ZxdgOutputManagerV1>,
    alpha_modifier: Option<WpAlphaModifierV1>,
    empty_region: WlRegion,
    /// Región completa de la superficie raíz, usada mientras hay una selección
    /// activa para poder elegir también puntos vacíos de la pantalla.
    selection_region: WlRegion,
    selection_active: bool,
    pub(crate) public_outputs: Vec<Environment>,
    outputs: Vec<OutputState>,
    buffers: Vec<Option<BufferSlot>>,
    seats: Vec<SeatState>,
    pointers: Vec<PointerState>,
    events: VecDeque<WaylandEvent>,
    outputs_dirty: bool,
    pub(crate) closed: bool,
    close_queued: bool,
    next_output_id: u32,
    /// Unión de las geometrías lógicas; se usa como geometría unificada.
    unified: Rect,
}

/// Los proxies `wl_output`, `zxdg_output_v1`, `wp_fractional_scale_v1` y
/// `zwlr_layer_surface_v1` se conservan vivos mientras la salida existe; el
/// backend Wayland solo mantiene objetos mientras haya un proxy fuerte.
#[allow(dead_code)]
struct OutputState {
    id: u32,
    registry_name: u32,
    alive: bool,
    name: String,
    wl_output: WlOutput,
    xdg_output: Option<ZxdgOutputV1>,
    fractional: Option<WpFractionalScaleV1>,
    layer: Option<ZwlrLayerSurfaceV1>,
    root: Option<WlSurface>,
    root_buffer: Option<usize>,
    root_frame_ready: bool,
    root_frame_pending: bool,
    configure_serial: Option<u32>,
    /// Tamaño lógico local (surface local) calculado desde `wl_output.mode`.
    width: i32,
    height: i32,
    /// `wl_output.scale`, usado como fallback.
    integer_scale: i32,
    /// Escala fraccional (1/120) cuando está disponible.
    fractional_scale: Option<f32>,
    scale: f32,
    geometry_position: (i32, i32),
    logical_position: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
    mascots: Vec<MascotSurface>,
}

/// Un `wl_subsurface` por mascota, con su último estado de renderizado.
/// `alpha` se conserva para sostener el objeto `wp_alpha_modifier_surface_v1`.
#[allow(dead_code)]
struct MascotSurface {
    id: u32,
    surface: WlSurface,
    subsurface: WlSubsurface,
    viewport: Option<WpViewport>,
    alpha: Option<WpAlphaModifierSurfaceV1>,
    /// Región de entrada construida a partir de los hotspots del sprite.
    region: WlRegion,
    pending: Option<RenderParams>,
    frame_ready: bool,
    frame_pending: bool,
    last_force: Instant,
    x: i32,
    y: i32,
}

#[derive(Clone)]
struct RenderParams {
    sprite: std::sync::Arc<Sprite>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

struct BufferSlot {
    buffer: WlBuffer,
    /// Mantiene vivo el memfd mientras el compositor use el buffer.
    file: File,
    width: i32,
    height: i32,
    sprite: Option<std::sync::Arc<Sprite>>,
    /// `true` tras `wl_buffer.release`: el compositor ya no lee este buffer y
    /// podemos reescribir su memfd y volver a adjuntarlo sin crear otro fd.
    released: bool,
}

/// `seat` y `pointer` se conservan para no liberar los proxies del backend.
#[allow(dead_code)]
struct SeatState {
    seat: WlSeat,
    pointer: Option<WlPointer>,
}

/// `seat_index` permite correlacionar capacidades y punteros del mismo seat.
#[allow(dead_code)]
struct PointerState {
    pointer: WlPointer,
    cursor: Option<WpCursorShapeDeviceV1>,
    seat_index: usize,
    output: Option<u32>,
    last_output: Option<u32>,
    surface_mascot: u32,
    enter_serial: u32,
    /// Posición global acumulada y última posición local, como en el C. Recalcular
    /// desde `surface_x/y` en cada motion realimenta el desplazamiento de la
    /// mascota arrastrada y hace que el puntero se dispare fuera de pantalla.
    x: i32,
    y: i32,
    surface_x: i32,
    surface_y: i32,
}

impl OutputState {
    fn scale(&self) -> f32 {
        if self.scale > 0.0 {
            self.scale
        } else {
            1.0
        }
    }

    /// Rectángulo lógico local, origen en la esquina superior izquierda.
    #[allow(dead_code)] // Geometría de referencia del C, aún no usada por el render.
    fn local_rect(&self) -> Rect {
        let scale = self.scale();
        let width = self
            .logical_size
            .map(|(w, _)| w)
            .unwrap_or_else(|| (self.width as f32 / scale).round() as i32);
        let height = self
            .logical_size
            .map(|(_, h)| h)
            .unwrap_or_else(|| (self.height as f32 / scale).round() as i32);
        Rect::new(0, 0, width.max(1), height.max(1))
    }

    /// Workarea publicada por `zwlr_layer_surface_v1`: su tamaño procede del
    /// `configure` del compositor, no del modo de `wl_output`. El original C
    /// usa esta geometría para `yconv` y para anunciar cada entorno al IPC;
    /// usar el modo del monitor deja las mascotas desplazadas hacia abajo por
    /// el alto del panel (por ejemplo 1080 frente a 993).
    fn workarea_rect(&self) -> Rect {
        let scale = self.scale();
        let (x, y) = self.logical_position.unwrap_or((
            (self.geometry_position.0 as f32 / scale).round() as i32,
            (self.geometry_position.1 as f32 / scale).round() as i32,
        ));
        Rect::new(
            x,
            y,
            (self.width as f32 / scale).round().max(1.0) as i32,
            (self.height as f32 / scale).round().max(1.0) as i32,
        )
    }

    /// Rectángulo lógico global. Con `xdg-output` se usan posición y tamaño
    /// lógicos; sin él se divide la geometría de `wl_output` por la escala.
    #[allow(dead_code)] // Geometría de referencia del C, aún no usada por el render.
    fn global_rect(&self) -> Rect {
        let local = self.local_rect();
        let scale = self.scale();
        let (x, y) = self.logical_position.unwrap_or((
            (self.geometry_position.0 as f32 / scale).round() as i32,
            (self.geometry_position.1 as f32 / scale).round() as i32,
        ));
        Rect::new(x, y, local.width, local.height)
    }

    fn recompute_scale(&mut self) {
        self.scale = self
            .fractional_scale
            .or({
                if self.integer_scale > 0 {
                    Some(self.integer_scale as f32)
                } else {
                    None
                }
            })
            .unwrap_or(1.0)
            .max(0.01);
    }
}

// ---------------------------------------------------------------------------
// API pública delegada
// ---------------------------------------------------------------------------

impl App {
    pub(crate) fn outputs(&self) -> &[Environment] {
        &self.public_outputs
    }

    /// Geometría unificada (unión de las salidas activas). Se mantiene como
    /// dato derivado para consumidores que necesitan el rectángulo global;
    /// `outputs()` ya expone los rectángulos individuales.
    #[allow(dead_code)]
    pub(crate) fn unified_geometry(&self) -> Rect {
        self.unified
    }

    /// Extrae los eventos pendientes. `OutputsChanged` se genera como máximo
    /// una vez por ronda de `poll`, aunque hayan cambiado varias propiedades.
    pub(crate) fn take_events(&mut self) -> Vec<WaylandEvent> {
        if self.outputs_dirty {
            self.events.push_back(WaylandEvent::OutputsChanged);
            self.outputs_dirty = false;
        }
        if self.closed && !self.close_queued {
            self.events.push_back(WaylandEvent::Close);
            self.close_queued = true;
        }
        self.events.drain(..).collect()
    }

    pub(crate) fn expire_frames(&mut self) {
        let now = Instant::now();
        let mut pending = Vec::new();
        for (oi, out) in self.outputs.iter().enumerate() {
            if !out.alive {
                continue;
            }
            for (mi, mascot) in out.mascots.iter().enumerate() {
                if mascot.pending.is_some()
                    && !mascot.frame_ready
                    && now.duration_since(mascot.last_force) >= FRAME_FALLBACK
                {
                    pending.push((oi, mi));
                }
            }
        }
        for (oi, mi) in pending {
            if let Some(out) = self.outputs.get_mut(oi) {
                if let Some(mascot) = out.mascots.get_mut(mi) {
                    mascot.frame_ready = true;
                }
            }
            self.flush_mascot(oi, mi);
        }
    }

    pub(crate) fn render(&mut self, env_id: u32, mascot: &Mascot) {
        let Some(oi) = self.output_index(env_id) else {
            warn!("render: unknown Wayland output {env_id}");
            return;
        };
        let mi = self.outputs[oi]
            .mascots
            .iter()
            .position(|m| m.id == mascot.id)
            .or_else(|| self.create_mascot_surface(oi, mascot.id));
        let Some(mi) = mi else { return };

        let Some(sprite) = mascot.sprite() else {
            self.outputs[oi].mascots[mi].pending = None;
            let surface = self.outputs[oi].mascots[mi].surface.clone();
            // Mascota oculta: no captura eventos (igual que `unmap` en C).
            surface.set_input_region(Some(&self.empty_region));
            surface.attach(None, 0, 0);
            surface.commit();
            return;
        };

        let out = &self.outputs[oi];
        let scale = out.scale();
        let workarea = out.workarea_rect();

        // Igual que el C: la región de entrada es la caja de píxeles opacos del
        // sprite (`_find_ireg`), no la lista de hotspots. Los hotspots sólo
        // seleccionan comportamientos; si no los hay, la mascota debe seguir
        // siendo pulsable en todo el dibujo.
        self.apply_input_region(oi, mi, &[sprite.input_region], scale);

        let width = sprite.width.max(1) as i32;
        let height = sprite.height.max(1) as i32;
        let (x, y) = mascot
            .render_position(workarea.height, scale)
            .unwrap_or((0, 0));
        let params = RenderParams {
            sprite,
            // y se invierte porque wl_output crece hacia abajo y el modelo de
            // mascotas usa el suelo como origen (igual que `yconv` en C).
            x,
            y,
            width,
            height,
        };
        self.outputs[oi].mascots[mi].pending = Some(params);
        self.request_mascot_frame(oi, mi);
        self.flush_mascot(oi, mi);
    }

    pub(crate) fn set_cursor(&mut self, env_id: u32, shape: &str) {
        if self.output_index(env_id).is_none() {
            return;
        }
        let shape = shape_from_name(shape);
        for pointer in &self.pointers {
            if pointer.enter_serial == 0 || pointer.cursor.is_none() {
                continue;
            }
            if pointer.output.is_some_and(|o| o != env_id) {
                continue;
            }
            if let Some(cursor) = &pointer.cursor {
                cursor.set_shape(pointer.enter_serial, shape);
            }
        }
    }

    /// Oculta y libera la subsuperficie de una mascota que ya no existe en el
    /// estado del demonio. Sin esto, `Message::Dispose` eliminaba la mascota del
    /// modelo pero el último frame seguía en pantalla (congelado).
    pub(crate) fn remove_mascot(&mut self, env_id: u32, mascot_id: u32) {
        let Some(oi) = self.output_index(env_id) else {
            return;
        };
        let Some(mi) = self.outputs[oi]
            .mascots
            .iter()
            .position(|m| m.id == mascot_id)
        else {
            return;
        };
        let surface = self.outputs[oi].mascots[mi].surface.clone();
        self.outputs[oi].mascots.remove(mi);

        surface.set_input_region(Some(&self.empty_region));
        surface.attach(None, 0, 0);
        surface.commit();
    }

    /// Activa/desactiva la captura de clics en toda la superficie de capa,
    /// necesaria para elegir un punto vacío durante una selección.
    pub(crate) fn set_selection_mode(&mut self, active: bool) {
        if self.selection_active == active {
            return;
        }
        self.selection_active = active;
        let region = if active {
            self.selection_region.clone()
        } else {
            self.empty_region.clone()
        };
        for output in &self.outputs {
            if let Some(root) = &output.root {
                root.set_input_region(Some(&region));
                root.commit();
            }
        }
    }

    pub(crate) fn close(&mut self) {
        if !self.closed {
            debug!("Wayland layer surface closed");
            self.closed = true;
        }
    }

    // -----------------------------------------------------------------------
    // Internos
    // -----------------------------------------------------------------------

    fn output_index(&self, id: u32) -> Option<usize> {
        self.outputs.iter().position(|o| o.alive && o.id == id)
    }

    fn add_output(&mut self, registry_name: u32, version: u32) {
        let id = self.next_output_id;
        self.next_output_id += 1;
        let version = version.clamp(1, WlOutput::interface().version);
        let udata = OutputUdata(id);
        let wl_output: WlOutput = self.registry.bind(registry_name, version, &self.qh, udata);

        let root = self.compositor.create_surface(
            &self.qh,
            SurfaceUdata {
                output: id,
                mascot: ROOT_MASCOT,
            },
        );
        let layer = self.layer_shell.get_layer_surface(
            &root,
            Some(&wl_output),
            Layer::Overlay,
            WLR_NAMESPACE.to_string(),
            &self.qh,
            LayerUdata(id),
        );
        layer.set_anchor(FULL_OUTPUT_ANCHORS);
        layer.set_size(0, 0); // el compositor asigna todo el output
        root.commit();

        let fractional = self
            .fractional_manager
            .as_ref()
            .map(|m| m.get_fractional_scale(&root, &self.qh, udata));
        let xdg_output = self
            .xdg_output_manager
            .as_ref()
            .map(|m| m.get_xdg_output(&wl_output, &self.qh, udata));

        self.outputs.push(OutputState {
            id,
            registry_name,
            alive: true,
            name: String::new(),
            wl_output,
            xdg_output,
            fractional,
            layer: Some(layer),
            root: Some(root),
            root_buffer: None,
            root_frame_ready: false,
            root_frame_pending: false,
            configure_serial: None,
            width: 0,
            height: 0,
            integer_scale: 1,
            fractional_scale: None,
            scale: 1.0,
            geometry_position: (0, 0),
            logical_position: None,
            logical_size: None,
            mascots: Vec::new(),
        });
        self.mark_outputs_changed();
    }

    fn add_seat(&mut self, registry_name: u32, version: u32) {
        let seat_index = self.seats.len();
        let version = version.clamp(1, WlSeat::interface().version);
        let seat: WlSeat =
            self.registry
                .bind(registry_name, version, &self.qh, SeatUdata(seat_index));
        self.seats.push(SeatState {
            seat,
            pointer: None,
        });
    }

    fn create_pointer(&mut self, seat_index: usize, seat: &WlSeat) {
        if self
            .seats
            .get(seat_index)
            .and_then(|s| s.pointer.as_ref())
            .is_some()
        {
            return; // algunos compositores repiten la capacidad
        }
        let pointer_index = self.pointers.len();
        let pointer: WlPointer = seat.get_pointer(&self.qh, PointerUdata(pointer_index));
        let cursor = self
            .cursor_shape_manager
            .as_ref()
            .map(|m| m.get_pointer(&pointer, &self.qh, PointerUdata(pointer_index)));
        self.seats[seat_index].pointer = Some(pointer.clone());
        self.pointers.push(PointerState {
            pointer,
            cursor,
            seat_index,
            output: None,
            last_output: None,
            surface_mascot: ROOT_MASCOT,
            enter_serial: 0,
            x: 0,
            y: 0,
            surface_x: 0,
            surface_y: 0,
        });
    }

    fn remove_output(&mut self, registry_name: u32) {
        let Some(oi) = self
            .outputs
            .iter()
            .position(|o| o.registry_name == registry_name && o.alive)
        else {
            return;
        };
        self.outputs[oi].alive = false;
        self.mark_outputs_changed();
    }

    fn mark_outputs_changed(&mut self) {
        self.outputs_dirty = true;
        self.refresh_outputs();
    }

    /// Recalcula `Environment`s y la geometría unificada (unión de salidas).
    fn refresh_outputs(&mut self) {
        let mut public = Vec::new();
        for out in &self.outputs {
            if !out.alive {
                continue;
            }
            public.push(Environment {
                id: out.id,
                name: if out.name.is_empty() {
                    format!("output-{}", out.id)
                } else {
                    out.name.clone()
                },
                rect: out.workarea_rect(),
                scale: out.scale(),
            });
        }

        let mut unified = Rect::default();
        let mut first = true;
        for env in &public {
            if first {
                unified = env.rect;
                first = false;
            } else {
                unified = union_rect(unified, env.rect);
            }
        }
        self.unified = unified;

        if public != self.public_outputs {
            self.public_outputs = public;
            self.outputs_dirty = true;
        }
    }

    /// Reconstruye la región de entrada de una subsuperficie desde los
    /// hotspots del sprite. Las coordenadas del hotspot están en píxeles de
    /// buffer y se dividen por la escala efectiva, como en el original C.
    fn apply_input_region(&self, oi: usize, mi: usize, hotspots: &[Rect], scale: f32) {
        let mascot = &self.outputs[oi].mascots[mi];
        let region = &mascot.region;
        // `wl_region` no tiene operación "clear": restar el plano completo
        // deja la región vacía antes de añadir los rectángulos actuales.
        region.subtract(0, 0, i32::MAX, i32::MAX);
        let scale = scale.max(0.01);
        for hotspot in hotspots {
            if hotspot.width <= 0 || hotspot.height <= 0 {
                continue;
            }
            region.add(
                (hotspot.x as f32 / scale).round() as i32,
                (hotspot.y as f32 / scale).round() as i32,
                ((hotspot.width as f32 / scale).round() as i32).max(1),
                ((hotspot.height as f32 / scale).round() as i32).max(1),
            );
        }
        mascot.surface.set_input_region(Some(region));
    }

    fn create_mascot_surface(&mut self, oi: usize, mascot_id: u32) -> Option<usize> {
        let out = &self.outputs[oi];
        let parent = out.root.clone()?;
        let output_id = out.id;
        let surface = self.compositor.create_surface(
            &self.qh,
            SurfaceUdata {
                output: output_id,
                mascot: mascot_id,
            },
        );
        let subsurface = self
            .subcompositor
            .get_subsurface(&surface, &parent, &self.qh, ());
        subsurface.set_position(0, 0);

        let viewport = self
            .viewporter
            .as_ref()
            .map(|vp| vp.get_viewport(&surface, &self.qh, ()));
        let alpha = self.alpha_modifier.as_ref().map(|manager| {
            let alpha = manager.get_surface(&surface, &self.qh, ());
            alpha.set_multiplier(u32::MAX);
            alpha
        });
        let region = self.compositor.create_region(&self.qh, ());

        self.outputs[oi].mascots.push(MascotSurface {
            id: mascot_id,
            surface,
            subsurface,
            viewport,
            alpha,
            region,
            pending: None,
            frame_ready: false,
            frame_pending: false,
            last_force: Instant::now(),
            x: 0,
            y: 0,
        });
        Some(self.outputs[oi].mascots.len() - 1)
    }

    fn request_root_frame(&mut self, oi: usize) {
        if self.outputs[oi].root_frame_pending {
            return;
        }
        let Some(root) = self.outputs[oi].root.clone() else {
            return;
        };
        let id = self.outputs[oi].id;
        root.frame(
            &self.qh,
            FrameUdata {
                output: id,
                mascot: ROOT_MASCOT,
            },
        );
        self.outputs[oi].root_frame_pending = true;
    }

    fn request_mascot_frame(&mut self, oi: usize, mi: usize) {
        if self.outputs[oi].mascots[mi].frame_pending {
            return;
        }
        let udata = FrameUdata {
            output: self.outputs[oi].id,
            mascot: self.outputs[oi].mascots[mi].id,
        };
        self.outputs[oi].mascots[mi].surface.frame(&self.qh, udata);
        self.outputs[oi].mascots[mi].frame_pending = true;
    }

    fn create_buffer(
        &mut self,
        width: i32,
        height: i32,
        bytes: &[u8],
        sprite: Option<std::sync::Arc<Sprite>>,
    ) -> Option<usize> {
        // Reutiliza el memfd de un slot ya liberado con las mismas dimensiones.
        // Crear un memfd nuevo en cada frame hacía que Umbriel acumulara un fd
        // de 64 KiB por buffer (no los cierra al recibir `release`) y creciera
        // sin límite hasta agotar la RAM.
        let reusable = self.buffers.iter_mut().enumerate().find(|(_, slot)| {
            slot.as_ref()
                .is_some_and(|slot| slot.released && slot.width == width && slot.height == height)
        });
        if let Some((id, slot)) = reusable {
            if let Some(slot) = slot.as_mut() {
                if rewrite_shm_buffer(&slot.file, bytes).is_ok() {
                    slot.sprite = sprite;
                    slot.released = false;
                    return Some(id);
                }
            }
        }

        let id = self
            .buffers
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.buffers.len());
        let (buffer, file) =
            create_shm_buffer(&self.shm, &self.qh, width, height, bytes, BufferUdata(id))?;
        let slot = Some(BufferSlot {
            buffer,
            file,
            width,
            height,
            sprite,
            released: false,
        });
        if id == self.buffers.len() {
            self.buffers.push(slot);
        } else {
            self.buffers[id] = slot;
        }
        Some(id)
    }

    fn buffer_for_sprite(&mut self, sprite: &std::sync::Arc<Sprite>) -> Option<usize> {
        let width = sprite.width.max(1) as i32;
        let height = sprite.height.max(1) as i32;
        if let Some(id) = self.buffers.iter().position(|slot| {
            slot.as_ref().is_some_and(|slot| {
                slot.released
                    && slot.width == width
                    && slot.height == height
                    && slot
                        .sprite
                        .as_ref()
                        .is_some_and(|s| std::sync::Arc::ptr_eq(s, sprite))
            })
        }) {
            if let Some(slot) = self.buffers[id].as_mut() {
                slot.released = false;
            }
            return Some(id);
        }
        let argb = match rgba_to_argb8888_premul(&sprite.rgba, sprite.width, sprite.height) {
            Ok(bytes) => bytes,
            Err(e) => {
                warn!("cannot convert sprite to ARGB8888: {e}");
                return None;
            }
        };
        self.create_buffer(width, height, &argb, Some(sprite.clone()))
    }

    /// Aplica un render pendiente. Se llama desde `render`, desde el callback
    /// de frame y desde el fallback de 40 ms de `poll`.
    fn flush_mascot(&mut self, oi: usize, mi: usize) {
        if !self.outputs[oi].mascots[mi].frame_ready {
            return;
        }
        let Some(params) = self.outputs[oi].mascots[mi].pending.clone() else {
            self.outputs[oi].mascots[mi].frame_ready = false;
            return;
        };
        let Some(buffer_id) = self.buffer_for_sprite(&params.sprite) else {
            return;
        };
        let Some(slot) = self.buffers.get(buffer_id).and_then(|s| s.as_ref()) else {
            return;
        };
        let buffer = slot.buffer.clone();

        let out = &self.outputs[oi];
        let mascot = &out.mascots[mi];
        let surface = mascot.surface.clone();
        let subsurface = mascot.subsurface.clone();
        let viewport = mascot.viewport.clone();
        let integer_scale = out.integer_scale.max(1);
        let scale = out.scale();

        surface.attach(Some(&buffer), 0, 0);
        // Igual que el C: dañar toda la superficie. `damage_buffer` con el
        // tamaño exacto del sprite no basta cuando hay `wp_viewport`: el
        // compositor no publica el buffer y la mascota no llega a verse.
        surface.damage(0, 0, i32::MAX, i32::MAX);
        // La región de entrada se actualiza en `render` con los hotspots del
        // sprite; aquí solo se publica el nuevo buffer.

        if let Some(viewport) = viewport {
            // viewporter desacopla píxeles de buffer y tamaño lógico.
            let dw = ((params.width as f32 / scale).round() as i32).max(1);
            let dh = ((params.height as f32 / scale).round() as i32).max(1);
            viewport.set_destination(dw, dh);
        } else {
            surface.set_buffer_scale(integer_scale);
        }

        subsurface.set_position(params.x, params.y);
        surface.commit();
        // El original confirma el surface raíz para aplicar el estado de las
        // subsuperficies sincronizadas (equivale a `environment_commit`).
        if let Some(root) = self.outputs[oi].root.clone() {
            root.commit();
        }

        let mascot = &mut self.outputs[oi].mascots[mi];
        mascot.x = params.x;
        mascot.y = params.y;
        mascot.frame_ready = false;
        mascot.last_force = Instant::now();
    }

    fn on_root_configure(&mut self, id: u32, serial: u32, width: i32, height: i32) {
        let Some(oi) = self.output_index(id) else {
            return;
        };
        self.outputs[oi].configure_serial = Some(serial);
        if width <= 0 || height <= 0 {
            return;
        }
        self.outputs[oi].width = width;
        self.outputs[oi].height = height;

        // Transparente: el buffer del surface raíz no debe tapar a las
        // subsurfaces con un rectángulo opaco (negro en ARGB8888).
        let bytes = vec![0u8; (width as usize) * (height as usize) * 4];
        let buffer_id = self.create_buffer(width, height, &bytes, None);
        let Some(buffer_id) = buffer_id else { return };
        self.outputs[oi].root_buffer = Some(buffer_id);

        let buffer = self.buffers[buffer_id].as_ref().map(|s| s.buffer.clone());
        let root = self.outputs[oi].root.clone();
        let region = if self.selection_active {
            self.selection_region.clone()
        } else {
            self.empty_region.clone()
        };
        if let (Some(buffer), Some(root)) = (buffer, root) {
            root.attach(Some(&buffer), 0, 0);
            root.set_input_region(Some(&region));
            root.damage(0, 0, width, height);
            root.commit();
        }
        self.request_root_frame(oi);
        self.refresh_outputs();
    }
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = (a.x + a.width).max(b.x + b.width);
    let bottom = (a.y + a.height).max(b.y + b.height);
    Rect::new(x, y, right - x, bottom - y)
}

/// Traduce los nombres usados por los hotspots (`pointer`, `hand`, ...) a
/// `wp_cursor_shape_v1`. Nombres desconocidos caen en `default`.
fn shape_from_name(shape: &str) -> Shape {
    match shape.trim().to_ascii_lowercase().as_str() {
        "pointer" | "link" => Shape::Pointer,
        "hand" | "grab" => Shape::Grab,
        "grabbing" => Shape::Grabbing,
        "crosshair" => Shape::Crosshair,
        "text" => Shape::Text,
        "move" => Shape::Move,
        "wait" | "busy" => Shape::Wait,
        "help" => Shape::Help,
        "progress" => Shape::Progress,
        "deny" | "no_drop" | "not_allowed" => Shape::NoDrop,
        _ => Shape::Default,
    }
}

/// Código de botón Linux -> índice usado por `wl_actions::hotspot_click`.
fn button_index(button: u32) -> u8 {
    match button {
        0x110 => 0, // BTN_LEFT
        0x112 => 1, // BTN_MIDDLE
        0x111 => 2, // BTN_RIGHT
        _ => 3,
    }
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

impl Dispatch<WlRegistry, GlobalListContents> for App {
    fn event(
        state: &mut App,
        proxy: &WlRegistry,
        event: wl_registry::Event,
        _contents: &GlobalListContents,
        _conn: &Connection,
        qh: &QueueHandle<App>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == WlOutput::interface().name {
                    state.add_output(name, version);
                } else if interface == WlSeat::interface().name {
                    state.add_seat(name, version);
                }
                let _ = (proxy, qh);
            }
            wl_registry::Event::GlobalRemove { name } => state.remove_output(name),
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, OutputUdata> for App {
    fn event(
        state: &mut App,
        _proxy: &WlOutput,
        event: wl_output::Event,
        udata: &OutputUdata,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        let Some(oi) = state.output_index(udata.0) else {
            return;
        };
        let mut changed = false;
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                state.outputs[oi].geometry_position = (x, y);
                changed = true;
            }
            wl_output::Event::Mode { width, height, .. } => {
                if width > 0 && height > 0 {
                    state.outputs[oi].width = width;
                    state.outputs[oi].height = height;
                    changed = true;
                }
            }
            wl_output::Event::Scale { factor } => {
                state.outputs[oi].integer_scale = factor;
                state.outputs[oi].recompute_scale();
                changed = true;
            }
            wl_output::Event::Name { name } => {
                state.outputs[oi].name = name;
                changed = true;
            }
            wl_output::Event::Description { .. } => {}
            wl_output::Event::Done => {}
            _ => {}
        }
        if changed {
            state.refresh_outputs();
        }
    }
}

impl Dispatch<ZxdgOutputV1, OutputUdata> for App {
    fn event(
        state: &mut App,
        _proxy: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        udata: &OutputUdata,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        let Some(oi) = state.output_index(udata.0) else {
            return;
        };
        let mut changed = false;
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                state.outputs[oi].logical_position = Some((x, y));
                changed = true;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                if width > 0 && height > 0 {
                    state.outputs[oi].logical_size = Some((width, height));
                    changed = true;
                }
            }
            zxdg_output_v1::Event::Name { name } if state.outputs[oi].name.is_empty() => {
                state.outputs[oi].name = name;
                changed = true;
            }
            zxdg_output_v1::Event::Done
            | zxdg_output_v1::Event::Description { .. }
            | zxdg_output_v1::Event::Name { .. } => {}
            _ => {}
        }
        if changed {
            state.refresh_outputs();
        }
    }
}

impl Dispatch<WpFractionalScaleV1, OutputUdata> for App {
    fn event(
        state: &mut App,
        _proxy: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        udata: &OutputUdata,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if scale == 0 {
                return;
            }
            if let Some(oi) = state.output_index(udata.0) {
                state.outputs[oi].fractional_scale = Some(scale as f32 / FRACTIONAL_SCALE_DENOM);
                state.outputs[oi].recompute_scale();
                state.refresh_outputs();
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, LayerUdata> for App {
    fn event(
        state: &mut App,
        proxy: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        udata: &LayerUdata,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                proxy.ack_configure(serial);
                state.on_root_configure(udata.0, serial, width as i32, height as i32);
            }
            zwlr_layer_surface_v1::Event::Closed => state.close(),
            _ => {}
        }
    }
}

impl Dispatch<WlSurface, SurfaceUdata> for App {
    fn event(
        _state: &mut App,
        _proxy: &WlSurface,
        _event: wl_surface::Event,
        _udata: &SurfaceUdata,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        // `wl_surface.enter/leave` no aportan nada: el puntero ya informa de
        // la superficie bajo él.
    }
}

impl Dispatch<WlSeat, SeatUdata> for App {
    fn event(
        state: &mut App,
        proxy: &WlSeat,
        event: wl_seat::Event,
        udata: &SeatUdata,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            if capabilities.contains(wl_seat::Capability::Pointer) {
                state.create_pointer(udata.0, proxy);
            }
        }
    }
}

impl Dispatch<WlPointer, PointerUdata> for App {
    fn event(
        state: &mut App,
        _proxy: &WlPointer,
        event: wl_pointer::Event,
        udata: &PointerUdata,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        let pi = udata.0;
        if pi >= state.pointers.len() {
            return;
        }
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                let (output, mascot) = surface_data(&surface);
                let offset = surface_offset(state, output, mascot);
                let pointer = &mut state.pointers[pi];
                pointer.enter_serial = serial;
                pointer.output = Some(output);
                pointer.last_output = Some(output);
                pointer.surface_mascot = mascot;
                pointer.surface_x = surface_x as i32;
                pointer.surface_y = surface_y as i32;
                pointer.x = pointer.surface_x + offset.0;
                pointer.y = pointer.surface_y + offset.1;
                state.events.push_back(WaylandEvent::Pointer {
                    x: pointer.x,
                    y: pointer.y,
                    output,
                });
            }
            wl_pointer::Event::Leave { .. } => {
                // No hay variante `Leave` en la API pública: se limpia el
                // objetivo y se conserva la última salida para botones.
                let pointer = &mut state.pointers[pi];
                pointer.output = None;
                pointer.surface_mascot = ROOT_MASCOT;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let pointer = &mut state.pointers[pi];
                let Some(output) = pointer.output.or(pointer.last_output) else {
                    return;
                };
                // Equivale a `global_x += x - surface_x` del C: la posición
                // global se acumula con deltas locales, sin depender del offset
                // de la subsuperficie que se está moviendo.
                pointer.x += surface_x as i32 - pointer.surface_x;
                pointer.y += surface_y as i32 - pointer.surface_y;
                pointer.surface_x = surface_x as i32;
                pointer.surface_y = surface_y as i32;
                state.events.push_back(WaylandEvent::Pointer {
                    x: pointer.x,
                    y: pointer.y,
                    output,
                });
            }
            wl_pointer::Event::Button {
                button,
                state: button_state,
                ..
            } => {
                let pointer = &state.pointers[pi];
                let Some(output) = pointer.output.or(pointer.last_output) else {
                    return;
                };
                let pressed =
                    matches!(button_state, WEnum::Value(wl_pointer::ButtonState::Pressed));
                state.events.push_back(WaylandEvent::Button {
                    button: button_index(button),
                    pressed,
                    output,
                });
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, FrameUdata> for App {
    fn event(
        state: &mut App,
        _proxy: &WlCallback,
        event: wl_callback::Event,
        udata: &FrameUdata,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        if !matches!(event, wl_callback::Event::Done { .. }) {
            return;
        }
        let Some(oi) = state.output_index(udata.output) else {
            return;
        };
        if udata.mascot == ROOT_MASCOT {
            state.outputs[oi].root_frame_pending = false;
            state.outputs[oi].root_frame_ready = true;
            return;
        }
        let Some(mi) = state.outputs[oi]
            .mascots
            .iter()
            .position(|m| m.id == udata.mascot)
        else {
            return;
        };
        state.outputs[oi].mascots[mi].frame_pending = false;
        state.outputs[oi].mascots[mi].frame_ready = true;
        state.flush_mascot(oi, mi);
        // Si queda otro frame pendiente, se pide el siguiente callback.
        if state.outputs[oi].mascots[mi].pending.is_some() {
            state.request_mascot_frame(oi, mi);
        }
    }
}

impl Dispatch<WlBuffer, BufferUdata> for App {
    fn event(
        state: &mut App,
        _proxy: &WlBuffer,
        event: wl_buffer::Event,
        udata: &BufferUdata,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            // No soltamos el slot: conservamos el `wl_buffer` y su memfd para
            // reutilizarlos en el siguiente frame. Antes se ponía a `None` y
            // `create_buffer` fabricaba un memfd nuevo en cada release.
            if let Some(slot) = state.buffers.get_mut(udata.0).and_then(Option::as_mut) {
                slot.released = true;
            }
        }
    }
}

impl Dispatch<WpCursorShapeDeviceV1, PointerUdata> for App {
    fn event(
        _state: &mut App,
        _proxy: &WpCursorShapeDeviceV1,
        _event: wp_cursor_shape_device_v1::Event,
        _udata: &PointerUdata,
        _conn: &Connection,
        _qh: &QueueHandle<App>,
    ) {
        // wp_cursor_shape_device_v1 no emite eventos.
    }
}

// Interfaces sin eventos que se ignoran.
delegate_noop!(App: wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: wl_shm_pool::WlShmPool);
delegate_noop!(App: wl_region::WlRegion);
delegate_noop!(App: wl_subcompositor::WlSubcompositor);
delegate_noop!(App: wl_subsurface::WlSubsurface);
delegate_noop!(App: zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(App: wp_viewporter::WpViewporter);
delegate_noop!(App: wp_viewport::WpViewport);
delegate_noop!(App: wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(App: wp_cursor_shape_manager_v1::WpCursorShapeManagerV1);
delegate_noop!(App: zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(App: wp_alpha_modifier_v1::WpAlphaModifierV1);
delegate_noop!(App: wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1);

/// Desplazamiento de la subsuperficie de una mascota dentro de la superficie
/// de capa. Se usa para convertir coordenadas de superficie a coordenadas
/// locales de salida.
fn surface_offset(state: &App, output: u32, mascot: u32) -> (i32, i32) {
    if mascot == ROOT_MASCOT {
        return (0, 0);
    }
    state
        .output_index(output)
        .and_then(|oi| {
            state.outputs[oi]
                .mascots
                .iter()
                .find(|m| m.id == mascot)
                .map(|m| (m.x, m.y))
        })
        .unwrap_or((0, 0))
}

/// Obtiene el identificador de salida y de mascota asociado a un `wl_surface`.
/// El userdata se puede recuperar desde cualquier proxy Wayland.
fn surface_data(surface: &WlSurface) -> (u32, u32) {
    match surface.data::<SurfaceUdata>() {
        Some(data) => (data.output, data.mascot),
        None => (0, ROOT_MASCOT),
    }
}
