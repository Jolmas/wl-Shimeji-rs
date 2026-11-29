//! Estado compartido del demonio.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::transport::Seqpacket;

use wl_config::Config;
use wl_environment::Environment;
use wl_mascot::model::{Mascot, PrototypeStore};

/// Cliente IPC conectado. El socket se comparte con el hilo que lo atiende.
#[derive(Clone)]
pub struct ClientHandle {
    pub id: u64,
    pub socket: Arc<Seqpacket>,
    pub initialized: Arc<Mutex<bool>>,
}

impl ClientHandle {
    pub fn new(id: u64, socket: Arc<Seqpacket>) -> Self {
        Self {
            id,
            socket,
            initialized: Arc::new(Mutex::new(false)),
        }
    }
}

/// Una selección de pantalla en curso.
#[derive(Clone, Debug)]
pub struct Selection {
    pub author: u64,
    pub environments: Vec<u32>,
}

/// Estado global protegido por un `Mutex`; el bucle de Wayland y los hilos IPC
/// lo bloquean solo durante operaciones cortas.
#[allow(dead_code)] // Campos del estado C que aún no se consultan en el daemon.
pub struct DaemonState {
    pub config: Config,
    pub config_root: PathBuf,
    pub prototypes_root: PathBuf,
    pub prototypes: PrototypeStore,
    pub mascots: HashMap<u32, Mascot>,
    pub environments: Vec<Environment>,
    /// Ventana activa sobre la que pueden pararse las mascotas (IE), en
    /// coordenadas globales. La publica el backend nativo de Umbriel.
    pub active_ie: Option<common::Rect>,
    /// Área útil global de la salida que contiene la IE. La superficie de
    /// superposición se ancla aquí, no al origen lógico del output.
    pub ie_workarea: Option<common::Rect>,
    /// Canal por el que las acciones piden mover/restaurar ventanas. Lo crea
    /// el bucle principal, que aplica los comandos al backend de Umbriel.
    pub ie_commands: Option<std::sync::mpsc::Sender<wl_actions::IeCommand>>,
    /// Última posición conocida del puntero por salida.
    pub pointer: HashMap<u32, (i32, i32)>,
    /// Mascota arrastrada por salida: `(mascot_id, dx, dy)`, donde `dx/dy` es
    /// la posición del puntero respecto al origen renderizado al agarrar.
    pub drag_target: HashMap<u32, (u32, i32, i32)>,
    pub selections: HashMap<u32, Selection>,
    pub next_selection_id: u32,
    pub tick: u32,
    pub started: Instant,
    pub stop: bool,
    /// Fd heredado por la CLI: mantiene el daemon vivo mientras siga abierto.
    pub caller_fd: Option<std::os::fd::OwnedFd>,
}

impl DaemonState {
    pub fn new(
        config: Config,
        config_root: PathBuf,
        prototypes_root: PathBuf,
        caller_fd: Option<std::os::fd::OwnedFd>,
    ) -> Self {
        Self {
            config,
            config_root,
            prototypes_root: prototypes_root.clone(),
            prototypes: PrototypeStore::new(prototypes_root),
            mascots: HashMap::new(),
            environments: Vec::new(),
            active_ie: None,
            ie_workarea: None,
            ie_commands: None,
            pointer: HashMap::new(),
            drag_target: HashMap::new(),
            selections: HashMap::new(),
            next_selection_id: 1,
            tick: 0,
            started: Instant::now(),
            stop: false,
            caller_fd,
        }
    }

    #[allow(dead_code)] // Helper del protocolo IPC del C, aún no usado.
    pub fn tagged_mascot(&self, id: u32) -> u32 {
        wl_ipc::tagged(id, wl_ipc::ObjectType::Mascot)
    }

    pub fn environment(&self, id: u32) -> Option<&Environment> {
        self.environments.iter().find(|e| e.id == id)
    }

    #[allow(dead_code)] // Helper del estado del C, aún no usado.
    pub fn environment_mut(&mut self, id: u32) -> Option<&mut Environment> {
        self.environments.iter_mut().find(|e| e.id == id)
    }
}

pub type SharedState = Arc<Mutex<DaemonState>>;
pub type SharedClients = Arc<Mutex<Vec<ClientHandle>>>;
