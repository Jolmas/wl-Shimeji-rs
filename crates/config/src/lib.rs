//! Configuración del daemon: claves, valores por defecto y archivo `.conf`.
//!
//! El archivo usa claves internas en minúsculas (`dragging=true`); el protocolo IPC
//! y la CLI usan las claves públicas en mayúsculas (`DRAGGING`) y un nombre legible.
//! Referencia: `src/config.c`, `src/config.h`, `src/shimejictl/client.py`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// Clave de configuración: pública, interna (archivo) y nombre legible (CLI).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigKey {
    pub public: &'static str,
    pub internal: &'static str,
    pub display: &'static str,
    pub default: &'static str,
    /// Valor cuando no existe archivo de configuración (struct C a cero).
    pub zero: &'static str,
}

/// Las 31 claves de `config_keys[]`, en el orden del original.
pub static KEYS: &[ConfigKey] = &[
    ConfigKey {
        public: "BREEDING",
        internal: "breeding",
        display: "Multiplication",
        default: "true",
        zero: "false",
    },
    ConfigKey {
        public: "DRAGGING",
        internal: "dragging",
        display: "Dragging",
        default: "true",
        zero: "false",
    },
    ConfigKey {
        public: "WINDOW_INTERACTIONS",
        internal: "ie_interactions",
        display: "Window Interactions",
        default: "false",
        zero: "false",
    },
    ConfigKey {
        public: "WINDOW_THROWING",
        internal: "ie_throwing",
        display: "Window Throwing",
        default: "false",
        zero: "false",
    },
    ConfigKey {
        public: "WINDOW_THROW_POLICY",
        internal: "ie_throw_policy",
        display: "Window Throw Policy",
        default: "looping",
        zero: "none",
    },
    ConfigKey {
        public: "CURSOR_POSITION",
        internal: "cursor_data",
        display: "Cursor Position",
        default: "true",
        zero: "false",
    },
    ConfigKey {
        public: "MASCOT_LIMIT",
        internal: "mascot_limit",
        display: "Mascot Limit",
        default: "512",
        zero: "0",
    },
    ConfigKey {
        public: "ALLOW_THROWING_MULTIHEAD",
        internal: "allow_throwing_multihead",
        display: "Allow Throwing Multihead",
        default: "true",
        zero: "false",
    },
    ConfigKey {
        public: "ALLOW_DRAGGING_MULTIHEAD",
        internal: "allow_dragging_multihead",
        display: "Allow Dragging Multihead",
        default: "true",
        zero: "false",
    },
    ConfigKey {
        public: "UNIFIED_OUTPUTS",
        internal: "unified_outputs",
        display: "Unified Outputs",
        default: "true",
        zero: "false",
    },
    ConfigKey {
        public: "DISMISS_ANIMATIONS",
        internal: "allow_dismiss_animations",
        display: "Dismiss Animations",
        default: "true",
        zero: "false",
    },
    ConfigKey {
        public: "AFFORDANCES",
        internal: "per_mascot_interactions",
        display: "Affordances",
        default: "true",
        zero: "false",
    },
    ConfigKey {
        public: "INTERPOLATION_FRAMERATE",
        internal: "interpolation_framerate",
        display: "Interpolation Framerate",
        default: "0",
        zero: "0",
    },
    ConfigKey {
        public: "WLR_SHELL_LAYER",
        internal: "overlay_layer",
        display: "Overlay layer",
        default: "overlay",
        zero: "background",
    },
    ConfigKey {
        public: "TABLETS_ENABLED",
        internal: "tablets_enabled",
        display: "Tablets Enabled",
        default: "true",
        zero: "false",
    },
    ConfigKey {
        public: "POINTER_LEFT_BUTTON",
        internal: "pointer_left_value",
        display: "Left Button",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "POINTER_RIGHT_BUTTON",
        internal: "pointer_right_value",
        display: "Right Button",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "POINTER_MIDDLE_BUTTON",
        internal: "pointer_middle_value",
        display: "Middle Button",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "ON_TOOL_PEN",
        internal: "on_tool_pen_value",
        display: "On Tool Pen Button",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "ON_TOOL_ERASER",
        internal: "on_tool_eraser_value",
        display: "On Tool Eraser Button",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "ON_TOOL_BRUSH",
        internal: "on_tool_brush_value",
        display: "On Tool Brush Button",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "ON_TOOL_PENCIL",
        internal: "on_tool_pencil_value",
        display: "On Tool Pencil Button",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "ON_TOOL_AIRBRUSH",
        internal: "on_tool_airbrush_value",
        display: "On Tool Airbrush Button",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "ON_TOOL_FINGER",
        internal: "on_tool_finger_value",
        display: "On Tool Finger Button",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "ON_TOOL_LENS",
        internal: "on_tool_lens_value",
        display: "On Tool Lens Button",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "ON_TOOL_MOUSE",
        internal: "on_tool_mouse_value",
        display: "On Tool Mouse Button",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "ON_TOOL_BUTTON1",
        internal: "on_tool_button1_value",
        display: "On Tool Button 1",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "ON_TOOL_BUTTON2",
        internal: "on_tool_button2_value",
        display: "On Tool Button 2",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "ON_TOOL_BUTTON3",
        internal: "on_tool_button3_value",
        display: "On Tool Button 3",
        default: "-1",
        zero: "0",
    },
    ConfigKey {
        public: "OPACITY",
        internal: "mascot_opacity",
        display: "Opacity",
        default: "-1.000000",
        zero: "0.000000",
    },
    ConfigKey {
        public: "MASCOT_SCALE",
        internal: "mascot_scale",
        display: "Scaling",
        default: "-1.000000",
        zero: "0.000000",
    },
];

pub fn key_by_public(key: &str) -> Option<&'static ConfigKey> {
    KEYS.iter().find(|k| k.public.eq_ignore_ascii_case(key))
}

pub fn key_by_internal(key: &str) -> Option<&'static ConfigKey> {
    KEYS.iter().find(|k| k.internal.eq_ignore_ascii_case(key))
}

/// Normaliza un valor como lo hace `config_set_by_key`.
pub fn normalize(key: &str, value: &str) -> Option<String> {
    let k = key_by_public(key)?;
    match k.internal {
        "ie_throw_policy" => {
            let policy = match value.to_ascii_lowercase().as_str() {
                "none" => 0,
                "stop_at_borders" => 1,
                "bounce_at_borders" => 2,
                "looping" => 3,
                "close" => 4,
                "minimize" => 5,
                "keep_offscreen" => 6,
                _ => 0,
            };
            let names = [
                "none",
                "stop_at_borders",
                "bounce_at_borders",
                "looping",
                "close",
                "minimize",
                "keep_offscreen",
            ];
            Some(names[policy].to_string())
        }
        "overlay_layer" => {
            let layer = match value.to_ascii_lowercase().as_str() {
                "background" => 0,
                "bottom" => 1,
                "top" => 2,
                "overlay" => 3,
                _ => 3,
            };
            Some(["background", "bottom", "top", "overlay"][layer].to_string())
        }
        "mascot_opacity" | "mascot_scale" => {
            let v = value.parse::<f64>().unwrap_or(0.0);
            let v = if v == -1.0 {
                v
            } else if k.internal == "mascot_opacity" {
                v.clamp(0.0, 1.0)
            } else {
                v.clamp(0.25, 2.0)
            };
            Some(format!("{v:.6}"))
        }
        "mascot_limit" => {
            let v = value.parse::<i64>().unwrap_or(0);
            Some(v.to_string())
        }
        "interpolation_framerate" => {
            let v = value.parse::<i64>().unwrap_or(0);
            Some(v.to_string())
        }
        x if is_numeric_button(x) => {
            let v = value.parse::<i64>().unwrap_or(0);
            Some(v.to_string())
        }
        _ => {
            let lower = value.to_ascii_lowercase();
            let parsed = match lower.as_str() {
                "true" | "yes" | "on" | "1" => "true",
                "false" | "no" | "off" | "0" => "false",
                _ => "true",
            };
            Some(parsed.to_string())
        }
    }
}

fn is_numeric_button(internal: &str) -> bool {
    internal.starts_with("pointer_") || internal.starts_with("on_tool_")
}

/// Estado de la configuración. Las claves se guardan por su nombre público.
#[derive(Clone, Debug)]
pub struct Config {
    values: HashMap<String, String>,
    location: Option<std::path::PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

impl Config {
    /// Configuración con el struct C a cero (sin archivo).
    pub fn new() -> Self {
        let values = KEYS
            .iter()
            .map(|k| (k.public.to_string(), k.zero.to_string()))
            .collect();
        Self {
            values,
            location: None,
        }
    }

    /// Configuración con los valores por defecto que aplica `config_parse()`.
    pub fn with_defaults() -> Self {
        let values = KEYS
            .iter()
            .map(|k| (k.public.to_string(), k.default.to_string()))
            .collect();
        Self {
            values,
            location: None,
        }
    }

    /// Carga un archivo. Si no existe, deja el struct a cero, igual que el
    /// handler local de `shimejictl`.
    pub fn load(path: &Path) -> Self {
        if !path.exists() {
            let mut config = Self::new();
            config.location = Some(path.to_path_buf());
            return config;
        }
        Self::load_with_defaults(path)
    }

    /// Carga un archivo para el daemon: `config_parse()` aplica los defaults
    /// antes de intentar abrirlo, incluso si no existe.
    pub fn load_with_defaults(path: &Path) -> Self {
        let mut config = Self::with_defaults();
        config.location = Some(path.to_path_buf());
        let Ok(text) = fs::read_to_string(path) else {
            return config;
        };
        for line in text.lines() {
            if line.starts_with('#') {
                continue;
            }
            let Some((raw_key, raw_value)) = line.split_once('=') else {
                continue;
            };
            let key = raw_key.trim();
            let value = raw_value.trim();
            let Some(def) = key_by_internal(key) else {
                continue;
            };
            if let Some(normalized) = normalize(def.public, value) {
                config.values.insert(def.public.to_string(), normalized);
            }
        }
        config
    }

    /// Cambia la ruta del archivo que se reescribirá en `set`.
    pub fn set_location(&mut self, path: std::path::PathBuf) {
        self.location = Some(path);
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        key_by_public(key)
            .and_then(|k| self.values.get(k.public))
            .map(String::as_str)
    }

    pub fn set(&mut self, key: &str, value: &str) -> bool {
        let Some(def) = key_by_public(key) else {
            return false;
        };
        let Some(normalized) = normalize(def.public, value) else {
            return false;
        };
        self.values.insert(def.public.to_string(), normalized);
        self.write().is_ok()
    }

    /// Escribe el archivo con claves internas, como `config_write()`.
    pub fn write(&self) -> std::io::Result<()> {
        let Some(path) = &self.location else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut text = String::new();
        for key in KEYS {
            if let Some(value) = self.values.get(key.public) {
                text.push_str(key.internal);
                text.push('=');
                text.push_str(value);
                text.push('\n');
            }
        }
        fs::write(path, text)
    }

    /// Líneas que imprime la CLI para `config list`, en el orden del original.
    pub fn display_lines(&self) -> Vec<String> {
        KEYS.iter()
            .map(|k| {
                format!(
                    "  - {} ({}) = {}",
                    k.display,
                    k.public,
                    self.values
                        .get(k.public)
                        .map(String::as_str)
                        .unwrap_or(k.zero)
                )
            })
            .collect()
    }

    /// Línea que imprime `config get` / `config set`.
    pub fn display_line(&self, key: &str) -> Option<String> {
        let k = key_by_public(key)?;
        self.values
            .get(k.public)
            .map(|v| format!("  - {} ({}) = {}", k.display, k.public, v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_list_matches() {
        let config = Config::load(Path::new("/tmp/no-such-config-file-for-tests"));
        // Sin archivo, el struct C está a cero; comprobamos las claves estables.
        assert_eq!(config.get("MASCOT_LIMIT"), Some("0"));
        // `config list` imprime una cabecera y una línea por clave, en orden.
        let mut lines = vec!["Config:".to_string()];
        lines.extend(config.display_lines());
        assert_eq!(lines.len(), KEYS.len() + 1);
        assert_eq!(lines[1], "  - Multiplication (BREEDING) = false");
    }

    #[test]
    fn file_override_and_write_roundtrip() {
        let dir = std::env::temp_dir().join("wl-config-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shimeji-overlayd.conf");
        std::fs::write(&path, "# comment\ndragging = false\nmascot_limit=128\n").unwrap();
        let mut config = Config::load(&path);
        assert_eq!(config.get("DRAGGING"), Some("false"));
        assert_eq!(config.get("MASCOT_LIMIT"), Some("128"));
        assert_eq!(config.get("BREEDING"), Some("true"));
        assert!(config.set("WLR_SHELL_LAYER", "top"));
        let reread = Config::load(&path);
        assert_eq!(reread.get("WLR_SHELL_LAYER"), Some("top"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn daemon_defaults_match_config_parse() {
        let config = Config::load_with_defaults(Path::new("/tmp/no-such-config-file-for-tests"));
        assert_eq!(config.get("WINDOW_THROW_POLICY"), Some("looping"));
        assert_eq!(config.get("WLR_SHELL_LAYER"), Some("overlay"));
        assert_eq!(config.get("TABLETS_ENABLED"), Some("true"));
        assert_eq!(config.get("MASCOT_LIMIT"), Some("512"));
    }

    #[test]
    fn display_line_matches_recording() {
        let config = Config::with_defaults();
        assert_eq!(
            config.display_line("DRAGGING").unwrap(),
            "  - Dragging (DRAGGING) = true"
        );
        assert_eq!(
            config.display_line("MASCOT_SCALE").unwrap(),
            "  - Scaling (MASCOT_SCALE) = -1.000000"
        );
    }
}
