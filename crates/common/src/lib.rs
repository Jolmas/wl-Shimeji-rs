//! Tipos y constantes compartidos por todas las unidades del port.

use std::fmt;
use std::path::{Path, PathBuf};

/// Prefijo de las rutas por defecto, igual que en el original.
pub const DEFAULT_SOCK_NAME: &str = "shimeji-overlayd.sock";
pub const DEFAULT_CONFIG_NAME: &str = "shimeji-overlayd.conf";
pub const DEFAULT_PROTOTYPES_DIR: &str = "shimejis";
pub const DEFAULT_PLUGINS_PATH: &str = "/usr/lib/wl_shimeji/";
pub const MAX_MASCOTS: usize = 512;
pub const TICK_MICROS: u64 = 40_000;

/// Directorio raíz de configuración por defecto (`$HOME/.local/share/wl_shimeji`).
pub fn default_config_root() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    home.unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("share")
        .join("wl_shimeji")
}

/// Ruta del socket por defecto (`$XDG_RUNTIME_DIR/shimeji-overlayd.sock`).
pub fn default_socket_path() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    runtime.join(DEFAULT_SOCK_NAME)
}

/// Ruta del archivo de configuración dentro de una raíz.
pub fn config_file(root: &Path) -> PathBuf {
    root.join(DEFAULT_CONFIG_NAME)
}

/// Ruta del directorio de prototipos dentro de una raíz.
pub fn prototypes_dir(root: &Path) -> PathBuf {
    root.join(DEFAULT_PROTOTYPES_DIR)
}

/// Coordenadas y tamaño enteros, como los usa Wayland.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }
}

/// Posición en coma flotante de un mascot.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// Error con nombre, para mensajes compatibles con el original.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedError {
    pub name: &'static str,
    pub message: String,
}

impl NamedError {
    pub fn new(name: &'static str, message: impl Into<String>) -> Self {
        Self {
            name,
            message: message.into(),
        }
    }
}

impl fmt::Display for NamedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.name.is_empty() {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{}: {}", self.name, self.message)
        }
    }
}

impl std::error::Error for NamedError {}
