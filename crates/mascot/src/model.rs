//! Modelo compartido de prototipos, acciones y mascotas.
//!
//! Los índices (`usize`) referencian los vectores del prototipo; así se evitan
//! los punteros crudos del original y se puede compartir un `Arc<Prototype>`
//! entre todas las mascotas y hilos del demonio.

use common::Rect;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// Bordes de una caja de colisión; los valores coinciden con el C.
pub mod border {
    pub const NONE: i32 = 0x0;
    pub const FLOOR: i32 = 0x1;
    pub const CEILING: i32 = 0x2;
    pub const LEFT: i32 = 0x4;
    pub const RIGHT: i32 = 0x8;
    pub const ANY: i32 = 0xffff_ffffu32 as i32;
}

pub fn border_name(value: i32) -> &'static str {
    match value {
        border::FLOOR => "floor",
        border::CEILING => "ceiling",
        border::LEFT => "left",
        border::RIGHT => "right",
        value if value == (border::LEFT | border::RIGHT) => "wall",
        _ => "any",
    }
}

pub fn border_from_name(value: Option<&str>) -> i32 {
    match value.unwrap_or("Any").to_ascii_lowercase().as_str() {
        "none" => border::NONE,
        "floor" => border::FLOOR,
        "ceiling" => border::CEILING,
        "left" => border::LEFT,
        "right" => border::RIGHT,
        // El enum del C tiene un único valor `wall`; aquí se representa con
        // las dos paredes para no confundirlo con `any`.
        "wall" => border::LEFT | border::RIGHT,
        _ => border::ANY,
    }
}

pub static NEXT_MASCOT_ID: AtomicU32 = AtomicU32::new(1);
pub static MASCOT_TOTAL_COUNT: AtomicU32 = AtomicU32::new(0);

/// Imagen RGBA precargada de un sprite.
#[derive(Clone, Debug)]
pub struct Sprite {
    pub rgba: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
    /// Caja de píxeles con alpha > 0, en coordenadas de buffer. El original
    /// (`_find_ireg` en `mascot_atlas.c`) la usa como región de entrada del
    /// `wl_surface`: sin ella el compositor no entrega ningún clic.
    pub input_region: Rect,
}

impl Sprite {
    pub fn new(rgba: impl Into<Arc<[u8]>>, width: u32, height: u32) -> Self {
        let rgba: Arc<[u8]> = rgba.into();
        let input_region = opaque_bounds(&rgba, width, height);
        Self {
            rgba,
            width,
            height,
            input_region,
        }
    }
}

/// Equivalente a `_find_ireg` del C.
fn opaque_bounds(rgba: &[u8], width: u32, height: u32) -> Rect {
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for y in 0..height {
        for x in 0..width {
            let index = (y as usize * width as usize + x as usize) * 4 + 3;
            if rgba.get(index).copied().unwrap_or(0) > 0 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x <= max_x && min_y <= max_y {
        Rect::new(
            min_x as i32,
            min_y as i32,
            (max_x - min_x + 1) as i32,
            (max_y - min_y + 1) as i32,
        )
    } else {
        Rect::default()
    }
}

/// Un fotograma de animación.
#[derive(Clone, Debug, Default)]
pub struct Pose {
    pub sprite: [Option<Arc<Sprite>>; 2],
    pub anchor_x: i32,
    pub anchor_y: i32,
    pub velocity_x: i32,
    pub velocity_y: i32,
    pub duration: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HotspotShape {
    #[default]
    Rectangle,
    Ellipse,
}

#[derive(Clone, Debug)]
pub struct Hotspot {
    pub shape: HotspotShape,
    pub rect: Rect,
    pub behavior: Option<String>,
}

/// Expresión compilada: bytecode y tablas de símbolos del original.
#[derive(Clone, Debug, Default)]
pub struct Expression {
    pub bytecode: Vec<u8>,
    pub locals: Vec<String>,
    pub globals: Vec<String>,
    pub functions: Vec<String>,
    pub evaluate_once: bool,
    /// Valor cacheado para expresiones `evaluate_once`.
    pub cached: Option<f32>,
}

impl Expression {
    pub fn from_program(program: &wl_expressions::Program) -> Self {
        Self {
            bytecode: program.to_bytes(),
            locals: program.local_vars.clone(),
            globals: program.global_vars.clone(),
            functions: program.functions.clone(),
            evaluate_once: program.evaluate_once,
            cached: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum VariableKind {
    #[default]
    Int,
    Float,
}

#[derive(Clone, Debug)]
pub struct LocalVariable {
    pub name: String,
    pub kind: VariableKind,
    /// Expresión que calcula el valor, si fue declarada como `${...}`.
    pub expression: Option<usize>,
    pub value: f32,
    pub used: bool,
}

impl LocalVariable {
    pub fn new(name: impl Into<String>, kind: VariableKind, expression: Option<usize>) -> Self {
        Self {
            name: name.into(),
            kind,
            expression,
            value: 0.0,
            used: false,
        }
    }

    pub fn as_i32(&self) -> i32 {
        self.value as i32
    }

    pub fn as_f32(&self) -> f32 {
        self.value
    }
}

#[derive(Clone, Debug)]
pub struct Animation {
    pub condition: Option<usize>,
    pub frames: Vec<Pose>,
    pub hotspots: Vec<Hotspot>,
}

#[derive(Clone, Debug, Default)]
pub struct ActionReference {
    /// Índice en `Prototype::actions`.
    pub action: usize,
    /// Sobreescritura de variables locales: `(id de variable, índice de expresión)`.
    pub locals: Vec<(u16, usize)>,
    pub duration: Option<usize>,
    pub condition: Option<usize>,
}

#[derive(Clone, Debug)]
pub enum ActionContent {
    None,
    Animation(usize),
    ActionReference(ActionReference),
    Action(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ActionType {
    #[default]
    Animate,
    Stay,
    Move,
    Embedded,
    Sequence,
    Select,
}

impl ActionType {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "animate" => Self::Animate,
            "stay" => Self::Stay,
            "move" => Self::Move,
            "embedded" => Self::Embedded,
            "sequence" => Self::Sequence,
            "select" => Self::Select,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum EmbeddedAction {
    #[default]
    None,
    Look,
    Offset,
    Jump,
    Fall,
    Drag,
    DragResist,
    Clone,
    Broadcast,
    ScanMove,
    ScanJump,
    Interact,
    Dispose,
    Transform,
    Thrown,
    WalkWithIe,
    FallWithIe,
    ThrowIe,
    Unsupported,
    Unknown,
}

impl EmbeddedAction {
    pub fn from_class(class: Option<&str>) -> Self {
        let Some(class) = class else {
            return Self::None;
        };
        let simple = class.rsplit('.').next().unwrap_or(class);
        match simple {
            "Look" => Self::Look,
            "Offset" => Self::Offset,
            "Jump" => Self::Jump,
            "Fall" => Self::Fall,
            "Dragged" => Self::Drag,
            "Regist" => Self::DragResist,
            "Breed" => Self::Clone,
            "Broadcast" => Self::Broadcast,
            "ScanMove" => Self::ScanMove,
            "Scanjump" => Self::ScanJump,
            "Interact" => Self::Interact,
            "SelfDestruct" | "Dispose" => Self::Dispose,
            "Transform" => Self::Transform,
            "Thrown" => Self::Thrown,
            "WalkWithIE" => Self::WalkWithIe,
            "FallWithIE" => Self::FallWithIe,
            "ThrowIE" => Self::ThrowIe,
            "Stays" | "Stay" => Self::Unsupported,
            _ => Self::None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Action {
    pub name: String,
    pub looped: bool,
    pub kind: ActionType,
    pub embedded: EmbeddedAction,
    pub content: Vec<ActionContent>,
    pub border_type: i32,
    pub variables: Vec<u16>,
    pub condition: Option<usize>,
    pub target_behavior: Option<String>,
    pub select_behavior: Option<String>,
    pub born_behavior: Option<String>,
    pub affordance: Option<String>,
    pub transform_target: Option<String>,
    pub born_mascot: Option<String>,
    pub behavior: Option<String>,
    pub target_look: bool,
}

#[derive(Clone, Debug)]
pub struct BehaviorReference {
    pub behavior: usize,
    pub frequency: u64,
    pub condition: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct Behavior {
    pub name: String,
    pub hidden: bool,
    pub action: Option<usize>,
    pub condition: Option<usize>,
    pub add_behaviors: bool,
    pub next_behavior_list: Vec<BehaviorReference>,
    pub frequency: u32,
    pub is_condition: bool,
}

/// Un conjunto de acciones y comportamientos cargado desde un `.wlshm`.
#[derive(Clone, Debug)]
pub struct Prototype {
    pub id: u32,
    pub name: String,
    pub display_name: String,
    pub path: std::path::PathBuf,
    pub version: u64,
    pub actions: Vec<Action>,
    pub action_by_name: HashMap<String, usize>,
    /// Animaciones indexadas globalmente, compartidas por las acciones.
    pub animations: Vec<Animation>,
    pub behaviors: Vec<Behavior>,
    pub behavior_by_name: HashMap<String, usize>,
    pub expressions: Vec<Expression>,
    pub variables: Vec<LocalVariable>,
    pub variable_by_name: HashMap<String, u16>,
    pub root_behavior_list: Vec<BehaviorReference>,
    pub atlas: HashMap<String, Arc<Sprite>>,
    pub icon: Option<Arc<Sprite>>,
    /// Espejos generados bajo demanda, indexados por el sprite de origen.
    ///
    /// `Pose::sprite[1]` se deja a `None` cuando el JSON no define
    /// `image_right`: crear un espejo por pose costaba ~64 KiB × 4805 poses
    /// con los prototipos de ejemplo. Compartir una copia por imagen mantiene
    /// el atlas en ~110 MiB en vez de ~420 MiB, y sólo paga por las imágenes
    /// que realmente se ven mirando a la derecha.
    pub mirrored: Arc<Mutex<HashMap<usize, Arc<Sprite>>>>,
    pub unlinked: bool,
    pub refcount: usize,
}

impl Prototype {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: 0,
            name: name.into(),
            display_name: String::new(),
            path: std::path::PathBuf::new(),
            version: 0,
            actions: Vec::new(),
            action_by_name: HashMap::new(),
            animations: Vec::new(),
            behaviors: Vec::new(),
            behavior_by_name: HashMap::new(),
            expressions: Vec::new(),
            variables: Vec::new(),
            variable_by_name: HashMap::new(),
            root_behavior_list: Vec::new(),
            atlas: HashMap::new(),
            icon: None,
            mirrored: Arc::new(Mutex::new(HashMap::new())),
            unlinked: false,
            refcount: 0,
        }
    }

    /// Devuelve el espejo horizontal de `sprite`, creándolo la primera vez y
    /// reutilizándolo para el resto de poses que usan la misma imagen.
    pub fn mirrored_sprite(&self, sprite: &Arc<Sprite>) -> Arc<Sprite> {
        let key = Arc::as_ptr(sprite) as usize;
        let mut mirrored = self.mirrored.lock().unwrap();
        if let Some(cached) = mirrored.get(&key) {
            return cached.clone();
        }
        let sprite = Arc::new(crate::atlas::mirror_sprite(sprite));
        mirrored.insert(key, sprite.clone());
        sprite
    }

    pub fn behavior(&self, name: &str) -> Option<usize> {
        self.behavior_by_name.get(name).copied()
    }

    pub fn action(&self, name: &str) -> Option<usize> {
        self.action_by_name.get(name).copied()
    }

    pub fn variable(&self, name: &str) -> Option<u16> {
        self.variable_by_name
            .get(&name.to_ascii_lowercase())
            .copied()
    }
}

#[derive(Clone, Debug)]
pub struct PrototypeStore {
    pub location: std::path::PathBuf,
    prototypes: Vec<Arc<Prototype>>,
    next_id: u32,
}

impl PrototypeStore {
    pub fn new(location: impl Into<std::path::PathBuf>) -> Self {
        Self {
            location: location.into(),
            prototypes: Vec::new(),
            next_id: 1,
        }
    }

    pub fn add(&mut self, mut prototype: Prototype) -> Option<Arc<Prototype>> {
        if self.prototypes.iter().any(|p| p.name == prototype.name) {
            return None;
        }
        prototype.id = self.next_id;
        self.next_id += 1;
        let prototype = Arc::new(prototype);
        self.prototypes.push(prototype.clone());
        Some(prototype)
    }

    /// Reemplaza todo el contenido conservando `location` y fijando el siguiente id.
    pub fn replace_all(&mut self, prototypes: Vec<Prototype>, next_id: u32) {
        self.prototypes = prototypes.into_iter().map(Arc::new).collect();
        self.next_id = next_id.max(1);
    }

    pub fn remove(&mut self, name: &str) -> Option<Arc<Prototype>> {
        self.prototypes
            .iter()
            .position(|p| p.name == name)
            .map(|i| self.prototypes.remove(i))
    }

    pub fn get(&self, name: &str) -> Option<Arc<Prototype>> {
        self.prototypes.iter().find(|p| p.name == name).cloned()
    }

    pub fn get_by_id(&self, id: u32) -> Option<Arc<Prototype>> {
        self.prototypes.iter().find(|p| p.id == id).cloned()
    }

    pub fn get_index(&self, index: usize) -> Option<Arc<Prototype>> {
        self.prototypes.get(index).cloned()
    }

    pub fn count(&self) -> usize {
        self.prototypes.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<Prototype>> {
        self.prototypes.iter()
    }
}

/// Índices de las 24 variables locales predefinidas.
pub mod var {
    pub const X: u16 = 0;
    pub const Y: u16 = 1;
    pub const TARGET_X: u16 = 2;
    pub const TARGET_Y: u16 = 3;
    pub const GRAVITY: u16 = 4;
    pub const LOOKING_RIGHT: u16 = 5;
    pub const AIR_DRAG_X: u16 = 6;
    pub const AIR_DRAG_Y: u16 = 7;
    pub const VELOCITY_X: u16 = 8;
    pub const VELOCITY_Y: u16 = 9;
    pub const BORN_X: u16 = 10;
    pub const BORN_Y: u16 = 11;
    pub const INITIAL_VX: u16 = 12;
    pub const INITIAL_VY: u16 = 13;
    pub const VELOCITY_PARAM: u16 = 14;
    pub const FOOT_X: u16 = 15;
    pub const FOOT_DX: u16 = 16;
    pub const MOD_X: u16 = 17;
    pub const MOD_Y: u16 = 18;
    pub const GAP: u16 = 19;
    pub const BORN_INTERVAL: u16 = 20;
    pub const BORN_COUNT: u16 = 21;
    pub const IE_OFFSET_X: u16 = 22;
    pub const IE_OFFSET_Y: u16 = 23;
    pub const COUNT: usize = 24;
}

pub const LOCAL_VARIABLE_NAMES: [&str; var::COUNT] = [
    "mascot.x",
    "mascot.y",
    "mascot.targetx",
    "mascot.targety",
    "mascot.gravity",
    "mascot.lookright",
    "mascot.registancex",
    "mascot.registancey",
    "mascot.velocityx",
    "mascot.velocityy",
    "mascot.bornx",
    "mascot.borny",
    "mascot.initialvx",
    "mascot.initialvy",
    "mascot.velocityparam",
    "mascot.footx",
    "mascot.footdx",
    "mascot.modx",
    "mascot.mody",
    "mascot.gap",
    "mascot.borninterval",
    "mascot.borncount",
    "mascot.ieoffsetx",
    "mascot.ieoffsety",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MascotState {
    #[default]
    None,
    Stay,
    Animate,
    Move,
    Fall,
    Interact,
    Jump,
    Drag,
    DragResist,
    ScanMove,
    ScanJump,
    IeFall,
    IeWalk,
    IeThrow,
}

/// Estado en ejecución de una mascota.
#[derive(Clone, Debug)]
pub struct Mascot {
    pub id: u32,
    pub prototype: Arc<Prototype>,
    pub environment_id: u32,
    pub variables: [f32; var::COUNT],
    pub next_frame_tick: u32,
    pub action_duration: u32,
    pub action_tick: u32,
    pub state: MascotState,
    pub dragged: bool,
    pub force_pop_next_action: bool,
    pub current_action: Option<ActionReference>,
    pub action_stack: Vec<ActionReference>,
    pub current_behavior: Option<usize>,
    pub current_animation: Option<usize>,
    pub animation_index: usize,
    pub frame_index: usize,
    pub current_pose: Option<usize>,
    pub action_data: i64,
    pub born_count: u16,
    pub born_tick: u16,
    pub target_mascot: Option<u32>,
    pub current_affordance: Option<String>,
    pub hide: bool,
    /// Coordenadas del puntero relativas a esta mascota, si hay interacción.
    pub pointer_x: i32,
    pub pointer_y: i32,
    /// Último desplazamiento del puntero al soltar un arrastre
    /// (`mascot.environment.cursor.dx/dy` del C).
    pub cursor_dx: i32,
    pub cursor_dy: i32,
}

impl Mascot {
    #[allow(clippy::too_many_arguments)] // Parámetros del constructor C, mantenidos tal cual.
    pub fn new(
        prototype: Arc<Prototype>,
        behavior: Option<usize>,
        x: i32,
        y: i32,
        velocity_x: f32,
        velocity_y: f32,
        gravity: f32,
        air_drag_x: f32,
        air_drag_y: f32,
        looking_right: bool,
        environment_id: u32,
    ) -> Self {
        let mut variables = [0.0f32; var::COUNT];
        variables[var::X as usize] = x as f32;
        variables[var::Y as usize] = y as f32;
        variables[var::VELOCITY_X as usize] = velocity_x;
        variables[var::VELOCITY_Y as usize] = velocity_y;
        variables[var::GRAVITY as usize] = gravity;
        variables[var::AIR_DRAG_X as usize] = air_drag_x;
        variables[var::AIR_DRAG_Y as usize] = air_drag_y;
        variables[var::LOOKING_RIGHT as usize] = if looking_right { 1.0 } else { 0.0 };
        variables[var::BORN_X as usize] = x as f32;
        variables[var::BORN_Y as usize] = y as f32;
        MASCOT_TOTAL_COUNT.fetch_add(1, Ordering::Relaxed);
        Self {
            id: NEXT_MASCOT_ID.fetch_add(1, Ordering::Relaxed),
            prototype,
            environment_id,
            variables,
            next_frame_tick: 0,
            action_duration: 0,
            action_tick: 0,
            state: MascotState::None,
            dragged: false,
            force_pop_next_action: false,
            current_action: None,
            action_stack: Vec::new(),
            current_behavior: behavior,
            current_animation: None,
            animation_index: 0,
            frame_index: 0,
            current_pose: None,
            action_data: 0,
            born_count: 0,
            born_tick: 0,
            target_mascot: None,
            current_affordance: None,
            hide: false,
            pointer_x: 0,
            pointer_y: 0,
            cursor_dx: 0,
            cursor_dy: 0,
        }
    }

    pub fn x(&self) -> i32 {
        self.variables[var::X as usize] as i32
    }

    pub fn y(&self) -> i32 {
        self.variables[var::Y as usize] as i32
    }

    pub fn set_x(&mut self, value: i32) {
        self.variables[var::X as usize] = value as f32;
    }

    pub fn set_y(&mut self, value: i32) {
        self.variables[var::Y as usize] = value as f32;
    }

    pub fn looking_right(&self) -> bool {
        self.variables[var::LOOKING_RIGHT as usize] != 0.0
    }

    pub fn set_looking_right(&mut self, value: bool) {
        self.variables[var::LOOKING_RIGHT as usize] = if value { 1.0 } else { 0.0 };
    }

    pub fn variable_i(&self, id: u16) -> i32 {
        self.variables.get(id as usize).copied().unwrap_or(0.0) as i32
    }

    pub fn variable_f(&self, id: u16) -> f32 {
        self.variables.get(id as usize).copied().unwrap_or(0.0)
    }

    pub fn set_variable_i(&mut self, id: u16, value: i32) {
        if let Some(slot) = self.variables.get_mut(id as usize) {
            *slot = value as f32;
        }
    }

    pub fn set_variable_f(&mut self, id: u16, value: f32) {
        if let Some(slot) = self.variables.get_mut(id as usize) {
            *slot = value;
        }
    }

    /// Fotograma actual con el sprite según la dirección de la mascota.
    pub fn sprite(&self) -> Option<Arc<Sprite>> {
        let animation = self.current_animation?;
        let pose = self.current_pose?;
        let animation = self.prototype.animation(animation)?;
        // `Pose::sprite` guarda [izquierda, derecha]. Si el JSON no define
        // `image_right`, la derecha se genera aquí una sola vez por imagen y
        // se comparte entre poses; no se guarda un espejo por pose al cargar.
        let frame = animation.frames.get(pose)?;
        if self.looking_right() {
            if let Some(sprite) = frame.sprite[1].clone() {
                return Some(sprite);
            }
            return frame.sprite[0]
                .as_ref()
                .map(|sprite| self.prototype.mirrored_sprite(sprite));
        }
        frame.sprite[0].clone()
    }

    /// Posición de la subsuperficie en coordenadas de la salida. La usa el
    /// renderizador y también el hit-test de entrada, para que ambos usen exactamente
    /// el mismo rectángulo. `Y` del modelo crece desde el suelo, de ahí la resta.
    pub fn render_position(&self, workarea_height: i32, scale: f32) -> Option<(i32, i32)> {
        let sprite = self.sprite()?;
        let scale = if scale > 0.0 { scale } else { 1.0 };
        let pose = self
            .current_animation
            .and_then(|a| self.prototype.animation(a))
            .and_then(|a| self.current_pose.and_then(|p| a.frames.get(p)));
        let (anchor_x, anchor_y) = pose
            .map(|pose| {
                let x = if self.looking_right() {
                    -(sprite.width as i32) - pose.anchor_x
                } else {
                    pose.anchor_x
                };
                (x, pose.anchor_y)
            })
            .unwrap_or((0, 0));
        Some((
            self.x() + (anchor_x as f32 / scale).round() as i32,
            workarea_height - self.y() + (anchor_y as f32 / scale).round() as i32,
        ))
    }
}

/// Animaciones compartidas por índice, rellenadas por el parser.
impl Prototype {
    pub fn animation(&self, index: usize) -> Option<&Animation> {
        self.animations.get(index)
    }
}
