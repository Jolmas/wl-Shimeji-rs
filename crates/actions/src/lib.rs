//! Acciones y selector de comportamientos de los mascot.
//!
//! El port consolida los pequeños manejadores de `src/actions/*.c` en un
//! despachante único. La semántica (condiciones, duraciones, bordes, pila de
//! acciones, colisiones y selección por frecuencia) se mantiene equivalente a
//! la del original; las acciones que dependen de un IE o de IPC se degradan a
//! `Next` cuando el contexto no ofrece esos objetos.

use std::cell::RefCell;
use std::collections::HashMap;
use std::f32::consts::{E, LN_10, LN_2, LOG10_E, LOG2_E, PI};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::{SystemTime, UNIX_EPOCH};

use common::Rect;
use wl_expressions::vm::{ExecutionResult, Vm};
use wl_mascot::model::{
    border, var, Action, ActionContent, ActionReference, ActionType, BehaviorReference,
    EmbeddedAction, Expression, HotspotShape, Mascot, MascotState, Prototype, VariableKind,
    LOCAL_VARIABLE_NAMES, MASCOT_TOTAL_COUNT,
};

/// Opciones globales que afectan a la ejecución de acciones.
#[derive(Clone, Debug)]
pub struct Options {
    pub dragging: bool,
    pub breeding: bool,
    pub window_interactions: bool,
    pub window_throwing: bool,
    pub affordances: bool,
    pub dismiss_animations: bool,
    pub mascot_limit: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dragging: true,
            breeding: true,
            window_interactions: true,
            window_throwing: true,
            affordances: true,
            dismiss_animations: false,
            mascot_limit: 32,
        }
    }
}

/// Información mínima de otra mascota visible en el mismo tick.
#[derive(Clone, Debug)]
pub struct MascotSnapshot {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub prototype: String,
    pub affordance: Option<String>,
    pub dragged: bool,
}

/// Acción sobre la ventana IE que las acciones piden al demonio. Se envía por
/// un canal porque `wl_actions` no depende del backend de Umbriel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IeCommand {
    /// Mover la ventana activa a `(x, y)` en coordenadas globales.
    Move { x: i32, y: i32 },
    /// Devolver a su sitio las ventanas flotantes fuera de pantalla.
    Restore,
}

/// Datos del entorno disponibles durante un tick.
#[derive(Clone, Debug)]
pub struct TickContext<'a> {
    pub tick: u32,
    pub screen: Rect,
    pub globals: &'a [f32],
    pub others: Vec<MascotSnapshot>,
    pub options: &'a Options,
    pub pointer_x: i32,
    pub pointer_y: i32,
    /// Ventana activa sobre la que pueden pararse las mascotas, en
    /// coordenadas globales (`None` cuando no hay IE).
    pub active_ie: Option<Rect>,
    /// Área útil global de la salida que contiene la IE. La superficie de
    /// superposición se ancla a esta área (no al origen del output), así que
    /// hace falta para convertir la IE a coordenadas locales de la mascota
    /// cuando hay paneles. `None` usa el origen de `screen` como antes.
    pub ie_workarea: Option<Rect>,
    /// Canal para pedir movimientos de la IE al demonio (`None` en pruebas).
    pub ie_commands: Option<&'a Sender<IeCommand>>,
}

/// Resultado de avanzar una mascota un tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TickResult {
    Ok,
    Next,
    Clone,
    CloneAndNext,
    Dispose,
    Transform(String),
    Error,
    Reenter,
    Escape,
}

/// Estado interno de la iteración, una vez resueltos los eventos especiales.
// `CloneAndNext` y `Escape` forman parte de la API pública aunque el C no los
// produce directamente desde ninguna acción.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Flow {
    #[default]
    Ok,
    Next,
    Clone,
    CloneAndNext,
    Dispose,
    Transform,
    Error,
    Reenter,
    Escape,
}

impl From<Flow> for TickResult {
    fn from(flow: Flow) -> Self {
        match flow {
            Flow::Ok => TickResult::Ok,
            Flow::Next => TickResult::Next,
            Flow::Clone => TickResult::Clone,
            Flow::CloneAndNext => TickResult::CloneAndNext,
            Flow::Dispose => TickResult::Dispose,
            Flow::Transform => TickResult::Transform(String::new()),
            Flow::Error => TickResult::Error,
            Flow::Reenter => TickResult::Reenter,
            Flow::Escape => TickResult::Escape,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct NextOutcome {
    status: Flow,
    action: Option<ActionReference>,
    animation: Option<usize>,
    pose: Option<usize>,
}

/// Generador `drand48`-like; `math.random` y la selección de comportamientos
/// comparten esta fuente, como en el original.
static RNG_STATE: AtomicU64 = AtomicU64::new(0x1234_5678_9abc_def0);

fn random_u64() -> u64 {
    let mut state = RNG_STATE.load(Ordering::Relaxed);
    if state == 0 {
        state = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
            | 1;
    }
    // xorshift64*
    state ^= state >> 12;
    state ^= state << 25;
    state ^= state >> 27;
    let result = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
    RNG_STATE.store(state, Ordering::Relaxed);
    result
}

fn random_f32() -> f32 {
    ((random_u64() >> 11) as f64 / (1u64 << 53) as f64) as f32
}

/// Estado de entorno que necesitan las funciones `*.ison` de las expresiones.
///
/// El C las resuelve desde la mascota y su entorno; aquí se publica por hilo
/// justo antes de ejecutar el bytecode porque la firma de `Vm` no incluye ese
/// contexto.
#[derive(Clone, Copy, Debug, Default)]
struct ExpressionEnv {
    /// `environment_border_type` del C: none/floor/ceiling/wall (3).
    border: i32,
    /// Geometría local de la salida, en coordenadas de pantalla.
    workarea: Rect,
    /// IE local a la salida (`global - origen de la salida`), como devuelve
    /// `environment_get_active_ie` en el C.
    active_ie: Option<Rect>,
}

thread_local! {
    /// Valores cacheados de expresiones `evaluate_once`, por mascota.
    static COND_CACHE: RefCell<HashMap<(u32, usize), f32>> = RefCell::new(HashMap::new());
    /// Comportamiento de hotspot activo, por mascota (no hay campo en `Mascot`).
    static HOTSPOTS: RefCell<HashMap<u32, usize>> = RefCell::new(HashMap::new());
    /// Equivalente a `action_index` del C (el modelo Rust sólo expone
    /// `animation_index`, que es un índice distinto).
    static SEQUENCE_POS: RefCell<HashMap<u32, usize>> = RefCell::new(HashMap::new());
    /// Equivalente a `action_index_stack` del C: índice de secuencia guardado
    /// al apilar una subacción.
    static SEQUENCE_INDEX: RefCell<HashMap<u32, Vec<usize>>> = RefCell::new(HashMap::new());
    /// Entorno de la expresión que se está evaluando en este hilo.
    static EXPRESSION_ENV: RefCell<ExpressionEnv> = RefCell::new(ExpressionEnv::default());
}

fn sequence_pos(id: u32) -> usize {
    SEQUENCE_POS.with(|positions| positions.borrow().get(&id).copied().unwrap_or(0))
}

fn set_sequence_pos(id: u32, position: usize) {
    SEQUENCE_POS.with(|positions| {
        positions.borrow_mut().insert(id, position);
    });
}

fn noop_function(_: &mut Vm<'_>) -> bool {
    true
}

fn random_function(vm: &mut Vm<'_>) -> bool {
    vm.push(random_f32()).is_ok()
}

fn expression_env() -> ExpressionEnv {
    EXPRESSION_ENV.with(|env| *env.borrow())
}

fn collapse_ison(vm: &mut Vm<'_>, value: bool) -> bool {
    vm.collapse_pair(value as i32 as f32)
}

fn border_ison(vm: &mut Vm<'_>, wanted: i32) -> bool {
    let env = expression_env();
    // Estas funciones consumen la pareja empujada por `mascot.anchor`.
    if vm.anchor_pair().is_none() {
        return false;
    }
    collapse_ison(vm, env.border == wanted)
}

fn floor_ison(vm: &mut Vm<'_>) -> bool {
    border_ison(vm, border::FLOOR)
}
fn ceiling_ison(vm: &mut Vm<'_>) -> bool {
    border_ison(vm, border::CEILING)
}
fn wall_ison(vm: &mut Vm<'_>) -> bool {
    border_ison(vm, border::LEFT | border::RIGHT)
}

fn workarea_left_ison(vm: &mut Vm<'_>) -> bool {
    let env = expression_env();
    match vm.anchor_pair() {
        Some((x, _)) => collapse_ison(
            vm,
            env.border == (border::LEFT | border::RIGHT) && x == env.workarea.x as f32,
        ),
        None => false,
    }
}

fn workarea_right_ison(vm: &mut Vm<'_>) -> bool {
    let env = expression_env();
    match vm.anchor_pair() {
        Some((x, _)) => collapse_ison(
            vm,
            env.border == (border::LEFT | border::RIGHT)
                && x == (env.workarea.x + env.workarea.width) as f32,
        ),
        None => false,
    }
}

fn workarea_top_ison(vm: &mut Vm<'_>) -> bool {
    let env = expression_env();
    match vm.anchor_pair() {
        Some((_, y)) => collapse_ison(
            vm,
            env.border == border::CEILING && y == env.workarea.y as f32,
        ),
        None => false,
    }
}

fn workarea_bottom_ison(vm: &mut Vm<'_>) -> bool {
    let env = expression_env();
    match vm.anchor_pair() {
        Some((_, y)) => collapse_ison(
            vm,
            env.border == border::FLOOR && y == (env.workarea.y + env.workarea.height) as f32,
        ),
        None => false,
    }
}

/// Funciones `mascot.environment.activeie.*border.ison` del C: comprueban la
/// colisión del ancla contra la IE local a la salida, ignorando los bordes
/// indicados por `mask`. Sin IE el C escribe 0, pero consume igualmente la
/// pareja de `mascot.anchor`.
fn active_ie_ison_with_mask(vm: &mut Vm<'_>, mask: i32) -> bool {
    let env = expression_env();
    let Some((x, y)) = vm.anchor_pair() else {
        return false;
    };
    let hit = env.active_ie.is_some_and(|ie| {
        let box_ = wl_physics::BoundingBox {
            collision_type: wl_physics::OUTER_COLLISION,
            x: ie.x,
            y: ie.y,
            width: ie.width,
            height: ie.height,
        };
        (wl_physics::check_collision_at(&box_, x as i32, y as i32, mask)
            & wl_physics::COLLISION_MASK)
            != 0
    });
    collapse_ison(vm, hit)
}

fn active_ie_top_ison(vm: &mut Vm<'_>) -> bool {
    active_ie_ison_with_mask(vm, border::FLOOR | border::LEFT | border::RIGHT)
}
fn active_ie_bottom_ison(vm: &mut Vm<'_>) -> bool {
    active_ie_ison_with_mask(vm, border::CEILING | border::LEFT | border::RIGHT)
}
fn active_ie_left_ison(vm: &mut Vm<'_>) -> bool {
    active_ie_ison_with_mask(vm, border::FLOOR | border::CEILING | border::RIGHT)
}
fn active_ie_right_ison(vm: &mut Vm<'_>) -> bool {
    active_ie_ison_with_mask(vm, border::FLOOR | border::LEFT | border::CEILING)
}
fn active_ie_border_ison(vm: &mut Vm<'_>) -> bool {
    active_ie_ison_with_mask(vm, 0)
}

/// Motor que ejecuta una acción con el contexto del tick actual.
struct Engine<'a> {
    ctx: &'a TickContext<'a>,
}

impl<'a> Engine<'a> {
    fn new(ctx: &'a TickContext<'a>) -> Self {
        Self { ctx }
    }

    // ------------------------------------------------------------------
    // Expresiones
    // ------------------------------------------------------------------

    /// Traduce un nombre de `symtab_l` a un índice de variable de la mascota.
    fn local_id(proto: &Prototype, name: &str) -> Option<u16> {
        if let Some(index) = LOCAL_VARIABLE_NAMES
            .iter()
            .position(|candidate| candidate.eq_ignore_ascii_case(name))
        {
            return Some(index as u16);
        }
        proto.variable(name)
    }

    fn eval(&self, mascot: &Mascot, index: usize) -> Result<f32, ()> {
        let proto = &mascot.prototype;
        let expr: &Expression = proto.expressions.get(index).ok_or(())?;

        let mut locals = mascot.variables.to_vec();
        let mut local_map = Vec::with_capacity(expr.locals.len());
        for name in &expr.locals {
            let id = Self::local_id(proto, name).unwrap_or(0) as usize;
            if id >= locals.len() {
                locals.resize(id + 1, 0.0);
                locals[id] = proto.variables.get(id).map(|v| v.value).unwrap_or(0.0);
            }
            local_map.push((id & 0xff) as u8);
        }

        let (globals, global_widths) = self.globals(expr, mascot);
        let functions = Self::functions(expr);
        let mut vm = Vm::new_with_widths(
            &expr.bytecode,
            &locals,
            &local_map,
            &globals,
            &functions,
            Some(&global_widths),
        );
        EXPRESSION_ENV.with(|env| {
            *env.borrow_mut() = ExpressionEnv {
                border: self.border(mascot),
                workarea: self.ctx.screen,
                active_ie: self.local_ie(),
            };
        });
        let result = vm.execute();
        EXPRESSION_ENV.with(|env| *env.borrow_mut() = ExpressionEnv::default());
        match result {
            ExecutionResult::Ok(value) => Ok(value),
            ExecutionResult::Error => Err(()),
        }
    }

    /// Construye los valores de `symtab_g`. `mascot.anchor` y `target.anchor`
    /// empujan dos valores (X, Y en coordenadas de pantalla), como los getters
    /// del C; el resto empuja uno.
    fn globals(&self, expr: &Expression, mascot: &Mascot) -> (Vec<f32>, Vec<u8>) {
        let mut values = Vec::with_capacity(expr.globals.len() + 1);
        let mut widths = Vec::with_capacity(expr.globals.len());
        for (index, name) in expr.globals.iter().enumerate() {
            let normalized = name.to_ascii_lowercase();
            let target = self.ctx.others.first();
            match normalized.as_str() {
                "mascot.anchor" => {
                    values.push(mascot.x() as f32);
                    values.push(self.to_screen_y(mascot.y()) as f32);
                    widths.push(2);
                }
                "target.anchor" => {
                    values.push(target.map(|t| t.x).unwrap_or(0) as f32);
                    values.push(target.map(|t| self.to_screen_y(t.y)).unwrap_or(0) as f32);
                    widths.push(2);
                }
                _ => {
                    values.push(self.global_value(name, index, mascot));
                    widths.push(1);
                }
            }
        }
        (values, widths)
    }

    fn global_value(&self, name: &str, index: usize, mascot: &Mascot) -> f32 {
        // Los nombres de `symtab_g` llegan con puntos (`mascot.environment...`);
        // compararlos sin normalizar hacía que cursor/screen/workarea devolvieran
        // siempre el valor por defecto de la tabla de globales.
        let key: String = name
            .to_ascii_lowercase()
            .chars()
            .filter(|c| *c != '.' && *c != ' ')
            .collect();
        match key.as_str() {
            "mathe" => E,
            "mathln10" => LN_10,
            "mathln2" => LN_2,
            "mathlog2e" => LOG2_E,
            "mathlog10e" => LOG10_E,
            "mathpi" => PI,
            "mathsqrt1_2" => std::f32::consts::FRAC_1_SQRT_2,
            "mathsqrt2" => std::f32::consts::SQRT_2,
            "mathrandom" => random_f32(),
            "mascotcount" => (self.ctx.others.len() + 1) as f32,
            "mascottotalcount" | "mascotcounttotal" => {
                MASCOT_TOTAL_COUNT.load(Ordering::Relaxed) as f32
            }
            "mascotanchorx" => mascot.x() as f32,
            "mascotanchory" => self.to_screen_y(mascot.y()) as f32,
            "targetanchorx" => self.ctx.others.first().map(|t| t.x).unwrap_or(0) as f32,
            "targetanchory" => self
                .ctx
                .others
                .first()
                .map(|t| self.to_screen_y(t.y))
                .unwrap_or(0) as f32,
            "mascotenvironmentcursorx" => self.ctx.pointer_x as f32,
            "mascotenvironmentcursory" => self.ctx.pointer_y as f32,
            "mascotenvironmentcursordx" => {
                if mascot.dragged {
                    (self.ctx.pointer_x - mascot.pointer_x) as f32
                } else {
                    mascot.cursor_dx as f32
                }
            }
            "mascotenvironmentcursordy" => {
                if mascot.dragged {
                    (self.ctx.pointer_y - mascot.pointer_y) as f32
                } else {
                    mascot.cursor_dy as f32
                }
            }
            "mascotenvironmentscreenwidth" => self.ctx.screen.width as f32,
            "mascotenvironmentscreenheight" => self.ctx.screen.height as f32,
            "mascotenvironmentworkareawidth" => self.ctx.screen.width as f32,
            "mascotenvironmentworkareaheight" => self.ctx.screen.height as f32,
            "mascotenvironmentworkarealeft" => self.ctx.screen.x as f32,
            "mascotenvironmentworkareatop" => self.ctx.screen.y as f32,
            "mascotenvironmentworkarearight" => (self.ctx.screen.x + self.ctx.screen.width) as f32,
            "mascotenvironmentworkareabottom" => {
                (self.ctx.screen.y + self.ctx.screen.height) as f32
            }
            // La IE se expresa en coordenadas locales de la salida, como en
            // `environment_get_active_ie` del C.
            "mascotenvironmentactiveieright" => self
                .local_ie()
                .map(|ie| ie.x.saturating_add(ie.width) as f32)
                .unwrap_or(0.0),
            "mascotenvironmentactiveieleft" => self.local_ie().map(|ie| ie.x as f32).unwrap_or(0.0),
            "mascotenvironmentactiveietop" => self.local_ie().map(|ie| ie.y as f32).unwrap_or(0.0),
            "mascotenvironmentactiveiebottom" => self
                .local_ie()
                .map(|ie| ie.y.saturating_add(ie.height) as f32)
                .unwrap_or(0.0),
            "mascotenvironmentactiveiewidth" => {
                self.local_ie().map(|ie| ie.width as f32).unwrap_or(0.0)
            }
            "mascotenvironmentactiveieheight" => {
                self.local_ie().map(|ie| ie.height as f32).unwrap_or(0.0)
            }
            "mascotenvironmentactiveievisible" => self
                .local_ie()
                .filter(|ie| ie.width != 0 && ie.height != 0)
                .map(|_| 1.0)
                .unwrap_or(0.0),
            _ => self
                .ctx
                .globals
                .get(index)
                .copied()
                .or_else(|| self.ctx.globals.get(global_table_index(name)).copied())
                .unwrap_or(0.0),
        }
    }

    fn functions(expr: &Expression) -> Vec<fn(&mut Vm<'_>) -> bool> {
        let math = wl_expressions::vm::math_functions();
        let mut functions = Vec::with_capacity(expr.functions.len());
        for name in &expr.functions {
            let normalized = name.to_ascii_lowercase();
            let index = match normalized.as_str() {
                "math.abs" => Some(0),
                "math.acos" => Some(1),
                "math.acosh" => Some(2),
                "math.asin" => Some(3),
                "math.asinh" => Some(4),
                "math.atan" => Some(5),
                "math.atanh" => Some(6),
                "math.cbrt" => Some(7),
                "math.ceil" => Some(8),
                "math.clz32" => Some(9),
                "math.cos" => Some(10),
                "math.cosh" => Some(11),
                "math.exp" => Some(12),
                "math.expm1" => Some(13),
                "math.floor" => Some(14),
                "math.fround" => Some(15),
                "math.log" => Some(16),
                "math.log1p" => Some(17),
                "math.log2" => Some(18),
                "math.log10" => Some(19),
                "math.max" => Some(20),
                "math.min" => Some(21),
                "math.pow" => Some(22),
                "math.random" => Some(23),
                "math.round" => Some(24),
                "math.sign" => Some(25),
                "math.sin" => Some(26),
                "math.sinh" => Some(27),
                "math.sqrt" => Some(28),
                "math.tan" => Some(29),
                "math.tanh" => Some(30),
                "math.trunc" => Some(31),
                _ => None,
            };
            functions.push(match index {
                Some(i) => math[i],
                None if normalized == "random" => random_function,
                None if normalized == "mascot.environment.floor.ison" => floor_ison,
                None if normalized == "mascot.environment.ceiling.ison" => ceiling_ison,
                None if normalized == "mascot.environment.wall.ison" => wall_ison,
                None if normalized == "mascot.environment.left.ison"
                    || normalized == "mascot.environment.workarea.leftborder.ison" =>
                {
                    workarea_left_ison
                }
                None if normalized == "mascot.environment.right.ison"
                    || normalized == "mascot.environment.workarea.rightborder.ison" =>
                {
                    workarea_right_ison
                }
                None if normalized == "mascot.environment.top.ison"
                    || normalized == "mascot.environment.workarea.topborder.ison" =>
                {
                    workarea_top_ison
                }
                None if normalized == "mascot.environment.bottom.ison"
                    || normalized == "mascot.environment.workarea.bottomborder.ison" =>
                {
                    workarea_bottom_ison
                }
                None if normalized == "mascot.environment.activeie.topborder.ison" => {
                    active_ie_top_ison
                }
                None if normalized == "mascot.environment.activeie.bottomborder.ison" => {
                    active_ie_bottom_ison
                }
                None if normalized == "mascot.environment.activeie.leftborder.ison" => {
                    active_ie_left_ison
                }
                None if normalized == "mascot.environment.activeie.rightborder.ison" => {
                    active_ie_right_ison
                }
                None if normalized == "mascot.environment.activeie.border.ison" => {
                    active_ie_border_ison
                }
                // Cualquier otro nombre `activeie.*.ison` se trata como borde
                // cualquiera, igual que hace el fallback del C.
                None if normalized.starts_with("mascot.environment.activeie.") => {
                    active_ie_border_ison
                }
                None => noop_function,
            });
        }
        functions
    }

    /// Evaluates a condition; `None` means "always true".
    fn condition(&self, mascot: &Mascot, index: Option<usize>, recheck: bool) -> Flow {
        let Some(index) = index else { return Flow::Ok };
        if recheck {
            let cached = COND_CACHE.with(|cache| cache.borrow().get(&(mascot.id, index)).copied());
            if let Some(value) = cached {
                return if value == 0.0 { Flow::Next } else { Flow::Ok };
            }
        }
        match self.eval(mascot, index) {
            Ok(value) => {
                if mascot
                    .prototype
                    .expressions
                    .get(index)
                    .map(|e| e.evaluate_once)
                    .unwrap_or(false)
                {
                    COND_CACHE.with(|cache| {
                        cache.borrow_mut().insert((mascot.id, index), value);
                    });
                }
                if value == 0.0 {
                    Flow::Next
                } else {
                    Flow::Ok
                }
            }
            Err(()) => Flow::Error,
        }
    }

    fn conditions(
        &self,
        mascot: &Mascot,
        reference: &ActionReference,
        action: &Action,
        recheck: bool,
    ) -> Flow {
        let a = self.condition(mascot, reference.condition, recheck);
        if a != Flow::Ok {
            return a;
        }
        self.condition(mascot, action.condition, recheck)
    }

    fn duration(&self, mascot: &Mascot, reference: &ActionReference) -> u32 {
        let Some(index) = reference.duration else {
            return 0;
        };
        match self.eval(mascot, index) {
            Ok(value) => self.ctx.tick.wrapping_add(value as u32),
            Err(()) => 0,
        }
    }

    // ------------------------------------------------------------------
    // Geometría, colisiones y poses
    // ------------------------------------------------------------------

    fn screen_box(&self) -> wl_physics::BoundingBox {
        wl_physics::BoundingBox {
            collision_type: wl_physics::INNER_COLLISION,
            x: self.ctx.screen.x,
            y: 0,
            width: self.ctx.screen.width,
            height: self.ctx.screen.height,
        }
    }

    /// Origen global de la superficie de superposición. Con `zwlr_layer_shell`
    /// la superficie se coloca en el área útil del output, que no coincide con
    /// el origen lógico del output cuando hay paneles. Umbriel publica esa
    /// geometría; si no está disponible se mantiene el comportamiento anterior.
    fn ie_origin(&self) -> (i32, i32) {
        self.ctx
            .ie_workarea
            .filter(|area| {
                area.width == self.ctx.screen.width && area.height == self.ctx.screen.height
            })
            .map(|area| (area.x, area.y))
            .unwrap_or((self.ctx.screen.x, self.ctx.screen.y))
    }

    /// IE en coordenadas locales de la salida, igual que
    /// `environment_get_active_ie` del C.
    fn local_ie(&self) -> Option<Rect> {
        let (origin_x, origin_y) = self.ie_origin();
        self.ctx
            .active_ie
            .map(|ie| Rect::new(ie.x - origin_x, ie.y - origin_y, ie.width, ie.height))
    }

    /// Pide al demonio que mueva la ventana IE. Las coordenadas son globales,
    /// como las que `plugins_move_ie` recibe en el C.
    fn request_ie_move(&self, x: i32, y: i32) -> bool {
        let Some(sender) = self.ctx.ie_commands else {
            return false;
        };
        sender.send(IeCommand::Move { x, y }).is_ok()
    }

    /// Posición global de la IE según el borde por el que la agarra la mascota,
    /// equivalente a los cálculos con `environment_global_geometry` del C.
    fn ie_target(&self, mascot: &Mascot, looking_right: bool) -> Option<(i32, i32)> {
        let ie = self.local_ie()?;
        let offset_x = mascot.variable_i(var::IE_OFFSET_X);
        let offset_y = mascot.variable_i(var::IE_OFFSET_Y);
        let x = if looking_right {
            mascot.x() - offset_x
        } else {
            mascot.x() + offset_x - ie.width
        };
        let y = self.to_screen_y(mascot.y()) + offset_y - ie.height;
        let (origin_x, origin_y) = self.ie_origin();
        Some((origin_x.saturating_add(x), origin_y.saturating_add(y)))
    }

    /// Las acciones IE se degradan a `Fall` cuando no hay ventana o están
    /// desactivadas, igual que hacen sus homólogas en C.
    fn ie_or_fall(&self, mascot: &mut Mascot) -> Flow {
        // `throwie_action_clean` del C reactiva la IE al soltarla.
        if self.current_embedded(mascot) == Some(EmbeddedAction::ThrowIe) {
            self.request_ie_restore();
        }
        if let Some(index) = fall_behavior(&mascot.prototype) {
            set_behavior_index_inner(mascot, index, None);
        }
        Flow::Reenter
    }

    fn current_embedded(&self, mascot: &Mascot) -> Option<EmbeddedAction> {
        mascot
            .current_action
            .as_ref()
            .and_then(|reference| mascot.prototype.actions.get(reference.action))
            .map(|action| action.embedded)
    }

    fn request_ie_restore(&self) -> bool {
        self.ctx
            .ie_commands
            .is_some_and(|sender| sender.send(IeCommand::Restore).is_ok())
    }

    fn ie_available(&self) -> bool {
        self.ctx.options.window_throwing
            && self
                .local_ie()
                .is_some_and(|ie| ie.width != 0 && ie.height != 0)
    }

    fn to_mascot_y(&self, screen_y: i32) -> i32 {
        if screen_y == -1 {
            -1
        } else {
            self.ctx.screen.height - screen_y
        }
    }

    /// Mueve la mascota usando `wl_physics` para recortar contra los bordes.
    /// Devuelve `(x, y, clamped)`.
    fn move_to(&self, mascot: &mut Mascot, tx: i32, ty: i32, mask: i32) -> (i32, i32, bool) {
        let sx = mascot.x();
        // `wl_physics` trabaja en coordenadas de pantalla (y crece hacia
        // abajo), igual que `environment_move` en el C. Las variables `Y` de
        // las mascotas crecen desde el suelo, así que hay que convertir en
        // ambos sentidos.
        let sy = self.to_screen_y(mascot.y());
        let ty_screen = self.to_screen_y(ty);
        let mut out_x = tx;
        let mut out_y_screen = ty_screen;
        let flags = wl_physics::check_movement_collision(
            &self.screen_box(),
            sx,
            sy,
            tx,
            ty_screen,
            mask,
            &mut out_x,
            &mut out_y_screen,
        );
        // `environment_move` en el C: si la salida ya frenó el movimiento no se
        // comprueba la IE; si no, la ventana es una plataforma (sólo borde
        // superior, se ignora su borde inferior).
        let mut ie_clamped = false;
        if flags & wl_physics::COLLISION_MASK == 0 {
            if let Some(ie) = self.local_ie() {
                // Tras un clamp anterior la mascota queda exactamente sobre
                // `ie.y`. Como los bordes son inclusivos, `check_movement_collision`
                // ya no ve una entrada desde fuera y dejaría caer a la mascota a
                // través de la ventana en el siguiente tick. Sostener el borde
                // superior reproduce `mascot_get_border_type()` del C.
                if sy == ie.y
                    && out_x >= ie.x
                    && out_x <= ie.x.saturating_add(ie.width)
                    && out_y_screen > ie.y
                {
                    out_y_screen = ie.y;
                    ie_clamped = true;
                }
                let ie_box = wl_physics::BoundingBox {
                    collision_type: wl_physics::OUTER_COLLISION,
                    x: ie.x,
                    y: ie.y,
                    width: ie.width,
                    height: ie.height,
                };
                let mut ie_x = out_x;
                let mut ie_y_screen = out_y_screen;
                let ie_flags = wl_physics::check_movement_collision(
                    &ie_box,
                    sx,
                    sy,
                    out_x,
                    out_y_screen,
                    border::FLOOR,
                    &mut ie_x,
                    &mut ie_y_screen,
                );
                if ie_flags & wl_physics::COLLISION_MASK != 0 {
                    out_x = ie_x;
                    out_y_screen = ie_y_screen;
                    ie_clamped = true;
                }
            }
        }
        let out_y = self.to_mascot_y(out_y_screen);
        let clamped = out_x != tx
            || out_y != ty
            || (flags & wl_physics::COLLISION_RESULT_OOB) != 0
            || ie_clamped;
        mascot.set_x(out_x);
        mascot.set_y(out_y);
        (out_x, out_y, clamped)
    }

    fn to_screen_y(&self, mascot_y: i32) -> i32 {
        self.ctx.screen.height - mascot_y
    }

    /// Tipos de borde en el enum del original: none/floor/ceiling/wall.
    ///
    /// `Y` se mide desde el suelo, por lo que `y == 0` es el suelo (`FLOOR`) e
    /// `y == screen.height` es el techo (`CEILING`), al revés que en
    /// coordenadas de pantalla.
    fn border(&self, mascot: &Mascot) -> i32 {
        let x = mascot.x();
        let sy = self.to_screen_y(mascot.y());
        let left = self.ctx.screen.x;
        let right = left + self.ctx.screen.width;
        let bottom = self.ctx.screen.height;
        // Orden de `check_collision_at` del C: techo, paredes, suelo. `sy` es
        // local a la superficie (crece hacia abajo), igual que el rect de la
        // workarea. Sólo cuenta estar exactamente sobre el borde; fuera de la
        // caja el tipo es `NONE` y `mascot_out_of_bounds_check` recoloca.
        if sy == 0 && x >= left && x <= right {
            return border::CEILING;
        }
        if (x == left || x == right) && (0..=bottom).contains(&sy) {
            return border::LEFT | border::RIGHT;
        }
        if sy == bottom && x >= left && x <= right {
            return border::FLOOR;
        }
        // El C completa `mascot_get_border_type()` con
        // `environment_get_border_type_rect()` sobre la IE. Como la caja es
        // OUTER_COLLISION, `check_collision_at` devuelve CEILING en el borde
        // superior, pero para la mascota ese borde es FLOOR (y el inferior es
        // CEILING). Sin esto, `Fall`/`Stand`/`Walk` no reconocen que la
        // mascota está sobre una ventana y vuelven a caer a través de ella.
        if let Some(ie) = self.local_ie().filter(|ie| ie.width > 0 && ie.height > 0) {
            let ie_box = wl_physics::BoundingBox {
                collision_type: wl_physics::OUTER_COLLISION,
                x: ie.x,
                y: ie.y,
                width: ie.width,
                height: ie.height,
            };
            let edges = wl_physics::check_collision_at(&ie_box, x, sy, 0);
            if edges & border::CEILING != 0 {
                return border::FLOOR;
            }
            if edges & (border::LEFT | border::RIGHT) != 0 {
                return border::LEFT | border::RIGHT;
            }
            if edges & border::FLOOR != 0 {
                return border::CEILING;
            }
        }
        border::NONE
    }

    fn border_matches(&self, mascot: &Mascot, required: i32) -> bool {
        let runtime = self.border(mascot);
        if required == border::ANY {
            return true;
        }
        if required == (border::LEFT | border::RIGHT) || required == 3 {
            return runtime == (border::LEFT | border::RIGHT) || runtime == 3;
        }
        if required == border::LEFT || required == border::RIGHT {
            return runtime == required
                || runtime == (border::LEFT | border::RIGHT)
                || runtime == 3;
        }
        required == runtime
    }

    fn out_of_bounds(&self, mascot: &mut Mascot) -> bool {
        let x = mascot.x();
        let y = mascot.y();
        if x >= self.ctx.screen.x
            && x <= self.ctx.screen.x + self.ctx.screen.width
            && y >= 0
            && y <= self.ctx.screen.height
            && mascot.state != MascotState::Jump
        {
            return false;
        }
        let width = self.ctx.screen.width.max(1) as u64;
        let x = (random_u64() % width) as i32 + self.ctx.screen.x;
        let y = if self.ctx.screen.height > 300 {
            self.ctx.screen.height - 256
        } else {
            self.ctx.screen.height / 2
        };
        mascot.set_x(x);
        mascot.set_y(y);
        mascot.state = MascotState::None;
        mascot.current_pose = None;
        if let Some(index) = fall_behavior(&mascot.prototype) {
            set_behavior_index_inner(mascot, index, None);
        }
        true
    }

    fn attach_pose(&self, mascot: &mut Mascot, pose: usize, tick: u32) {
        let proto = &mascot.prototype;
        let Some(animation) = mascot.current_animation.and_then(|i| proto.animation(i)) else {
            return;
        };
        let Some(frame) = animation.frames.get(pose) else {
            return;
        };
        let (vx, vy) = (frame.velocity_x, frame.velocity_y);
        mascot.current_pose = Some(pose);
        mascot.next_frame_tick = tick.wrapping_add(frame.duration);
        if !matches!(
            mascot.state,
            MascotState::Fall | MascotState::Jump | MascotState::IeFall
        ) {
            mascot.set_variable_f(var::VELOCITY_X, vx as f32);
            mascot.set_variable_f(var::VELOCITY_Y, vy as f32);
        }
    }

    fn select_animation(&self, mascot: &mut Mascot, action: &Action) -> Result<Option<usize>, ()> {
        for (index, content) in action.content.iter().enumerate() {
            let ActionContent::Animation(animation) = content else {
                return Err(());
            };
            let condition = mascot
                .prototype
                .animation(*animation)
                .and_then(|a| a.condition);
            match self.condition(mascot, condition, false) {
                Flow::Error => return Err(()),
                Flow::Next => continue,
                _ => {
                    mascot.animation_index = index;
                    return Ok(Some(*animation));
                }
            }
        }
        Ok(None)
    }

    /// Avanza un fotograma. `Devuelve None`, una pose o el fin de la animación.
    fn step_frame(
        &self,
        mascot: &mut Mascot,
        tick: u32,
        loop_frames: bool,
    ) -> Result<Option<Option<usize>>, ()> {
        if mascot.next_frame_tick > tick {
            return Ok(None);
        }
        let Some(animation_index) = mascot.current_animation else {
            return Ok(None);
        };
        let Some(animation) = mascot.prototype.animation(animation_index) else {
            return Err(());
        };
        if mascot.frame_index >= animation.frames.len() {
            if loop_frames {
                mascot.frame_index = 0;
            } else {
                return Ok(Some(None));
            }
        }
        let pose = mascot.frame_index;
        mascot.frame_index += 1;
        Ok(Some(Some(pose)))
    }

    // ------------------------------------------------------------------
    // Variables sobreescritas
    // ------------------------------------------------------------------

    /// Asigna una variable definida por la acción o sobreescrita por la
    /// referencia. Devuelve si la variable tenía valor (`used` en C).
    fn assign(
        &self,
        mascot: &mut Mascot,
        action: &Action,
        reference: &ActionReference,
        id: u16,
    ) -> Result<bool, ()> {
        let proto = &mascot.prototype;
        let kind = proto
            .variables
            .get(id as usize)
            .map(|v| v.kind)
            .unwrap_or(VariableKind::Int);
        let write = |mascot: &mut Mascot, value: f32| match kind {
            VariableKind::Float => mascot.set_variable_f(id, value),
            VariableKind::Int => mascot.set_variable_i(id, value as i32),
        };

        if let Some((_, expression)) = reference
            .locals
            .iter()
            .find(|(variable, _)| *variable == id)
        {
            let value = self.eval(mascot, *expression)?;
            write(mascot, value);
            return Ok(true);
        }
        if action.variables.contains(&id) {
            if let Some(variable) = proto.variables.get(id as usize) {
                let value = match variable.expression {
                    Some(expression) => self.eval(mascot, expression)?,
                    None => variable.value,
                };
                write(mascot, value);
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn assign_expression(
        &self,
        mascot: &mut Mascot,
        action: &Action,
        reference: &ActionReference,
        id: u16,
        default: f32,
    ) -> Result<bool, ()> {
        let used = self.assign(mascot, action, reference, id)?;
        if !used {
            mascot.set_variable_f(id, default);
        }
        Ok(used)
    }

    // ------------------------------------------------------------------
    // Inicialización de acciones
    // ------------------------------------------------------------------

    fn init(&self, mascot: &mut Mascot, reference: &ActionReference) -> Flow {
        let proto = mascot.prototype.clone();
        let Some(action) = proto.actions.get(reference.action) else {
            return Flow::Error;
        };
        let embedded = action.embedded;
        let kind = action.kind;

        let needs_frames = embedded != EmbeddedAction::Look
            && embedded != EmbeddedAction::Offset
            && embedded != EmbeddedAction::Broadcast
            && !matches!(
                embedded,
                EmbeddedAction::None | EmbeddedAction::Unknown | EmbeddedAction::Unsupported
            );
        if needs_frames
            && action.content.is_empty()
            && !matches!(kind, ActionType::Sequence | ActionType::Select)
        {
            return Flow::Error;
        }
        if (embedded == EmbeddedAction::Look || embedded == EmbeddedAction::Offset)
            && !action.content.is_empty()
        {
            return Flow::Error;
        }

        let ground_check = matches!(kind, ActionType::Animate | ActionType::Stay)
            || matches!(
                embedded,
                EmbeddedAction::Clone
                    | EmbeddedAction::Interact
                    | EmbeddedAction::Dispose
                    | EmbeddedAction::Transform
                    | EmbeddedAction::Thrown
            );
        if ground_check && !self.border_matches(mascot, action.border_type) {
            return self.ground_failure(mascot);
        }
        if (kind == ActionType::Move
            || kind == ActionType::Sequence
            || kind == ActionType::Select
            || embedded == EmbeddedAction::ScanMove
            || embedded == EmbeddedAction::ScanJump
            || embedded == EmbeddedAction::DragResist
            || embedded == EmbeddedAction::Transform)
            && !self.border_matches(mascot, action.border_type)
        {
            return Flow::Next;
        }

        let conditions = self.conditions(mascot, reference, action, false);
        if conditions != Flow::Ok {
            return conditions;
        }

        mascot.animation_index = 0;
        mascot.frame_index = 0;
        mascot.next_frame_tick = 0;
        mascot.current_pose = None;
        mascot.action_tick = self.ctx.tick;
        mascot.force_pop_next_action = false;
        mascot.action_duration = self.duration(mascot, reference);

        match (kind, embedded) {
            (ActionType::Sequence | ActionType::Select, _) => {
                set_sequence_pos(mascot.id, 0);
                mascot.current_affordance = None;
            }
            (ActionType::Move, _) => {
                mascot.set_variable_i(var::TARGET_X, 0);
                mascot.set_variable_i(var::TARGET_Y, 0);
                mascot.set_variable_f(var::VELOCITY_X, 0.0);
                mascot.set_variable_f(var::VELOCITY_Y, 0.0);
                let target_x = self.assign(mascot, action, reference, var::TARGET_X);
                let target_y = self.assign(mascot, action, reference, var::TARGET_Y);
                if !matches!(target_x, Ok(true)) {
                    mascot.set_variable_i(var::TARGET_X, -1);
                }
                if !matches!(target_y, Ok(true)) {
                    mascot.set_variable_i(var::TARGET_Y, -1);
                }
                if target_x.is_err() || target_y.is_err() {
                    return Flow::Error;
                }
                self.clamp_target(mascot);
                mascot.state = MascotState::Move;
                mascot.current_affordance = action.affordance.clone();
            }
            (ActionType::Animate | ActionType::Stay, _) => {
                mascot.state = MascotState::Stay;
                mascot.current_affordance = action.affordance.clone();
            }
            (_, EmbeddedAction::Look) => {
                if self
                    .assign(mascot, action, reference, var::LOOKING_RIGHT)
                    .is_err()
                {
                    return Flow::Error;
                }
                return Flow::Next;
            }
            (_, EmbeddedAction::Offset) => {
                let x = mascot.x();
                let y = mascot.y();
                let offset_x = self.assign(mascot, action, reference, var::X);
                let offset_y = self.assign(mascot, action, reference, var::Y);
                if offset_x.is_err() || offset_y.is_err() {
                    return Flow::Error;
                }
                let new_x = x.wrapping_add(mascot.variable_i(var::X));
                let new_y = y.wrapping_sub(mascot.variable_i(var::Y));
                mascot.set_x(new_x);
                mascot.set_y(new_y);
                return Flow::Next;
            }
            (_, EmbeddedAction::Fall) => {
                let flow = self.init_fall(mascot, action, reference, false);
                if flow != Flow::Ok {
                    return flow;
                }
            }
            (_, EmbeddedAction::FallWithIe) => {
                let flow = self.init_fall(mascot, action, reference, true);
                if flow != Flow::Ok {
                    return flow;
                }
            }
            (_, EmbeddedAction::Jump) | (_, EmbeddedAction::ScanJump) => {
                mascot.set_variable_i(var::TARGET_X, 0);
                mascot.set_variable_i(var::TARGET_Y, 0);
                mascot.set_variable_f(var::VELOCITY_PARAM, 0.0);
                mascot.action_duration = self.ctx.tick.wrapping_add(5);
                let target_x = self.assign(mascot, action, reference, var::TARGET_X);
                let target_y = self.assign(mascot, action, reference, var::TARGET_Y);
                if self
                    .assign_expression(mascot, action, reference, var::VELOCITY_PARAM, 20.0)
                    .is_err()
                    || target_x.is_err()
                    || target_y.is_err()
                {
                    return Flow::Error;
                }
                if embedded == EmbeddedAction::ScanJump {
                    let Some(target) = self.target_snapshot(mascot) else {
                        mascot.set_variable_i(var::TARGET_X, -1);
                        mascot.target_mascot = None;
                        return Flow::Next;
                    };
                    mascot.target_mascot = Some(target.id);
                    mascot.set_variable_i(var::TARGET_X, target.x);
                    mascot.set_variable_i(var::TARGET_Y, target.y);
                } else if mascot.variable_i(var::TARGET_X) == -1
                    || mascot.variable_i(var::TARGET_Y) == -1
                {
                    mascot.set_variable_f(var::VELOCITY_PARAM, 0.0);
                    mascot.set_variable_i(var::TARGET_X, 0);
                    mascot.set_variable_i(var::TARGET_Y, 0);
                    return Flow::Next;
                }
                let y = self.to_mascot_y(mascot.variable_i(var::TARGET_Y));
                mascot.set_variable_i(var::TARGET_Y, y);
                mascot.state = MascotState::Jump;
                mascot.current_affordance = action.affordance.clone();
            }
            (_, EmbeddedAction::Drag) | (_, EmbeddedAction::DragResist) => {
                mascot.action_tick = self.ctx.tick;
                mascot.action_data =
                    (mascot.x() as i64 & 0xffff_ffff) | ((mascot.y() as i64 & 0xffff_ffff) << 32);
                mascot.state = if embedded == EmbeddedAction::Drag {
                    MascotState::Drag
                } else {
                    MascotState::DragResist
                };
                mascot.current_affordance = None;
            }
            (_, EmbeddedAction::Clone) => {
                if !self.ctx.options.breeding
                    || self.ctx.options.mascot_limit
                        <= MASCOT_TOTAL_COUNT.load(Ordering::Relaxed) as usize
                {
                    return Flow::Next;
                }
                mascot.born_count = 0;
                mascot.born_tick = self.ctx.tick as u16;
                for id in [
                    var::BORN_X,
                    var::BORN_Y,
                    var::BORN_INTERVAL,
                    var::BORN_COUNT,
                ] {
                    if self.assign(mascot, action, reference, id).is_err() {
                        return Flow::Error;
                    }
                }
                if mascot.variable_i(var::BORN_COUNT) == 0 {
                    mascot.set_variable_i(var::BORN_COUNT, 1);
                }
                mascot.current_affordance = None;
            }
            (_, EmbeddedAction::ScanMove) => {
                let Some(target) = self.target_snapshot(mascot) else {
                    return Flow::Next;
                };
                mascot.target_mascot = Some(target.id);
                mascot.set_variable_f(var::VELOCITY_X, 0.0);
                mascot.set_variable_f(var::VELOCITY_Y, 0.0);
                mascot.state = MascotState::ScanMove;
                mascot.current_affordance = None;
            }
            (_, EmbeddedAction::Interact) => {
                mascot.state = MascotState::Interact;
                mascot.current_affordance = action.affordance.clone();
            }
            (_, EmbeddedAction::Dispose) => {
                mascot.state = MascotState::Animate;
                mascot.current_affordance = action.affordance.clone();
            }
            (_, EmbeddedAction::Transform) => {
                if action.transform_target.is_none() {
                    return Flow::Next;
                }
                mascot.current_affordance = None;
            }
            (_, EmbeddedAction::Thrown) => {
                mascot.state = MascotState::None;
                mascot.current_affordance = action.affordance.clone();
            }
            (_, EmbeddedAction::WalkWithIe) => {
                let flow = self.init_walk_ie(mascot, action, reference);
                if flow != Flow::Ok {
                    return flow;
                }
            }
            (_, EmbeddedAction::ThrowIe) => {
                let flow = self.init_throw_ie(mascot, action, reference);
                if flow != Flow::Ok {
                    return flow;
                }
            }
            _ => return Flow::Next,
        }
        Flow::Ok
    }

    fn init_fall(
        &self,
        mascot: &mut Mascot,
        action: &Action,
        reference: &ActionReference,
        with_ie: bool,
    ) -> Flow {
        for id in [
            var::VELOCITY_X,
            var::VELOCITY_Y,
            var::AIR_DRAG_X,
            var::AIR_DRAG_Y,
            var::INITIAL_VX,
            var::INITIAL_VY,
        ] {
            mascot.set_variable_f(id, 0.0);
        }
        if with_ie {
            if !self.ie_available() {
                return self.ie_or_fall(mascot);
            }
            if self
                .assign(mascot, action, reference, var::IE_OFFSET_X)
                .is_err()
                || self
                    .assign(mascot, action, reference, var::IE_OFFSET_Y)
                    .is_err()
            {
                return Flow::Error;
            }
        }
        for id in [
            var::INITIAL_VX,
            var::INITIAL_VY,
            var::AIR_DRAG_X,
            var::AIR_DRAG_Y,
            var::GRAVITY,
        ] {
            if self.assign(mascot, action, reference, id).is_err() {
                return Flow::Error;
            }
        }
        if !with_ie {
            // `fallwithie.c` no aplica las restricciones de borde de `fall.c`.
            let border = self.border(mascot);
            if mascot.variable_f(var::INITIAL_VY) < 0.0 && border == border::CEILING {
                return Flow::Next;
            }
            if mascot.variable_f(var::INITIAL_VY) >= 0.0 && border != border::NONE {
                return Flow::Next;
            }
            if mascot.variable_f(var::INITIAL_VX) == 0.0
                && (border & (border::LEFT | border::RIGHT)) != 0
            {
                return Flow::Next;
            }
        }
        mascot.set_variable_f(var::VELOCITY_X, mascot.variable_f(var::INITIAL_VX));
        mascot.set_variable_f(var::VELOCITY_Y, mascot.variable_f(var::INITIAL_VY));
        if self
            .assign_expression(mascot, action, reference, var::AIR_DRAG_X, 0.05)
            .is_err()
            || self
                .assign_expression(mascot, action, reference, var::AIR_DRAG_Y, 0.1)
                .is_err()
            || self
                .assign_expression(mascot, action, reference, var::GRAVITY, 2.0)
                .is_err()
        {
            return Flow::Error;
        }
        mascot.state = if with_ie {
            MascotState::IeFall
        } else {
            MascotState::Fall
        };
        mascot.action_duration = self.ctx.tick.wrapping_add(5);
        mascot.current_affordance = action.affordance.clone();
        Flow::Ok
    }

    fn init_walk_ie(
        &self,
        mascot: &mut Mascot,
        action: &Action,
        reference: &ActionReference,
    ) -> Flow {
        if !self.ie_available() {
            return self.ie_or_fall(mascot);
        }
        mascot.set_variable_i(var::TARGET_X, 0);
        mascot.set_variable_i(var::TARGET_Y, 0);
        mascot.set_variable_f(var::VELOCITY_X, 0.0);
        mascot.set_variable_f(var::VELOCITY_Y, 0.0);
        let target_x = self.assign(mascot, action, reference, var::TARGET_X);
        let target_y = self.assign(mascot, action, reference, var::TARGET_Y);
        if self
            .assign(mascot, action, reference, var::IE_OFFSET_X)
            .is_err()
            || self
                .assign(mascot, action, reference, var::IE_OFFSET_Y)
                .is_err()
            || target_x.is_err()
            || target_y.is_err()
        {
            return Flow::Error;
        }
        if !matches!(target_x, Ok(true)) {
            mascot.set_variable_i(var::TARGET_X, -1);
        }
        if !matches!(target_y, Ok(true)) {
            mascot.set_variable_i(var::TARGET_Y, -1);
        }
        self.clamp_target(mascot);
        mascot.state = MascotState::IeWalk;
        mascot.current_affordance = action.affordance.clone();
        Flow::Ok
    }

    fn init_throw_ie(
        &self,
        mascot: &mut Mascot,
        action: &Action,
        reference: &ActionReference,
    ) -> Flow {
        if !self.ie_available() {
            return self.ie_or_fall(mascot);
        }
        if self
            .assign_expression(mascot, action, reference, var::INITIAL_VX, 32.0)
            .is_err()
            || self
                .assign_expression(mascot, action, reference, var::INITIAL_VY, -10.0)
                .is_err()
            || self
                .assign_expression(mascot, action, reference, var::GRAVITY, 0.5)
                .is_err()
        {
            return Flow::Error;
        }
        mascot.state = MascotState::IeThrow;
        // `action_data` guarda el punto de partida local de la IE (x, y), como
        // el `throwie_action_data` del C. `action_tick` ya vale el tick de inicio.
        let ie = self.local_ie().unwrap_or_default();
        mascot.action_data = (ie.x as i64 & 0xffff_ffff) | ((ie.y as i64 & 0xffff_ffff) << 32);
        mascot.current_affordance = action.affordance.clone();
        Flow::Ok
    }

    fn ground_failure(&self, mascot: &mut Mascot) -> Flow {
        if self.border(mascot) != border::FLOOR {
            if let Some(index) = fall_behavior(&mascot.prototype) {
                set_behavior_index_inner(mascot, index, None);
            }
            clean_action(mascot);
            Flow::Reenter
        } else {
            Flow::Next
        }
    }

    fn clamp_target(&self, mascot: &mut Mascot) {
        let left = self.ctx.screen.x;
        let right = self.ctx.screen.x + self.ctx.screen.width;
        if mascot.variable_i(var::TARGET_X) != -1 {
            let x = mascot.variable_i(var::TARGET_X).clamp(left, right);
            mascot.set_variable_i(var::TARGET_X, x);
        }
        if mascot.variable_i(var::TARGET_Y) != -1 {
            let y = mascot
                .variable_i(var::TARGET_Y)
                .clamp(0, self.ctx.screen.height);
            mascot.set_variable_i(var::TARGET_Y, y);
        }
    }

    fn target_snapshot(&self, mascot: &Mascot) -> Option<MascotSnapshot> {
        let affordance = mascot
            .prototype
            .actions
            .get(mascot.current_action.as_ref()?.action)
            .and_then(|a| a.affordance.as_deref())?;
        self.ctx
            .others
            .iter()
            .filter(|other| other.affordance.as_deref() == Some(affordance))
            .max_by_key(|_| random_u64())
            .cloned()
    }

    // ------------------------------------------------------------------
    // Selección de la siguiente acción / fotograma
    // ------------------------------------------------------------------

    /// Una acción que exige un borde para mantenerse en pie lo valida al
    /// iniciarse, pero el soporte puede desaparecer después (típicamente al
    /// cerrar la IE sobre la que estaba parada). `Any` no cuenta como acción
    /// "de suelo": puede ejecutarse legítimamente en el aire.
    fn ground_action_lost(&self, mascot: &Mascot) -> bool {
        let Some(reference) = mascot.current_action.as_ref() else {
            return false;
        };
        let Some(action) = mascot.prototype.actions.get(reference.action) else {
            return false;
        };
        let grounded = matches!(action.kind, ActionType::Animate | ActionType::Stay)
            || matches!(
                action.embedded,
                EmbeddedAction::Clone
                    | EmbeddedAction::Interact
                    | EmbeddedAction::Dispose
                    | EmbeddedAction::Transform
                    | EmbeddedAction::Thrown
            );
        grounded
            && action.border_type != border::ANY
            && !self.border_matches(mascot, action.border_type)
    }

    fn next(&self, mascot: &mut Mascot) -> NextOutcome {
        // Como en las implementaciones C, perder la IE durante la acción la
        // degrada a `Fall` antes de seguir moviendo ventanas.
        if matches!(
            self.current_embedded(mascot),
            Some(EmbeddedAction::WalkWithIe | EmbeddedAction::FallWithIe | EmbeddedAction::ThrowIe)
        ) && !self.ie_available()
        {
            self.ie_or_fall(mascot);
            return NextOutcome {
                status: Flow::Reenter,
                ..Default::default()
            };
        }
        // `init` comprueba el borde sólo al empezar la acción. Una ventana
        // puede cerrarse (o dejar a la mascota fuera de ella) mientras una
        // acción `Stay`/`Animate` sigue en bucle; sin revalidar, la mascota se
        // queda congelada en el aire en lugar de caer.
        if self.ground_action_lost(mascot) {
            let status = self.ground_failure(mascot);
            return NextOutcome {
                status,
                ..Default::default()
            };
        }
        let outcome = self.next_inner(mascot);
        // Al terminar `ThrowIE`, el C libera la ventana (`plugins_reactivate_ie`).
        if outcome.status == Flow::Next
            && self.current_embedded(mascot) == Some(EmbeddedAction::ThrowIe)
        {
            self.request_ie_restore();
        }
        outcome
    }

    fn next_inner(&self, mascot: &mut Mascot) -> NextOutcome {
        let Some(reference) = mascot.current_action.clone() else {
            return NextOutcome {
                status: Flow::Next,
                ..Default::default()
            };
        };
        let proto = mascot.prototype.clone();
        let Some(action) = proto.actions.get(reference.action) else {
            return NextOutcome {
                status: Flow::Error,
                ..Default::default()
            };
        };
        let embedded = action.embedded;
        let kind = action.kind;
        let tick = self.ctx.tick;

        if mascot.action_duration != 0
            && tick >= mascot.action_duration
            && kind != ActionType::Select
        {
            let status = match embedded {
                EmbeddedAction::Transform => Flow::Transform,
                EmbeddedAction::Dispose => Flow::Dispose,
                _ => Flow::Next,
            };
            return NextOutcome {
                status,
                ..Default::default()
            };
        }

        if (matches!(
            kind,
            ActionType::Move | ActionType::Sequence | ActionType::Select
        ) || matches!(
            embedded,
            EmbeddedAction::ScanMove | EmbeddedAction::DragResist
        )) && !self.border_matches(mascot, action.border_type)
        {
            return NextOutcome {
                status: Flow::Next,
                ..Default::default()
            };
        }

        let conditions = self.conditions(mascot, &reference, action, true);
        if conditions != Flow::Ok {
            return NextOutcome {
                status: conditions,
                ..Default::default()
            };
        }

        match (kind, embedded) {
            (ActionType::Sequence, _) => return self.next_sequence(mascot, action, tick),
            (ActionType::Select, _) => return self.next_select(mascot, action, tick),
            (
                _,
                EmbeddedAction::Look
                | EmbeddedAction::Offset
                | EmbeddedAction::Broadcast
                | EmbeddedAction::Unknown
                | EmbeddedAction::Unsupported,
            ) => {
                return NextOutcome {
                    status: Flow::Next,
                    ..Default::default()
                };
            }
            _ => {}
        }

        if embedded == EmbeddedAction::Fall && self.fall_must_end(mascot) {
            return NextOutcome {
                status: Flow::Next,
                ..Default::default()
            };
        }
        if embedded == EmbeddedAction::Jump && mascot.variable_i(var::TARGET_X) == mascot.x() {
            return NextOutcome {
                status: Flow::Next,
                ..Default::default()
            };
        }
        if embedded == EmbeddedAction::Clone {
            return self.next_clone(mascot, &reference, action, tick);
        }
        if matches!(embedded, EmbeddedAction::Drag | EmbeddedAction::DragResist) {
            return self.next_dragging(mascot, action, tick);
        }
        if matches!(
            embedded,
            EmbeddedAction::ScanMove | EmbeddedAction::ScanJump
        ) {
            let Some(target) = mascot
                .target_mascot
                .and_then(|id| self.ctx.others.iter().find(|other| other.id == id).cloned())
            else {
                return NextOutcome {
                    status: Flow::Next,
                    ..Default::default()
                };
            };
            let dx = target.x - mascot.x();
            let dy = target.y - mascot.y();
            let distance = ((dx * dx + dy * dy) as f64).sqrt() as i32;
            let target_velocity = 0.0f32;
            let my_velocity = (mascot.variable_f(var::VELOCITY_X).powi(2)
                + mascot.variable_f(var::VELOCITY_Y).powi(2))
            .sqrt()
                * 2.0;
            if distance <= my_velocity.max(target_velocity) as i32 {
                clean_action(mascot);
                if let Some(behavior) = action.target_behavior.as_deref() {
                    set_behavior(mascot, behavior);
                }
                return NextOutcome {
                    status: Flow::Reenter,
                    ..Default::default()
                };
            }
            mascot.set_variable_i(var::TARGET_X, target.x);
            mascot.set_variable_i(var::TARGET_Y, target.y);
        }
        if (kind == ActionType::Move || embedded == EmbeddedAction::WalkWithIe)
            && self.move_target_reached(mascot)
        {
            return NextOutcome {
                status: Flow::Next,
                ..Default::default()
            };
        }

        let animation = match self.select_animation(mascot, action) {
            Ok(Some(index)) => index,
            Ok(None) => {
                return NextOutcome {
                    status: Flow::Next,
                    ..Default::default()
                }
            }
            Err(()) => {
                return NextOutcome {
                    status: Flow::Error,
                    ..Default::default()
                }
            }
        };
        if mascot.current_animation != Some(animation) {
            mascot.frame_index = 0;
            mascot.next_frame_tick = tick;
            return NextOutcome {
                status: Flow::Reenter,
                animation: Some(animation),
                ..Default::default()
            };
        }

        let loops = embedded == EmbeddedAction::Fall
            || embedded == EmbeddedAction::Jump
            || embedded == EmbeddedAction::Drag
            || embedded == EmbeddedAction::DragResist
            || embedded == EmbeddedAction::ScanMove
            || embedded == EmbeddedAction::ScanJump
            || action.looped
            || mascot.action_duration != 0;
        match self.step_frame(mascot, tick, loops) {
            Ok(Some(Some(pose))) => NextOutcome {
                status: Flow::Ok,
                pose: Some(pose),
                ..Default::default()
            },
            Ok(Some(None)) => NextOutcome {
                status: match embedded {
                    EmbeddedAction::Dispose => Flow::Dispose,
                    EmbeddedAction::Transform => Flow::Transform,
                    EmbeddedAction::Clone => Flow::Clone,
                    _ => Flow::Next,
                },
                ..Default::default()
            },
            Ok(None) => NextOutcome {
                status: Flow::Ok,
                ..Default::default()
            },
            Err(()) => NextOutcome {
                status: Flow::Error,
                ..Default::default()
            },
        }
    }

    fn fall_must_end(&self, mascot: &Mascot) -> bool {
        let border = self.border(mascot);
        let velocity = mascot.variable_f(var::VELOCITY_Y);
        if (border & (border::LEFT | border::RIGHT)) != 0 || border == 3 {
            return true;
        }
        if velocity != 0.0 {
            (border == border::CEILING && velocity < 0.0)
                || (border == border::FLOOR && velocity > 0.0)
        } else {
            border != border::NONE
        }
    }

    fn move_target_reached(&self, mascot: &Mascot) -> bool {
        let tx = mascot.variable_i(var::TARGET_X);
        let ty = mascot.variable_i(var::TARGET_Y);
        (mascot.x() == tx || tx == -1) && (mascot.y() == self.to_mascot_y(ty) || ty == -1)
    }

    fn next_sequence(&self, mascot: &mut Mascot, action: &Action, _tick: u32) -> NextOutcome {
        // Igual que `sequence_action_next`: se devuelve el subíndice actual y
        // ya se deja apuntando al siguiente.
        let index = sequence_pos(mascot.id);
        set_sequence_pos(mascot.id, index + 1);
        let index = if index >= action.content.len() {
            if action.looped || mascot.action_duration != 0 {
                set_sequence_pos(mascot.id, 0);
                0
            } else {
                return NextOutcome {
                    status: Flow::Next,
                    ..Default::default()
                };
            }
        } else {
            index
        };
        let reference = match action.content.get(index) {
            Some(ActionContent::Action(inner)) => Some(ActionReference {
                action: *inner,
                ..Default::default()
            }),
            Some(ActionContent::ActionReference(inner)) => Some(inner.clone()),
            Some(ActionContent::Animation(_)) => {
                return NextOutcome {
                    status: Flow::Error,
                    ..Default::default()
                }
            }
            Some(ActionContent::None) | None => None,
        };
        match reference {
            Some(reference) => NextOutcome {
                status: Flow::Reenter,
                action: Some(reference),
                ..Default::default()
            },
            None => NextOutcome {
                status: Flow::Next,
                ..Default::default()
            },
        }
    }

    fn next_select(&self, mascot: &mut Mascot, action: &Action, tick: u32) -> NextOutcome {
        for content in &action.content {
            let reference = match content {
                ActionContent::Action(inner) => ActionReference {
                    action: *inner,
                    ..Default::default()
                },
                ActionContent::ActionReference(inner) => inner.clone(),
                ActionContent::Animation(_) => {
                    return NextOutcome {
                        status: Flow::Error,
                        ..Default::default()
                    }
                }
                ActionContent::None => continue,
            };
            let Some(sub) = mascot.prototype.actions.get(reference.action) else {
                continue;
            };
            if !self.border_matches(mascot, sub.border_type) {
                continue;
            }
            let conditions = self.conditions(mascot, &reference, sub, false);
            if conditions != Flow::Ok {
                continue;
            }
            return NextOutcome {
                status: Flow::Reenter,
                action: Some(reference),
                ..Default::default()
            };
        }
        let _ = tick;
        NextOutcome {
            status: Flow::Next,
            ..Default::default()
        }
    }

    fn next_clone(
        &self,
        mascot: &mut Mascot,
        reference: &ActionReference,
        action: &Action,
        tick: u32,
    ) -> NextOutcome {
        if action.content.is_empty() {
            return NextOutcome {
                status: Flow::Clone,
                ..Default::default()
            };
        }
        if self.out_of_bounds(mascot) {
            return NextOutcome {
                status: Flow::Reenter,
                ..Default::default()
            };
        }
        if mascot.variable_i(var::BORN_COUNT) > mascot.born_count as i32
            && mascot.action_duration != 0
            && tick >= mascot.action_duration
        {
            return NextOutcome {
                status: Flow::Clone,
                ..Default::default()
            };
        }
        if mascot.variable_i(var::BORN_INTERVAL) > 0
            && tick.saturating_sub(mascot.born_tick as u32)
                > mascot.variable_i(var::BORN_INTERVAL) as u32
            && (mascot.born_count as i32) < mascot.variable_i(var::BORN_COUNT)
        {
            return NextOutcome {
                status: Flow::Clone,
                ..Default::default()
            };
        }
        // Breeding usa la misma maquinaria de animación que `Animate`.
        let animation = match self.select_animation(mascot, action) {
            Ok(Some(index)) => index,
            Ok(None) => {
                return NextOutcome {
                    status: Flow::Next,
                    ..Default::default()
                }
            }
            Err(()) => {
                return NextOutcome {
                    status: Flow::Error,
                    ..Default::default()
                }
            }
        };
        let _ = reference;
        if mascot.current_animation != Some(animation) {
            mascot.frame_index = 0;
            mascot.next_frame_tick = tick;
            return NextOutcome {
                status: Flow::Reenter,
                animation: Some(animation),
                ..Default::default()
            };
        }
        let loops = action.looped || mascot.action_duration != 0;
        match self.step_frame(mascot, tick, loops) {
            Ok(Some(Some(pose))) => NextOutcome {
                status: Flow::Ok,
                pose: Some(pose),
                ..Default::default()
            },
            Ok(Some(None)) => {
                let status = if mascot.variable_i(var::BORN_COUNT) > mascot.born_count as i32 {
                    Flow::Clone
                } else {
                    Flow::Next
                };
                NextOutcome {
                    status,
                    ..Default::default()
                }
            }
            Ok(None) => NextOutcome {
                status: Flow::Ok,
                ..Default::default()
            },
            Err(()) => NextOutcome {
                status: Flow::Error,
                ..Default::default()
            },
        }
    }

    fn next_dragging(&self, mascot: &mut Mascot, action: &Action, tick: u32) -> NextOutcome {
        let animation = match self.select_animation(mascot, action) {
            Ok(Some(index)) => index,
            Ok(None) => {
                return NextOutcome {
                    status: Flow::Next,
                    ..Default::default()
                }
            }
            Err(()) => {
                return NextOutcome {
                    status: Flow::Error,
                    ..Default::default()
                }
            }
        };
        if mascot.current_animation != Some(animation) {
            mascot.frame_index = 0;
            mascot.next_frame_tick = tick;
            return NextOutcome {
                status: Flow::Reenter,
                animation: Some(animation),
                ..Default::default()
            };
        }
        let pose = match self.step_frame(mascot, tick, true) {
            Ok(Some(pose)) => pose,
            Ok(None) => None,
            Err(()) => {
                return NextOutcome {
                    status: Flow::Error,
                    ..Default::default()
                }
            }
        };
        if tick.saturating_sub(mascot.action_tick) >= 250 && random_f32() > 0.1 {
            return NextOutcome {
                status: Flow::Next,
                ..Default::default()
            };
        }
        NextOutcome {
            status: Flow::Ok,
            pose,
            ..Default::default()
        }
    }

    // ------------------------------------------------------------------
    // Tick de cada tipo de acción
    // ------------------------------------------------------------------

    fn tick(&self, mascot: &mut Mascot) -> Flow {
        let Some(reference) = mascot.current_action.clone() else {
            return Flow::Ok;
        };
        let proto = mascot.prototype.clone();
        let Some(action) = proto.actions.get(reference.action) else {
            return Flow::Error;
        };
        match (action.kind, action.embedded) {
            (ActionType::Animate, _) => {
                if self.out_of_bounds(mascot) {
                    return Flow::Reenter;
                }
                self.apply_velocity(mascot);
                Flow::Ok
            }
            (_, EmbeddedAction::Fall) => self.fall_tick(mascot, false),
            (_, EmbeddedAction::FallWithIe) => self.fall_tick(mascot, true),
            (ActionType::Move, _) => self.move_tick(mascot, false, false),
            (_, EmbeddedAction::WalkWithIe) => self.move_tick(mascot, false, true),
            (_, EmbeddedAction::ThrowIe) => self.ie_throw_tick(mascot),
            (_, EmbeddedAction::Jump) => self.jump_tick(mascot),
            (_, EmbeddedAction::Drag) | (_, EmbeddedAction::DragResist) => self.drag_tick(mascot),
            (_, EmbeddedAction::Clone) => {
                if self.out_of_bounds(mascot) {
                    Flow::Reenter
                } else {
                    Flow::Ok
                }
            }
            (_, EmbeddedAction::ScanMove) => {
                if self.out_of_bounds(mascot) {
                    return Flow::Reenter;
                }
                self.move_tick(mascot, true, false)
            }
            (_, EmbeddedAction::ScanJump) => self.jump_tick(mascot),
            (
                _,
                EmbeddedAction::Transform
                | EmbeddedAction::Dispose
                | EmbeddedAction::Interact
                | EmbeddedAction::Thrown,
            ) => Flow::Ok,
            _ => Flow::Ok,
        }
    }

    fn apply_velocity(&self, mascot: &mut Mascot) {
        let vx = mascot.variable_f(var::VELOCITY_X);
        let vy = mascot.variable_f(var::VELOCITY_Y);
        if vx == 0.0 && vy == 0.0 {
            return;
        }
        let mut x = mascot.x();
        let mut y = mascot.y();
        if vx != 0.0 {
            if mascot.looking_right() {
                x = x.wrapping_sub(vx as i32);
            } else {
                x = x.wrapping_add(vx as i32);
            }
        }
        if vy != 0.0 {
            y = y.wrapping_sub(vy as i32);
        }
        self.move_to(mascot, x, y, 0);
    }

    fn move_tick(&self, mascot: &mut Mascot, scan: bool, with_ie: bool) -> Flow {
        let tx = mascot.variable_i(var::TARGET_X);
        if tx == -1 || tx == i32::MAX {
            return Flow::Ok;
        }
        let ty_raw = mascot.variable_i(var::TARGET_Y);
        let ty = if ty_raw == -1 || ty_raw == i32::MAX {
            mascot.y()
        } else {
            self.to_mascot_y(ty_raw)
        };
        let mut x = mascot.x();
        let mut y = mascot.y();
        let vx = mascot.variable_f(var::VELOCITY_X);
        let vy = mascot.variable_f(var::VELOCITY_Y);

        let looking_right = if scan {
            if x < tx {
                true
            } else if x > tx {
                false
            } else {
                mascot.looking_right()
            }
        } else if x < tx {
            true
        } else if x > tx {
            false
        } else {
            mascot.looking_right()
        };
        if scan {
            if looking_right {
                x = if x.wrapping_sub(vx as i32) > tx {
                    tx
                } else {
                    x.wrapping_sub(vx as i32)
                };
            } else {
                x = if x.wrapping_add(vx as i32) < tx {
                    tx
                } else {
                    x.wrapping_add(vx as i32)
                };
            }
        } else if vx.abs() >= (x - tx).abs() as f32 {
            x = tx;
        } else if looking_right {
            x = x.wrapping_sub(vx as i32);
        } else {
            x = x.wrapping_add(vx as i32);
        }

        if ty_raw != -1 && ty_raw != i32::MAX {
            let down = y > ty;
            if scan {
                if down {
                    y = if y.wrapping_sub(vy as i32) <= ty {
                        ty
                    } else {
                        y.wrapping_sub(vy as i32)
                    };
                } else {
                    y = if y.wrapping_add(vy as i32) >= ty {
                        ty
                    } else {
                        y.wrapping_add(vy as i32)
                    };
                }
            } else if vy.abs() >= (y - ty).abs() as f32 {
                y = ty;
            } else {
                y = y.wrapping_sub(vy as i32);
            }
        }
        if mascot.looking_right() != looking_right {
            mascot.set_looking_right(looking_right);
        }
        let (_, _, clamped) = self.move_to(mascot, x, y, 0);
        if clamped && !scan {
            mascot.set_variable_i(var::TARGET_X, -1);
            mascot.set_variable_i(var::TARGET_Y, -1);
            return Flow::Reenter;
        }
        if with_ie {
            if !self.ie_available() {
                return self.ie_or_fall(mascot);
            }
            let Some((ix, iy)) = self.ie_target(mascot, mascot.looking_right()) else {
                return self.ie_or_fall(mascot);
            };
            if !self.request_ie_move(ix, iy) {
                return self.ie_or_fall(mascot);
            }
        }
        Flow::Ok
    }

    fn fall_tick(&self, mascot: &mut Mascot, with_ie: bool) -> Flow {
        if self.out_of_bounds(mascot) {
            return Flow::Reenter;
        }
        let mut vx = mascot.variable_f(var::VELOCITY_X);
        let mut vy = mascot.variable_f(var::VELOCITY_Y);
        let drag_x = mascot.variable_f(var::AIR_DRAG_X);
        let drag_y = mascot.variable_f(var::AIR_DRAG_Y);
        let gravity = mascot.variable_f(var::GRAVITY);
        let mut mod_x = mascot.variable_f(var::MOD_X);
        let mut mod_y = mascot.variable_f(var::MOD_Y);
        if vx != 0.0 {
            mascot.set_looking_right(vx > 0.0);
        }
        vx -= vx * drag_x;
        vy = vy - vy * drag_y + gravity;
        mascot.set_variable_f(var::VELOCITY_X, vx);
        mascot.set_variable_f(var::VELOCITY_Y, vy);
        let ix = vx as i32;
        let iy = vy as i32;
        mod_x += ix as f32 % 1.0;
        mod_y += iy as f32 % 1.0;
        mascot.set_variable_f(var::MOD_X, mod_x % 1.0);
        mascot.set_variable_f(var::MOD_Y, mod_y % 1.0);
        let x = mascot.x().wrapping_add(ix).wrapping_add(mod_x as i32);
        let y = mascot.y().wrapping_sub(iy).wrapping_add(mod_y as i32);
        let (_, _, clamped) = self.move_to(mascot, x, y, 0);
        if clamped {
            if mascot.x() == 0 && mascot.y() == 0 {
                mascot.set_x(1);
            } else if mascot.y() == -1 && mascot.x() == self.ctx.screen.width {
                mascot.set_x(self.ctx.screen.width - 1);
            }
            return Flow::Ok;
        }
        mascot.action_duration = self.ctx.tick.wrapping_add(5);
        if with_ie {
            if !self.ie_available() {
                return self.ie_or_fall(mascot);
            }
            let Some((ix, iy)) = self.ie_target(mascot, mascot.looking_right()) else {
                return self.ie_or_fall(mascot);
            };
            if !self.request_ie_move(ix, iy) {
                return self.ie_or_fall(mascot);
            }
        }
        Flow::Ok
    }

    fn ie_throw_tick(&self, mascot: &mut Mascot) -> Flow {
        if self.out_of_bounds(mascot) {
            return Flow::Reenter;
        }
        let vx = mascot.variable_f(var::VELOCITY_X);
        let vy = mascot.variable_f(var::VELOCITY_Y);
        if vx != 0.0 || vy != 0.0 {
            let x = mascot.x().wrapping_add(if mascot.looking_right() {
                vx as i32
            } else {
                -(vx as i32)
            });
            let y = mascot.y().wrapping_sub(vy as i32);
            self.move_to(mascot, x, y, 0);
        }
        if !self.ie_available() {
            return self.ie_or_fall(mascot);
        }
        let start_x = (mascot.action_data & 0xffff_ffff) as i32;
        let start_y = ((mascot.action_data >> 32) & 0xffff_ffff) as i32;
        let time = self.ctx.tick.wrapping_sub(mascot.action_tick);
        let dx = mascot.variable_f(var::INITIAL_VX) as i32;
        let dy = mascot.variable_f(var::INITIAL_VY) as i32
            + (time as f32 * mascot.variable_f(var::GRAVITY)) as i32;
        let (x, y) = if mascot.looking_right() {
            (start_x.wrapping_add(dx), start_y.wrapping_add(dy))
        } else {
            (start_x.wrapping_sub(dx), start_y.wrapping_add(dy))
        };
        let global_x = self.ctx.screen.x.saturating_add(x);
        let global_y = self.ctx.screen.y.saturating_add(y);
        if !self.request_ie_move(global_x, global_y) {
            return self.ie_or_fall(mascot);
        }
        Flow::Ok
    }

    fn jump_tick(&self, mascot: &mut Mascot) -> Flow {
        let x = mascot.x();
        let y = mascot.y();
        let tx = mascot.variable_i(var::TARGET_X);
        let ty = mascot.variable_i(var::TARGET_Y);
        let param = mascot.variable_f(var::VELOCITY_PARAM);
        let looking_right = x < tx;
        if mascot.looking_right() != looking_right {
            mascot.set_looking_right(looking_right);
        }
        let dx = (tx - x) as f32;
        let dy = (ty - y) as f32 + dx.abs();
        let distance = (dx * dx + dy * dy).sqrt();
        if distance <= param || distance == 0.0 {
            self.move_to(mascot, tx, ty, 0);
            return Flow::Reenter;
        }
        let vx = (dx / distance) * param;
        let vy = (dy / distance) * param;
        self.move_to(
            mascot,
            x.wrapping_add(vx as i32),
            y.wrapping_add(vy as i32),
            0,
        );
        Flow::Ok
    }

    fn drag_tick(&self, mascot: &mut Mascot) -> Flow {
        let previous_x = (mascot.action_data & 0xffff_ffff) as i32;
        let previous_y = ((mascot.action_data >> 32) & 0xffff_ffff) as i32;
        mascot.action_data =
            (mascot.x() as i64 & 0xffff_ffff) | ((mascot.y() as i64 & 0xffff_ffff) << 32);
        if mascot.x().wrapping_sub(previous_x).abs() >= 5
            || mascot.y().wrapping_sub(previous_y).abs() >= 5
        {
            mascot.action_tick = self.ctx.tick;
        }
        mascot.set_looking_right(false);
        let foot_x = mascot.variable_f(var::FOOT_X);
        let foot_dx = mascot.variable_f(var::FOOT_DX);
        let new_x = mascot.x() as f32;
        let new_dx = (foot_dx + (new_x - foot_x) * 0.1) * 0.8;
        mascot.set_variable_f(var::FOOT_DX, new_dx);
        mascot.set_variable_f(var::FOOT_X, foot_x + new_dx);
        Flow::Ok
    }
}

/// Índice de un símbolo global en la tabla del C (`globals_n_funcs`).
fn global_table_index(name: &str) -> usize {
    match name.to_ascii_lowercase().as_str() {
        "math.e" => 0,
        "math.ln10" => 1,
        "math.ln2" => 2,
        "math.log2e" => 3,
        "math.log10e" => 4,
        "math.pi" => 5,
        "math.sqrt1_2" => 6,
        "math.sqrt2" => 7,
        "mascot.anchor" => 40,
        "mascot.anchor.x" => 41,
        "mascot.anchor.y" => 42,
        "mascot.environment.cursor.x" => 43,
        "mascot.environment.cursor.y" => 44,
        "mascot.environment.cursor.dx" => 45,
        "mascot.environment.cursor.dy" => 46,
        "mascot.environment.screen.width" => 47,
        "mascot.environment.screen.height" => 48,
        "mascot.environment.workarea.width" => 49,
        "mascot.environment.workarea.height" => 50,
        "mascot.environment.workarea.left" => 51,
        "mascot.environment.workarea.top" => 52,
        "mascot.environment.workarea.right" => 53,
        "mascot.environment.workarea.bottom" => 54,
        "mascot.environment.activeie.right" => 64,
        "mascot.environment.activeie.left" => 65,
        "mascot.environment.activeie.top" => 66,
        "mascot.environment.activeie.bottom" => 67,
        "mascot.environment.activeie.width" => 68,
        "mascot.environment.activeie.height" => 69,
        "mascot.environment.activeie.visible" => 70,
        "mascot.count" => 76,
        "mascot.totalcount" | "mascot.counttotal" => 77,
        "target.anchor" => 78,
        "target.anchor.x" => 79,
        "target.anchor.y" => 80,
        "fallback" => 81,
        _ => 0,
    }
}

/// Resuelve los comportamientos especiales por su nombre canónico del C
/// (`Fall`, `Dragged`, `Thrown`). El original usa `strcmp` exacto en
/// `mascot_config_parser.c`; se admite también la comparación sin distinción de
/// mayúsculas para prototipos que escriban el nombre de otra forma.
fn special_behavior(proto: &Prototype, canonical: &str) -> Option<usize> {
    proto.behavior(canonical).or_else(|| {
        proto
            .behavior_by_name
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(canonical))
            .map(|(_, index)| *index)
    })
}

fn fall_behavior(proto: &Prototype) -> Option<usize> {
    special_behavior(proto, "Fall").or_else(|| {
        proto
            .root_behavior_list
            .first()
            .map(|reference| reference.behavior)
    })
}

// ----------------------------------------------------------------------
// Gestión de acciones y comportamientos
// ----------------------------------------------------------------------

fn clean_action(mascot: &mut Mascot) {
    let Some(reference) = mascot.current_action.clone() else {
        return;
    };
    let Some(action) = mascot.prototype.actions.get(reference.action) else {
        return;
    };
    match (action.kind, action.embedded) {
        (ActionType::Sequence | ActionType::Select, _) => {
            set_sequence_pos(mascot.id, 0);
            mascot.animation_index = 0;
            mascot.action_duration = 0;
        }
        (_, EmbeddedAction::Fall | EmbeddedAction::FallWithIe) => {
            for id in [
                var::VELOCITY_X,
                var::VELOCITY_Y,
                var::MOD_X,
                var::MOD_Y,
                var::AIR_DRAG_X,
                var::AIR_DRAG_Y,
                var::GRAVITY,
            ] {
                mascot.set_variable_f(id, 0.0);
            }
            mascot.current_affordance = None;
        }
        (ActionType::Move, _) | (_, EmbeddedAction::ScanMove) | (_, EmbeddedAction::WalkWithIe) => {
            for id in [var::TARGET_X, var::TARGET_Y] {
                mascot.set_variable_i(id, 0);
            }
            mascot.set_variable_f(var::VELOCITY_X, 0.0);
            mascot.set_variable_f(var::VELOCITY_Y, 0.0);
            mascot.target_mascot = None;
            mascot.current_affordance = None;
        }
        (_, EmbeddedAction::Jump | EmbeddedAction::ScanJump) => {
            mascot.set_variable_f(var::VELOCITY_PARAM, 0.0);
            mascot.set_variable_i(var::TARGET_X, 0);
            mascot.set_variable_i(var::TARGET_Y, 0);
            mascot.target_mascot = None;
            mascot.current_affordance = None;
        }
        (_, EmbeddedAction::Drag | EmbeddedAction::DragResist) => {
            mascot.action_data = 0;
        }
        (_, EmbeddedAction::ThrowIe) => {
            for id in [
                var::VELOCITY_X,
                var::VELOCITY_Y,
                var::INITIAL_VX,
                var::INITIAL_VY,
                var::GRAVITY,
            ] {
                mascot.set_variable_f(id, 0.0);
            }
            mascot.action_data = 0;
            mascot.current_affordance = None;
        }
        _ => {
            mascot.animation_index = 0;
            mascot.frame_index = 0;
            mascot.next_frame_tick = 0;
            mascot.current_affordance = None;
        }
    }
}

fn set_behavior_index_inner(mascot: &mut Mascot, index: usize, ctx: Option<&TickContext<'_>>) {
    clean_action(mascot);
    mascot.current_behavior = Some(index);
    mascot.current_action = None;
    mascot.current_animation = None;
    mascot.animation_index = 0;
    mascot.frame_index = 0;
    mascot.current_pose = None;
    mascot.action_stack.clear();
    mascot.action_duration = 0;
    mascot.action_tick = 0;
    mascot.force_pop_next_action = false;
    mascot.state = MascotState::None;
    mascot.current_affordance = None;
    HOTSPOTS.with(|hotspots| {
        hotspots.borrow_mut().remove(&mascot.id);
    });
    SEQUENCE_POS.with(|positions| {
        positions.borrow_mut().remove(&mascot.id);
    });
    SEQUENCE_INDEX.with(|indexes| {
        indexes.borrow_mut().remove(&mascot.id);
    });
    // El pool se recalcula en cada selección; el contexto sólo se usa para
    // descartar comportamientos inválidos al cambiar de geometría.
    if let Some(ctx) = ctx {
        if mascot.x() > ctx.screen.x + ctx.screen.width || mascot.y() > ctx.screen.height {
            mascot.set_x(ctx.screen.x + ctx.screen.width / 2);
            mascot.set_y(ctx.screen.height / 2);
        }
    }
}

fn set_action_inner(
    mascot: &mut Mascot,
    reference: &ActionReference,
    push_stack: bool,
    ctx: &TickContext<'_>,
) -> Flow {
    if mascot.prototype.actions.get(reference.action).is_none() {
        return Flow::Error;
    }
    let engine = Engine::new(ctx);
    let old = mascot.current_action.clone();
    let saved_index = sequence_pos(mascot.id);
    clean_action(mascot);
    mascot.current_action = Some(reference.clone());
    if push_stack {
        if let Some(old) = old {
            if mascot.action_stack.len() >= 128 {
                return Flow::Next;
            }
            SEQUENCE_INDEX.with(|indexes| {
                indexes
                    .borrow_mut()
                    .entry(mascot.id)
                    .or_default()
                    .push(saved_index);
            });
            mascot.action_stack.push(old);
        }
    }
    if engine.border(mascot) == (border::LEFT | border::RIGHT) {
        // `mascot_get_wall_direction` del C devuelve 0 (izquierda) en el muro
        // izquierdo y 1 (derecha) en el derecho; `set_action` copia ese valor
        // directamente en `LookingRight`. Invertirlo aquí hacía que la mascota
        // se viera reflejada justo al subir por una pared.
        mascot.set_looking_right(mascot.x() >= ctx.screen.x + ctx.screen.width);
    }
    let result = engine.init(mascot, reference);
    if result == Flow::Reenter {
        Flow::Ok
    } else {
        result
    }
}

fn pop_action(mascot: &mut Mascot, ctx: &TickContext<'_>) -> Option<Flow> {
    let reference = mascot.action_stack.pop()?;
    let saved_index = SEQUENCE_INDEX.with(|indexes| {
        indexes
            .borrow_mut()
            .get_mut(&mascot.id)
            .and_then(|stack| stack.pop())
    });
    let result = set_action_inner(mascot, &reference, false, ctx);
    if let Some(index) = saved_index {
        set_sequence_pos(mascot.id, index);
    }
    Some(match result {
        Flow::Error | Flow::Transform | Flow::Dispose | Flow::Clone | Flow::CloneAndNext => {
            Flow::Next
        }
        other => other,
    })
}

/// Initializes the next behavior from the pool according to its frequency.
pub fn choose_behavior(mascot: &mut Mascot, ctx: &TickContext) {
    let Some(active) = HOTSPOTS.with(|hotspots| hotspots.borrow().get(&mascot.id).copied()) else {
        // El arrastre y los hotspots tienen prioridad sobre el pool normal.
        if mascot.dragged {
            if let Some(index) = special_behavior(&mascot.prototype, "Dragged") {
                set_behavior_index_inner(mascot, index, Some(ctx));
                return;
            }
        }
        if let Some(index) = fall_behavior(&mascot.prototype) {
            if mascot.current_behavior.is_none() && mascot.state == MascotState::None {
                set_behavior_index_inner(mascot, index, Some(ctx));
                if ctx.others.is_empty() {
                    return;
                }
            }
        }
        build_and_choose(mascot, ctx);
        return;
    };
    set_behavior_index_inner(mascot, active, Some(ctx));
}

fn visit_behavior(
    engine: &Engine<'_>,
    mascot: &Mascot,
    proto: &Prototype,
    reference: &BehaviorReference,
    pool: &mut Vec<(usize, u64)>,
) {
    let Some(behavior) = proto.behaviors.get(reference.behavior) else {
        return;
    };
    if behavior.is_condition {
        if behavior.condition.is_some()
            && engine.condition(mascot, behavior.condition, false) != Flow::Ok
        {
            return;
        }
        for reference in &behavior.next_behavior_list {
            visit_behavior(engine, mascot, proto, reference, pool);
        }
        return;
    }
    // `mascot_build_behavior_pool` descarta frecuencias cero siempre, tanto
    // en la lista raíz como en las listas anidadas.
    if reference.frequency == 0 {
        return;
    }
    if let Some(action_index) = behavior.action {
        if let Some(action) = proto.actions.get(action_index) {
            if !engine.border_matches(mascot, action.border_type) {
                return;
            }
        }
    }
    if behavior.condition.is_some()
        && engine.condition(mascot, behavior.condition, false) != Flow::Ok
    {
        return;
    }
    if pool.len() >= 128 {
        return;
    }
    pool.push((reference.behavior, reference.frequency));
}

fn build_and_choose(mascot: &mut Mascot, ctx: &TickContext) {
    let engine = Engine::new(ctx);
    let proto = mascot.prototype.clone();
    let mut pool: Vec<(usize, u64)> = Vec::new();

    for reference in &proto.root_behavior_list {
        visit_behavior(&engine, mascot, &proto, reference, &mut pool);
    }
    if let Some(current) = mascot.current_behavior {
        let add = proto
            .behaviors
            .get(current)
            .map(|b| b.add_behaviors)
            .unwrap_or(false);
        let list = proto
            .behaviors
            .get(current)
            .map(|b| b.next_behavior_list.clone());
        if let Some(list) = list {
            // Con `add_behaviors == false` el C reconstruye el pool desde la
            // lista del comportamiento actual; con `true` lo amplía.
            if !add {
                pool.clear();
            }
            for reference in list {
                visit_behavior(&engine, mascot, &proto, &reference, &mut pool);
            }
        }
    }
    if pool.is_empty() {
        for reference in &proto.root_behavior_list {
            visit_behavior(&engine, mascot, &proto, reference, &mut pool);
        }
    }
    let total: u64 = pool.iter().map(|(_, frequency)| *frequency).sum();
    if total == 0 {
        return;
    }
    // `drand48() * total_frequency` es continuo: truncar a entero daría una
    // distribución errónea en los límites (1:3 se convertiría en 1:1).
    let mut choice = random_f64() * total as f64;
    for (index, frequency) in pool {
        choice -= frequency as f64;
        if choice <= 0.0 {
            set_behavior_index_inner(mascot, index, Some(ctx));
            return;
        }
    }
}

fn random_f64() -> f64 {
    (random_u64() >> 11) as f64 / (1u64 << 53) as f64
}

/// Sets the current behavior by name (no-op when unknown).
pub fn set_behavior(mascot: &mut Mascot, name: &str) {
    if let Some(index) = mascot.prototype.behavior(name) {
        set_behavior_index_inner(mascot, index, None);
    }
}

/// Advances the mascot one simulation tick.
pub fn tick_mascot(mascot: &mut Mascot, ctx: &TickContext) -> TickResult {
    let engine = Engine::new(ctx);

    if mascot.current_behavior.is_none() {
        choose_behavior(mascot, ctx);
    }
    if mascot.current_behavior.is_none() {
        return TickResult::Error;
    }

    // Como en `mascot_tick`, un tick puede reentrar varias veces hasta que la
    // acción devuelve `Ok` (o se agota el límite de iteraciones).
    for _ in 0..16 {
        if mascot.current_action.is_none() {
            let action = mascot
                .current_behavior
                .and_then(|index| mascot.prototype.behaviors.get(index))
                .and_then(|behavior| behavior.action);
            let Some(action) = action else {
                choose_behavior(mascot, ctx);
                continue;
            };
            let reference = ActionReference {
                action,
                ..Default::default()
            };
            if set_action_inner(mascot, &reference, false, ctx) == Flow::Error {
                return TickResult::Error;
            }
        }

        let outcome = engine.next(mascot);
        if let Some(reference) = outcome.action {
            let nested = mascot
                .current_action
                .as_ref()
                .and_then(|current| mascot.prototype.actions.get(current.action))
                .map(|action| action.kind == ActionType::Sequence)
                .unwrap_or(false);
            if set_action_inner(mascot, &reference, nested, ctx) == Flow::Error {
                return TickResult::Error;
            }
        }
        if let Some(animation) = outcome.animation {
            if mascot.current_animation != Some(animation) {
                mascot.current_animation = Some(animation);
                mascot.animation_index = 0;
                mascot.frame_index = 0;
            }
        }
        if let Some(pose) = outcome.pose {
            engine.attach_pose(mascot, pose, ctx.tick);
        }

        let status = if outcome.status == Flow::Ok {
            engine.tick(mascot)
        } else {
            outcome.status
        };
        match status {
            Flow::Ok => return TickResult::Ok,
            Flow::Reenter => {}
            Flow::Next => {
                match pop_action(mascot, ctx) {
                    Some(Flow::Ok) | Some(Flow::Reenter) => {
                        // La acción restaurada ya está lista; el siguiente
                        // ciclo ejecutará su `next`.
                    }
                    _ => {
                        clean_action(mascot);
                        mascot.current_action = None;
                        choose_behavior(mascot, ctx);
                    }
                }
            }
            Flow::Clone => {
                mascot.born_count = mascot.born_count.saturating_add(1);
                mascot.born_tick = ctx.tick as u16;
                return TickResult::Clone;
            }
            Flow::CloneAndNext => {
                mascot.born_count = mascot.born_count.saturating_add(1);
                mascot.born_tick = ctx.tick as u16;
                choose_behavior(mascot, ctx);
            }
            Flow::Dispose => return TickResult::Dispose,
            Flow::Transform => {
                let target = mascot
                    .current_action
                    .as_ref()
                    .and_then(|current| mascot.prototype.actions.get(current.action))
                    .and_then(|action| action.transform_target.clone())
                    .unwrap_or_default();
                return TickResult::Transform(target);
            }
            Flow::Error => return TickResult::Error,
            Flow::Escape => {
                mascot.dragged = false;
                if let Some(index) = fall_behavior(&mascot.prototype) {
                    set_behavior_index_inner(mascot, index, None);
                }
                return TickResult::Escape;
            }
        }
    }
    TickResult::Reenter
}

/// Starts dragging if allowed and the prototype defines a drag behavior.
pub fn drag_start(mascot: &mut Mascot, x: i32, y: i32) -> bool {
    let Some(index) = special_behavior(&mascot.prototype, "Dragged") else {
        return false;
    };
    if mascot.state == MascotState::Interact {
        return false;
    }
    mascot.dragged = true;
    mascot.pointer_x = x;
    mascot.pointer_y = y;
    mascot.action_tick = 0;
    set_behavior_index_inner(mascot, index, None);
    true
}

/// Ends a drag; with `throw` the thrown behavior is selected, otherwise fall.
///
/// `dx`/`dy` son el desplazamiento del puntero desde el punto de agarre; el C
/// los conserva en `cursor.dx`/`cursor.dy` para que `Thrown` los use como
/// velocidad inicial.
pub fn drag_end(mascot: &mut Mascot, throw: bool, dx: i32, dy: i32) -> bool {
    if !mascot.dragged {
        return false;
    }
    mascot.dragged = false;
    mascot.cursor_dx = dx;
    mascot.cursor_dy = dy;
    mascot.pointer_x = 0;
    mascot.pointer_y = 0;
    let name = if throw { "Thrown" } else { "Fall" };
    if let Some(index) = special_behavior(&mascot.prototype, name) {
        set_behavior_index_inner(mascot, index, None);
    }
    true
}

/// Activates the hotspot under `(x, y)` and switches to its behavior.
pub fn hotspot_click(mascot: &mut Mascot, x: i32, y: i32, button: u8) -> bool {
    if button > 2 {
        return false;
    }
    let Some(animation_index) = mascot.current_animation else {
        return false;
    };
    let Some(animation) = mascot.prototype.animation(animation_index) else {
        return false;
    };
    let inside = |rect: &Rect| -> bool {
        match mascot
            .prototype
            .animation(animation_index)
            .and_then(|a| a.hotspots.iter().find(|h| h.rect == *rect))
            .map(|h| h.shape)
            .unwrap_or(HotspotShape::Rectangle)
        {
            HotspotShape::Rectangle => {
                x >= rect.x && x <= rect.x + rect.width && y >= rect.y && y <= rect.y + rect.height
            }
            HotspotShape::Ellipse => {
                let a = rect.width / 2;
                let b = rect.height / 2;
                if a == 0 || b == 0 {
                    return false;
                }
                let h = rect.x + a;
                let k = rect.y + b;
                ((x - h) * (x - h)) / (a * a) + ((y - k) * (y - k)) / (b * b) <= 1
            }
        }
    };
    let Some(hotspot) = animation.hotspots.iter().find(|hotspot| {
        inside(&hotspot.rect)
            && hotspot
                .behavior
                .as_deref()
                .and_then(|name| mascot.prototype.behavior(name))
                .is_some()
    }) else {
        return false;
    };
    let Some(name) = hotspot.behavior.as_deref() else {
        return false;
    };
    let Some(index) = mascot.prototype.behavior(name) else {
        return false;
    };
    HOTSPOTS.with(|hotspots| {
        hotspots.borrow_mut().insert(mascot.id, index);
    });
    set_behavior_index_inner(mascot, index, None);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wl_mascot::model::{Action, Behavior, BehaviorReference, LocalVariable, Prototype};

    /// Codifica `10.0f32` como en `scripts.json`: STORE0..STORE3, PUSH, RET.
    fn ten_expression() -> Expression {
        Expression {
            bytecode: vec![
                0x12, 0x00, 0x13, 0x00, 0x14, 0x20, 0x15, 0x41, 0x80, 0x00, 0x01, 0x00,
            ],
            ..Default::default()
        }
    }

    fn prototype() -> Arc<Prototype> {
        let mut proto = Prototype::new("test");
        proto.expressions.push(ten_expression());
        proto.actions.push(Action {
            name: "stay".into(),
            looped: false,
            kind: ActionType::Stay,
            embedded: EmbeddedAction::None,
            content: vec![ActionContent::Animation(0)],
            border_type: border::ANY,
            variables: Vec::new(),
            condition: None,
            target_behavior: None,
            select_behavior: None,
            born_behavior: None,
            affordance: None,
            transform_target: None,
            born_mascot: None,
            behavior: None,
            target_look: false,
        });
        proto.animations.push(wl_mascot::model::Animation {
            condition: None,
            frames: vec![wl_mascot::model::Pose {
                duration: 5,
                ..Default::default()
            }],
            hotspots: Vec::new(),
        });
        for (name, frequency) in [("a", 1u32), ("b", 3)] {
            let index = proto.behaviors.len();
            proto.behaviors.push(Behavior {
                name: name.into(),
                hidden: false,
                action: Some(0),
                condition: None,
                add_behaviors: false,
                next_behavior_list: Vec::new(),
                frequency,
                is_condition: false,
            });
            proto.behavior_by_name.insert(name.into(), index);
            proto.root_behavior_list.push(BehaviorReference {
                behavior: index,
                frequency: frequency as u64,
                condition: None,
            });
        }
        Arc::new(proto)
    }

    fn context<'a>(tick: u32, globals: &'a [f32], options: &'a Options) -> TickContext<'a> {
        TickContext {
            tick,
            screen: Rect::new(0, 0, 1920, 1080),
            globals,
            others: Vec::new(),
            options,
            pointer_x: 0,
            pointer_y: 0,
            active_ie: None,
            ie_workarea: None,
            ie_commands: None,
        }
    }

    #[test]
    fn duration_limit_uses_expression_and_tick() {
        let proto = prototype();
        let mascot = Mascot::new(
            proto.clone(),
            Some(0),
            100,
            100,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );
        let options = Options::default();
        let ctx = context(42, &[], &options);
        let engine = Engine::new(&ctx);
        let reference = ActionReference {
            action: 0,
            duration: Some(0),
            ..Default::default()
        };
        assert_eq!(engine.duration(&mascot, &reference), 52);
        assert_eq!(engine.duration(&mascot, &ActionReference::default()), 0);
    }

    #[test]
    fn behavior_selection_respects_frequency() {
        let proto = prototype();
        let mut mascot = Mascot::new(proto, Some(0), 100, 100, 0.0, 0.0, 0.0, 0.0, 0.0, true, 1);
        let options = Options::default();
        let ctx = context(0, &[], &options);
        let names = mascot
            .prototype
            .behaviors
            .iter()
            .map(|b| b.name.clone())
            .collect::<Vec<_>>();
        let mut selected = [0usize; 2];
        for _ in 0..500 {
            choose_behavior(&mut mascot, &ctx);
            let index = mascot.current_behavior.unwrap();
            let name = &mascot.prototype.behaviors[index].name;
            let slot = names
                .iter()
                .position(|candidate| candidate == name)
                .unwrap();
            selected[slot] += 1;
        }
        assert!(selected[0] > 0 && selected[1] > 0, "{selected:?}");
        assert!(selected[1] > selected[0] * 2, "{selected:?}");
    }

    fn stay_action(name: &str, animation: usize, border_type: i32) -> Action {
        Action {
            name: name.into(),
            looped: false,
            kind: ActionType::Stay,
            embedded: EmbeddedAction::None,
            content: vec![ActionContent::Animation(animation)],
            border_type,
            variables: Vec::new(),
            condition: None,
            target_behavior: None,
            select_behavior: None,
            born_behavior: None,
            affordance: None,
            transform_target: None,
            born_mascot: None,
            behavior: None,
            target_look: false,
        }
    }

    fn add_root_behavior(proto: &mut Prototype, name: &str, action: usize) {
        let index = proto.behaviors.len();
        proto.behaviors.push(Behavior {
            name: name.into(),
            hidden: false,
            action: Some(action),
            condition: None,
            add_behaviors: false,
            next_behavior_list: Vec::new(),
            frequency: 1,
            is_condition: false,
        });
        proto.behavior_by_name.insert(name.into(), index);
        proto.root_behavior_list.push(BehaviorReference {
            behavior: index,
            frequency: 1,
            condition: None,
        });
    }

    fn add_animation(proto: &mut Prototype) {
        proto.animations.push(wl_mascot::model::Animation {
            condition: None,
            frames: vec![wl_mascot::model::Pose {
                duration: 1,
                ..Default::default()
            }],
            hotspots: Vec::new(),
        });
    }

    #[test]
    fn sequence_runs_subactions_in_order() {
        let mut proto = Prototype::new("seq");
        proto.actions.push(Action {
            name: "seq".into(),
            looped: false,
            kind: ActionType::Sequence,
            embedded: EmbeddedAction::None,
            content: vec![ActionContent::Action(1), ActionContent::Action(2)],
            border_type: border::ANY,
            variables: Vec::new(),
            condition: None,
            target_behavior: None,
            select_behavior: None,
            born_behavior: None,
            affordance: None,
            transform_target: None,
            born_mascot: None,
            behavior: None,
            target_look: false,
        });
        proto.actions.push(stay_action("first", 0, border::ANY));
        proto.actions.push(stay_action("second", 1, border::ANY));
        add_animation(&mut proto);
        add_animation(&mut proto);
        add_root_behavior(&mut proto, "root", 0);

        let mut mascot = Mascot::new(
            Arc::new(proto),
            Some(0),
            100,
            100,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );
        let options = Options::default();
        assert_eq!(
            tick_mascot(&mut mascot, &context(0, &[], &options)),
            TickResult::Ok
        );
        assert_eq!(mascot.current_action.as_ref().map(|r| r.action), Some(1));
        assert_eq!(
            tick_mascot(&mut mascot, &context(1, &[], &options)),
            TickResult::Ok
        );
        assert_eq!(mascot.current_action.as_ref().map(|r| r.action), Some(2));
    }

    #[test]
    fn select_skips_subactions_with_invalid_border() {
        let mut proto = Prototype::new("select");
        proto.actions.push(Action {
            name: "select".into(),
            looped: false,
            kind: ActionType::Select,
            embedded: EmbeddedAction::None,
            content: vec![ActionContent::Action(1), ActionContent::Action(2)],
            border_type: border::ANY,
            variables: Vec::new(),
            condition: None,
            target_behavior: None,
            select_behavior: None,
            born_behavior: None,
            affordance: None,
            transform_target: None,
            born_mascot: None,
            behavior: None,
            target_look: false,
        });
        proto.actions.push(stay_action("floor", 0, border::FLOOR));
        proto.actions.push(stay_action("any", 1, border::ANY));
        add_animation(&mut proto);
        add_animation(&mut proto);
        add_root_behavior(&mut proto, "root", 0);

        let mut mascot = Mascot::new(
            Arc::new(proto),
            Some(0),
            100,
            100,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );
        let options = Options::default();
        assert_eq!(
            tick_mascot(&mut mascot, &context(0, &[], &options)),
            TickResult::Ok
        );
        assert_eq!(mascot.current_action.as_ref().map(|r| r.action), Some(2));
    }

    #[test]
    fn move_to_clamps_floor_in_mascot_coordinates() {
        let options = Options::default();
        let ctx = context(0, &[], &options);
        let engine = Engine::new(&ctx);
        let mut mascot = Mascot::new(
            prototype(),
            Some(0),
            100,
            10,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );
        // Y crece desde el suelo: un objetivo negativo está por debajo del
        // suelo. La colisión se resuelve en coordenadas de pantalla y el
        // resultado debe volver a Y >= 0, no dejar caer a la mascota fuera.
        let (x, y, clamped) = engine.move_to(&mut mascot, 100, -10, border::FLOOR);
        assert!(clamped);
        assert_eq!(x, 100);
        assert_eq!(y, 0);
        assert_eq!(mascot.y(), 0);
        assert_eq!(engine.border(&mascot) & border::FLOOR, border::FLOOR);
    }

    /// Las acciones con `border_type: "Floor"` (Stand/Walk/Bouncing) y el fin
    /// de `Fall` usan `Engine::border()`. Sin la IE el mascot "aterriza" un
    /// instante y vuelve a caer a través de la ventana.
    #[test]
    fn ie_top_counts_as_floor_and_ie_bottom_as_ceiling() {
        let options = Options::default();
        let ctx = ie_context(
            0,
            Rect::new(0, 0, 1920, 1080),
            Some(Rect::new(100, 400, 600, 300)),
            &options,
            None,
        );
        let engine = Engine::new(&ctx);
        let mut mascot = Mascot::new(
            prototype(),
            None,
            200,
            1080 - 400,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );

        assert_eq!(engine.border(&mascot), border::FLOOR);
        assert!(engine.ground_failure(&mut mascot) == Flow::Next);

        mascot.set_y(1080 - 700);
        assert_eq!(engine.border(&mascot), border::CEILING);

        mascot.set_x(100);
        mascot.set_y(1080 - 500);
        assert_eq!(engine.border(&mascot), border::LEFT | border::RIGHT);
    }

    /// Un clamp previo deja al mascot exactamente sobre `ie.y`. Como los
    /// bordes de `wl_physics` son inclusivos, sin sostener ese borde el
    /// siguiente tick de gravedad atraviesa la ventana.
    #[test]
    fn fall_clamps_to_ie_top_and_does_not_fall_through() {
        let options = Options::default();
        let ctx = ie_context(
            0,
            Rect::new(0, 0, 1920, 1080),
            Some(Rect::new(100, 400, 600, 300)),
            &options,
            None,
        );
        let engine = Engine::new(&ctx);
        let mut mascot = Mascot::new(
            prototype(),
            None,
            200,
            1080 - 350,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );

        let (_, y, clamped) = engine.move_to(&mut mascot, 200, 1080 - 450, 0);
        assert!(clamped, "debe chocar con el borde superior de la IE");
        assert_eq!(y, 1080 - 400);
        assert_eq!(engine.border(&mascot), border::FLOOR);

        // Segundo tick: ya sobre el borde, el objetivo sigue bajando.
        let (_, y, clamped) = engine.move_to(&mut mascot, 200, 1080 - 500, 0);
        assert!(clamped, "no debe atravesar la IE desde el borde");
        assert_eq!(y, 1080 - 400);
        assert_eq!(engine.border(&mascot), border::FLOOR);
    }

    /// `Stand` es un `Stay` en bucle con `border_type: Floor`, como en los
    /// scripts originales. Se añade un `Fall` para poder observar la transición
    /// cuando la IE desaparece.
    fn stand_on_ie_prototype() -> Arc<Prototype> {
        let mut proto = Prototype::new("stand-ie");
        proto.expressions.push(ten_expression());
        let mut stand = stay_action("stand", 0, border::FLOOR);
        stand.looped = true;
        proto.actions.push(stand);
        proto.actions.push(Action {
            name: "fall".into(),
            looped: true,
            kind: ActionType::Embedded,
            embedded: EmbeddedAction::Fall,
            content: vec![ActionContent::Animation(1)],
            border_type: border::ANY,
            variables: Vec::new(),
            condition: None,
            target_behavior: None,
            select_behavior: None,
            born_behavior: None,
            affordance: None,
            transform_target: None,
            born_mascot: None,
            behavior: None,
            target_look: false,
        });
        add_animation(&mut proto);
        add_animation(&mut proto);
        add_root_behavior(&mut proto, "stand", 0);
        proto.behaviors.push(Behavior {
            name: "Fall".into(),
            hidden: false,
            action: Some(1),
            condition: None,
            add_behaviors: false,
            next_behavior_list: Vec::new(),
            frequency: 1,
            is_condition: false,
        });
        proto.behavior_by_name.insert("Fall".into(), 1);
        Arc::new(proto)
    }

    /// Regresión: al cerrar la ventana la mascota no puede seguir "parada"
    /// sobre el borde que ya no existe; debe pasar a `Fall` y perder altura.
    #[test]
    fn standing_on_window_falls_when_window_disappears() {
        let options = Options::default();
        let mut mascot = Mascot::new(
            stand_on_ie_prototype(),
            Some(0),
            200,
            1080 - 400,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );
        let with_ie = ie_context(
            0,
            Rect::new(0, 0, 1920, 1080),
            Some(Rect::new(100, 400, 600, 300)),
            &options,
            None,
        );
        assert_eq!(tick_mascot(&mut mascot, &with_ie), TickResult::Ok);
        assert_eq!(mascot.state, MascotState::Stay);
        assert_eq!(mascot.y(), 1080 - 400);

        let without_ie = ie_context(1, Rect::new(0, 0, 1920, 1080), None, &options, None);
        assert_eq!(tick_mascot(&mut mascot, &without_ie), TickResult::Ok);
        assert_eq!(mascot.state, MascotState::Fall);
        assert!(
            mascot.y() < 1080 - 400,
            "la mascota debe empezar a caer, no quedarse flotando"
        );
    }

    /// El suelo de la pantalla sigue siendo un soporte válido aunque no haya
    /// IE: la revalidación sólo actúa cuando desaparece el borde exigido.
    #[test]
    fn stay_on_screen_floor_does_not_fall_without_window() {
        let options = Options::default();
        let ctx = ie_context(0, Rect::new(0, 0, 1920, 1080), None, &options, None);
        let mut mascot = Mascot::new(
            stand_on_ie_prototype(),
            Some(0),
            200,
            0,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );
        assert_eq!(tick_mascot(&mut mascot, &ctx), TickResult::Ok);
        assert_eq!(mascot.state, MascotState::Stay);
        assert_eq!(mascot.y(), 0);
    }

    /// Con panel, el layer surface se ancla al área útil (y=40), no al origen
    /// lógico del output (y=0). La IE debe convertirse con ese origen.
    #[test]
    fn ie_uses_umbriel_workarea_origin() {
        let options = Options::default();
        let mut ctx = ie_context(
            0,
            Rect::new(0, 0, 1920, 993),
            Some(Rect::new(4, 455, 1912, 574)),
            &options,
            None,
        );
        ctx.ie_workarea = Some(Rect::new(0, 40, 1920, 993));
        let engine = Engine::new(&ctx);

        assert_eq!(engine.ie_origin(), (0, 40));
        assert_eq!(engine.local_ie(), Some(Rect::new(4, 415, 1912, 574)));
        assert_eq!(
            engine.ie_target(
                &Mascot::new(
                    prototype(),
                    None,
                    100,
                    993 - 415,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    true,
                    1,
                ),
                true
            ),
            Some((100, -119))
        );

        let mascot = Mascot::new(
            prototype(),
            None,
            100,
            993 - 415,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );
        assert_eq!(engine.border(&mascot), border::FLOOR);
    }

    #[test]
    fn tick_selects_animation_and_advances_frame() {
        let proto = prototype();
        let mut mascot = Mascot::new(proto, Some(0), 100, 100, 0.0, 0.0, 0.0, 0.0, 0.0, true, 1);
        let options = Options::default();
        assert_eq!(
            tick_mascot(&mut mascot, &context(0, &[], &options)),
            TickResult::Ok
        );
        assert_eq!(mascot.current_animation, Some(0));
        assert_eq!(mascot.current_pose, Some(0));
        assert_eq!(mascot.frame_index, 1);
        // El fotograma dura 5 ticks; el siguiente tick no avanza la pose.
        assert_eq!(
            tick_mascot(&mut mascot, &context(1, &[], &options)),
            TickResult::Ok
        );
        assert_eq!(mascot.current_pose, Some(0));
    }

    /// `mascot_get_wall_direction` del C devuelve 0 a la izquierda y 1 a la
    /// derecha. Invertir esto refleja el sprite justo al trepar por un muro.
    #[test]
    fn wall_action_faces_the_wall_like_c() {
        let proto = prototype();
        let options = Options::default();
        let ctx = context(0, &[], &options);
        let reference = ActionReference {
            action: 0,
            ..Default::default()
        };
        for (x, expected_right) in [(0, false), (ctx.screen.width, true)] {
            let mut mascot = Mascot::new(
                proto.clone(),
                Some(0),
                x,
                300,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                !expected_right,
                1,
            );
            let _ = set_action_inner(&mut mascot, &reference, false, &ctx);
            assert_eq!(mascot.looking_right(), expected_right, "x={x}");
        }
    }

    /// Los nombres canónicos del C son `Fall`, `Dragged` y `Thrown`. Buscarlos
    /// en minúsculas (como hacía el port) impide arrastrar y rompe la caída.
    #[test]
    fn special_behaviors_and_drag_use_canonical_names() {
        let mut proto = (*prototype()).clone();
        for name in ["Fall", "Dragged", "Thrown"] {
            let index = proto.behaviors.len();
            proto.behaviors.push(Behavior {
                name: name.into(),
                hidden: false,
                action: Some(0),
                condition: None,
                add_behaviors: false,
                next_behavior_list: Vec::new(),
                frequency: 0,
                is_condition: false,
            });
            proto.behavior_by_name.insert(name.into(), index);
        }
        let proto = Arc::new(proto);
        assert_eq!(fall_behavior(&proto), special_behavior(&proto, "Fall"));
        assert!(special_behavior(&proto, "Dragged").is_some());
        assert!(special_behavior(&proto, "Thrown").is_some());

        let mut mascot = Mascot::new(proto, Some(0), 100, 100, 0.0, 0.0, 0.0, 0.0, 0.0, true, 1);
        assert!(drag_start(&mut mascot, 50, 60));
        assert!(mascot.dragged);
        assert_eq!(mascot.pointer_x, 50);
        assert_eq!(mascot.pointer_y, 60);
        assert!(drag_end(&mut mascot, false, 0, 0));
        assert!(!mascot.dragged);
    }

    fn ison_program(functions: &[&str], bytecode: &[u8], with_local: bool) -> Expression {
        Expression {
            bytecode: bytecode.to_vec(),
            locals: if with_local {
                vec!["mascot.lookright".into()]
            } else {
                Vec::new()
            },
            globals: vec!["mascot.anchor".into()],
            functions: functions.iter().map(|name| (*name).into()).collect(),
            ..Default::default()
        }
    }

    /// Los símbolos `symtab_g` del formato `.wlshm` usan puntos; antes se
    /// comparaban sin normalizar y `cursor.dx`, `workarea.right`, etc. valían 0.
    #[test]
    fn dotted_environment_globals_are_resolved() {
        let mut proto = (*prototype()).clone();
        let base = proto.expressions.len();
        for name in [
            "mascot.environment.cursor.dx",
            "mascot.environment.workarea.right",
            "mascot.environment.screen.height",
        ] {
            proto.expressions.push(Expression {
                bytecode: vec![0x11, 0x00, 0x01, 0x00],
                globals: vec![name.into()],
                ..Default::default()
            });
        }
        let proto = Arc::new(proto);
        let options = Options::default();
        let ctx = context(0, &[], &options);
        let engine = Engine::new(&ctx);
        let mut mascot = Mascot::new(proto, Some(0), 100, 100, 0.0, 0.0, 0.0, 0.0, 0.0, true, 1);
        mascot.cursor_dx = -25;
        assert_eq!(engine.eval(&mascot, base), Ok(-25.0), "cursor.dx con signo");
        assert_eq!(engine.eval(&mascot, base + 1), Ok(1920.0));
        assert_eq!(engine.eval(&mascot, base + 2), Ok(1080.0));
    }

    /// Condiciones reales de Killua: `mascot.anchor` empuja dos valores y las
    /// funciones `.ison` deben consumir esa pareja; si no, `floor.ison` siempre
    /// da verdadero y nunca se elige pared/techo.
    #[test]
    fn killua_ison_conditions_use_the_anchor_pair() {
        let mut proto = (*prototype()).clone();
        let programs: [(&str, &[u8]); 8] = [
            (
                "mascot.environment.floor.ison",
                &[0x11, 0x00, 0x70, 0x00, 0x01, 0x00],
            ),
            (
                "mascot.environment.ceiling.ison",
                &[0x11, 0x00, 0x70, 0x00, 0x01, 0x00],
            ),
            (
                "mascot.environment.wall.ison",
                &[0x11, 0x00, 0x70, 0x00, 0x01, 0x00],
            ),
            (
                "mascot.environment.workarea.rightborder.ison",
                &[0x11, 0x00, 0x70, 0x00, 0x01, 0x00],
            ),
            (
                "mascot.environment.workarea.leftborder.ison",
                &[0x11, 0x00, 0x70, 0x00, 0x01, 0x00],
            ),
            (
                "mascot.environment.workarea.topborder.ison",
                &[0x11, 0x00, 0x70, 0x00, 0x01, 0x00],
            ),
            (
                "mascot.environment.workarea.bottomborder.ison",
                &[0x11, 0x00, 0x70, 0x00, 0x01, 0x00],
            ),
            (
                "mascot.environment.floor.ison",
                &[0x11, 0x00, 0x70, 0x00, 0x52, 0x00, 0x01, 0x00],
            ),
        ];
        for (function, bytecode) in programs {
            proto
                .expressions
                .push(ison_program(&[function], bytecode, false));
        }
        let proto = Arc::new(proto);
        let options = Options::default();
        let ctx = context(0, &[], &options);
        let engine = Engine::new(&ctx);
        let at = |x, y| {
            Mascot::new(
                proto.clone(),
                Some(0),
                x,
                y,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                true,
                1,
            )
        };

        assert_eq!(
            engine.eval(&at(100, 0), 1),
            Ok(1.0),
            "floor.ison en el suelo"
        );
        assert_eq!(
            engine.eval(&at(100, 300), 1),
            Ok(0.0),
            "floor.ison lejos del suelo"
        );
        assert_eq!(engine.eval(&at(100, ctx.screen.height), 2), Ok(1.0));
        assert_eq!(engine.eval(&at(ctx.screen.width, 300), 3), Ok(1.0));
        assert_eq!(engine.eval(&at(ctx.screen.width, 300), 4), Ok(1.0));
        assert_eq!(engine.eval(&at(0, 300), 5), Ok(1.0));
        assert_eq!(engine.eval(&at(100, ctx.screen.height), 6), Ok(1.0));
        assert_eq!(engine.eval(&at(100, 0), 7), Ok(1.0));
        // Condición 109: `!floor.ison`, usada por `FallFromWall`.
        assert_eq!(engine.eval(&at(ctx.screen.width, 300), 8), Ok(1.0));
        assert_eq!(engine.eval(&at(100, 0), 8), Ok(0.0));
    }

    /// Las condiciones 108 y 110 de Killua deben admitir `HoldOntoWall` y
    /// `HoldOntoCeiling` en el pool de comportamientos.
    #[test]
    fn wall_and_ceiling_behaviors_reach_the_pool() {
        let base = prototype();
        let mut proto = Prototype::new("grab-test");
        proto.actions.push(base.actions[0].clone());
        // Condición 108 (`lookright ? rightborder : leftborder` OR IE).
        proto.expressions.push(ison_program(
            &[
                "mascot.environment.workarea.rightborder.ison",
                "mascot.environment.activeie.leftborder.ison",
                "mascot.environment.workarea.leftborder.ison",
                "mascot.environment.activeie.rightborder.ison",
            ],
            &[
                0x10, 0x00, 0x60, 0x0c, 0x11, 0x00, 0x70, 0x00, 0x11, 0x00, 0x70, 0x01, 0x51, 0x00,
                0x62, 0x0a, 0x11, 0x00, 0x70, 0x02, 0x11, 0x00, 0x70, 0x03, 0x51, 0x00, 0x01, 0x00,
            ],
            true,
        ));
        // Condición 110 (`ceiling.ison` OR IE.bottomborder.ison).
        proto.expressions.push(Expression {
            bytecode: vec![
                0x11, 0x00, 0x70, 0x00, 0x11, 0x00, 0x70, 0x01, 0x51, 0x00, 0x01, 0x00,
            ],
            globals: vec!["mascot.anchor".into()],
            functions: vec![
                "mascot.environment.ceiling.ison".into(),
                "mascot.environment.activeie.bottomborder.ison".into(),
            ],
            ..Default::default()
        });
        for (name, condition, leaf) in [
            ("___WALL", Some(0usize), 2usize),
            ("___CEILING", Some(1), 3),
        ] {
            proto.behaviors.push(Behavior {
                name: name.into(),
                hidden: true,
                action: None,
                condition,
                add_behaviors: true,
                next_behavior_list: vec![BehaviorReference {
                    behavior: leaf,
                    frequency: 100,
                    condition: None,
                }],
                frequency: 0,
                is_condition: true,
            });
        }
        for name in ["GrabWall", "GrabCeiling"] {
            proto.behaviors.push(Behavior {
                name: name.into(),
                hidden: false,
                action: Some(0),
                condition: None,
                add_behaviors: false,
                next_behavior_list: Vec::new(),
                frequency: 100,
                is_condition: false,
            });
        }
        let roots = vec![
            BehaviorReference {
                behavior: 0,
                frequency: 0,
                condition: None,
            },
            BehaviorReference {
                behavior: 1,
                frequency: 0,
                condition: None,
            },
        ];
        let proto = Arc::new(proto);
        let options = Options::default();
        let ctx = context(0, &[], &options);
        let engine = Engine::new(&ctx);
        let mut pool = Vec::new();
        let wall = Mascot::new(
            proto.clone(),
            Some(0),
            ctx.screen.width,
            300,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );
        assert_eq!(engine.border(&wall), border::LEFT | border::RIGHT);
        assert_eq!(
            engine.eval(&wall, 0),
            Ok(1.0),
            "condición 108 en pared derecha"
        );
        for root in &roots {
            visit_behavior(&engine, &wall, &proto, root, &mut pool);
        }
        assert!(pool
            .iter()
            .any(|(index, _)| proto.behaviors[*index].name == "GrabWall"));

        let mut pool = Vec::new();
        let ceiling = Mascot::new(
            proto.clone(),
            Some(0),
            500,
            ctx.screen.height,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );
        for root in &roots {
            visit_behavior(&engine, &ceiling, &proto, root, &mut pool);
        }
        assert!(pool
            .iter()
            .any(|(index, _)| proto.behaviors[*index].name == "GrabCeiling"));
    }

    /// Empuja `(x, y)` como `mascot.anchor`, ejecuta la función `.ison` y
    /// devuelve el valor que quedó en la pila.
    fn ie_ison(x: i32, y: i32, mask: i32) -> bool {
        let bytecode = [];
        let globals = [];
        let mut vm = Vm::new(&bytecode, &[], &[], &globals, &[]);
        vm.push(x as f32).unwrap();
        vm.push(y as f32).unwrap();
        assert!(active_ie_ison_with_mask(&mut vm, mask));
        vm.push(0.0).unwrap();
        vm.anchor_pair().unwrap().0 != 0.0
    }

    #[test]
    fn activeie_ison_detects_window_borders() {
        EXPRESSION_ENV.with(|env| {
            *env.borrow_mut() = ExpressionEnv {
                border: 0,
                workarea: Rect::new(0, 0, 1920, 1080),
                active_ie: Some(Rect::new(100, 200, 800, 600)),
            };
        });

        // Esquina superior derecha de la ventana (x=900, y=200).
        assert!(ie_ison(
            900,
            200,
            border::FLOOR | border::LEFT | border::RIGHT
        ));
        assert!(ie_ison(
            900,
            200,
            border::FLOOR | border::LEFT | border::CEILING
        ));
        assert!(!ie_ison(
            900,
            200,
            border::CEILING | border::LEFT | border::RIGHT
        ));
        // Centro de la IE: ningún borde.
        assert!(!ie_ison(500, 500, 0));

        EXPRESSION_ENV.with(|env| *env.borrow_mut() = ExpressionEnv::default());
        assert!(!ie_ison(
            900,
            200,
            border::FLOOR | border::LEFT | border::RIGHT
        ));
    }

    fn ie_context<'a>(
        tick: u32,
        screen: Rect,
        active_ie: Option<Rect>,
        options: &'a Options,
        sender: Option<&'a std::sync::mpsc::Sender<IeCommand>>,
    ) -> TickContext<'a> {
        TickContext {
            tick,
            screen,
            globals: &[],
            others: Vec::new(),
            options,
            pointer_x: 0,
            pointer_y: 0,
            active_ie,
            ie_workarea: None,
            ie_commands: sender,
        }
    }

    #[test]
    fn ie_actions_send_global_window_coordinates() {
        let options = Options::default();
        let (sender, receiver) = std::sync::mpsc::channel();
        let ctx = ie_context(
            0,
            Rect::new(100, 50, 1920, 1080),
            Some(Rect::new(1100, 250, 800, 600)),
            &options,
            Some(&sender),
        );
        let engine = Engine::new(&ctx);
        let mut mascot = Mascot::new(
            prototype(),
            None,
            200,
            500,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );
        mascot.set_variable_i(var::IE_OFFSET_X, 10);
        mascot.set_variable_i(var::IE_OFFSET_Y, 20);

        assert_eq!(engine.ie_target(&mascot, true), Some((290, 50)));
        assert_eq!(engine.ie_target(&mascot, false), Some((-490, 50)));
        assert!(engine.request_ie_move(290, 50));
        assert_eq!(receiver.try_recv(), Ok(IeCommand::Move { x: 290, y: 50 }));
    }

    #[test]
    fn throw_ie_starts_at_local_ie_origin() {
        let base = prototype();
        let mut proto = (*base).clone();
        proto.actions[0].embedded = EmbeddedAction::ThrowIe;
        let proto = Arc::new(proto);
        let options = Options::default();
        let ctx = ie_context(
            7,
            Rect::new(100, 50, 1920, 1080),
            Some(Rect::new(1100, 250, 800, 600)),
            &options,
            None,
        );
        let engine = Engine::new(&ctx);
        let mut mascot = Mascot::new(
            proto.clone(),
            None,
            200,
            500,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );
        let flow =
            engine.init_throw_ie(&mut mascot, &proto.actions[0], &ActionReference::default());
        assert_eq!(flow, Flow::Ok);
        assert_eq!(mascot.state, MascotState::IeThrow);
        assert_eq!(mascot.action_data as u32, 1000);
        assert_eq!((mascot.action_data >> 32) as u32, 200);
        assert_eq!(mascot.variable_f(var::INITIAL_VX), 32.0);
        assert_eq!(mascot.variable_f(var::INITIAL_VY), -10.0);
        assert_eq!(mascot.variable_f(var::GRAVITY), 0.5);
    }

    #[test]
    fn throw_ie_restores_the_window_when_it_ends() {
        let options = Options::default();
        let (sender, receiver) = std::sync::mpsc::channel();
        let proto = ie_prototype(EmbeddedAction::ThrowIe);
        let mut mascot = Mascot::new(proto, Some(0), 200, 500, 0.0, 0.0, 0.0, 0.0, 0.0, true, 1);
        mascot.current_action = Some(ActionReference {
            action: 0,
            ..Default::default()
        });
        mascot.action_duration = 1;
        let ctx = ie_context(
            5,
            Rect::new(0, 0, 1920, 1080),
            Some(Rect::new(100, 70, 800, 580)),
            &options,
            Some(&sender),
        );
        let engine = Engine::new(&ctx);
        assert_eq!(engine.next(&mut mascot).status, Flow::Next);
        assert_eq!(receiver.try_recv(), Ok(IeCommand::Restore));
    }

    fn ie_prototype(embedded: EmbeddedAction) -> Arc<Prototype> {
        let mut proto = Prototype::new("ie-test");
        proto.expressions.push(ten_expression());
        proto.variables = (0..var::COUNT)
            .map(|i| {
                let kind = if i as u16 == var::VELOCITY_X {
                    VariableKind::Float
                } else {
                    VariableKind::Int
                };
                LocalVariable::new(LOCAL_VARIABLE_NAMES[i], kind, None)
            })
            .collect();
        proto.variables[var::TARGET_X as usize].value = 300.0;
        proto.variables[var::VELOCITY_X as usize].value = 2.0;
        proto.variables[var::IE_OFFSET_X as usize].value = 14.0;
        proto.variables[var::IE_OFFSET_Y as usize].value = 15.0;
        proto.actions.push(Action {
            name: "ie".into(),
            looped: false,
            kind: ActionType::Embedded,
            embedded,
            content: vec![ActionContent::Animation(0)],
            border_type: border::ANY,
            variables: vec![
                var::TARGET_X,
                var::VELOCITY_X,
                var::IE_OFFSET_X,
                var::IE_OFFSET_Y,
            ],
            condition: None,
            target_behavior: None,
            select_behavior: None,
            born_behavior: None,
            affordance: None,
            transform_target: None,
            born_mascot: None,
            behavior: None,
            target_look: false,
        });
        proto.animations.push(wl_mascot::model::Animation {
            condition: None,
            frames: vec![wl_mascot::model::Pose {
                duration: 5,
                ..Default::default()
            }],
            hotspots: Vec::new(),
        });
        proto.behaviors.push(Behavior {
            name: "ie".into(),
            hidden: false,
            action: Some(0),
            condition: None,
            add_behaviors: false,
            next_behavior_list: Vec::new(),
            frequency: 1,
            is_condition: false,
        });
        proto.root_behavior_list.push(BehaviorReference {
            behavior: 0,
            frequency: 1,
            condition: None,
        });
        Arc::new(proto)
    }

    #[test]
    fn walk_with_ie_commands_the_window_each_tick() {
        let options = Options::default();
        let (sender, receiver) = std::sync::mpsc::channel();
        let proto = ie_prototype(EmbeddedAction::WalkWithIe);
        let mut mascot = Mascot::new(proto, Some(0), 200, 580, 0.0, 0.0, 0.0, 0.0, 0.0, true, 1);
        let ctx = ie_context(
            10,
            Rect::new(0, 0, 1920, 1080),
            Some(Rect::new(100, 70, 800, 580)),
            &options,
            Some(&sender),
        );
        assert_eq!(tick_mascot(&mut mascot, &ctx), TickResult::Ok);
        assert_eq!(mascot.state, MascotState::IeWalk);
        assert!(mascot.looking_right());
        assert_eq!(
            receiver.try_recv(),
            Ok(IeCommand::Move {
                x: mascot.x() - 14,
                y: 1080 - mascot.y() + 15 - 580,
            })
        );
    }

    #[test]
    fn ie_action_falls_back_when_the_window_disappears() {
        let options = Options::default();
        let (sender, receiver) = std::sync::mpsc::channel();
        let proto = ie_prototype(EmbeddedAction::WalkWithIe);
        let mut mascot = Mascot::new(proto, Some(0), 200, 500, 0.0, 0.0, 0.0, 0.0, 0.0, true, 1);
        mascot.current_action = Some(ActionReference {
            action: 0,
            ..Default::default()
        });
        mascot.state = MascotState::IeWalk;
        let ctx = ie_context(
            10,
            Rect::new(0, 0, 1920, 1080),
            None,
            &options,
            Some(&sender),
        );
        let engine = Engine::new(&ctx);
        assert_eq!(engine.next(&mut mascot).status, Flow::Reenter);
        assert_eq!(mascot.state, MascotState::None);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn ie_actions_fall_back_without_a_window() {
        let base = prototype();
        let mut proto = (*base).clone();
        proto.actions[0].embedded = EmbeddedAction::WalkWithIe;
        let proto = Arc::new(proto);
        let options = Options::default();
        let ctx = ie_context(0, Rect::new(0, 0, 1920, 1080), None, &options, None);
        let engine = Engine::new(&ctx);
        let mut mascot = Mascot::new(
            proto.clone(),
            None,
            200,
            500,
            0.0,
            0.0,
            0.0,
            0.0,
            0.0,
            true,
            1,
        );
        assert_eq!(
            engine.init_walk_ie(&mut mascot, &proto.actions[0], &ActionReference::default()),
            Flow::Reenter
        );
    }
}
