//! Backend nativo de interacciones con ventanas (IE) para Umbriel.
//!
//! Sustituye al plugin `libumbrielsupport.so`: el demonio Rust no carga `.so`,
//! así que aquí se porta directamente el cliente JSON del plugin. Publica la
//! geometría de la ventana activa como `IeSnapshot`, que el demonio copia a su
//! estado y usa para globals, colisiones y expresiones `activeie.*`.

mod ipc;
mod state;

use common::Rect;
use ipc::Ipc;
use state::{IeMode, State};
use std::{env, fs, path::PathBuf};

const IE_CONFIG_RELPATH: &str = ".config/wl_shimeji/umbriel-support.conf";
const IE_TOP_INSET_DEFAULT: i32 = 5;

/// Cambio publicado por el backend en un tick.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IeSnapshot {
    /// La geometría de la IE cambió (incluye conexión/caída del socket).
    pub changed: bool,
    /// Ventana sobre la que pueden pararse las mascotas, en coordenadas globales.
    pub active_ie: Option<Rect>,
    /// Área útil global de la salida donde está la IE. El layer surface se
    /// ancla a esta área, así que es el origen correcto para convertir la IE
    /// a coordenadas locales de la superposición.
    pub workarea: Option<Rect>,
    /// La ventana IE cambió de identidad o de geometría. Equivale al
    /// `window_moved_hint` del plugin C.
    pub window_moved: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LastIe {
    id: String,
    rect: Rect,
    workarea: Option<Rect>,
}

/// Cliente del compositor Umbriel integrado en el demonio.
pub struct Backend {
    ipc: Ipc,
    state: State,
    ie_mode: IeMode,
    ie_top_inset: i32,
    last: Option<LastIe>,
    enabled: bool,
}

impl Backend {
    /// Configura el backend desde el entorno y el archivo
    /// `~/.config/wl_shimeji/umbriel-support.conf`, igual que hacía el plugin.
    pub fn from_environment() -> Self {
        let (ie_mode, ie_top_inset) = load_config();
        let socket_path = socket_path()
            .or_else(fallback_socket_path)
            .unwrap_or_else(|| PathBuf::from("/nonexistent-umbriel-ipc.sock"));
        let desktop = env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let enabled = env::var_os("UMBRIEL_SOCKET").is_some()
            || desktop.to_ascii_lowercase().contains("umbriel");
        if enabled {
            log::info!(
                "Umbriel IE: modo {}, inset {} px, socket {}",
                ie_mode.name(),
                ie_top_inset,
                socket_path.display()
            );
        }
        Self {
            ipc: Ipc::new(socket_path),
            state: State::default(),
            ie_mode,
            ie_top_inset,
            last: None,
            enabled,
        }
    }

    /// true si el escritorio actual es Umbriel (o se forzó con `UMBRIEL_SOCKET`).
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Debe llamarse una vez por iteración del bucle principal. No bloquea.
    pub fn tick(&mut self) -> IeSnapshot {
        if !self.enabled {
            return IeSnapshot::default();
        }

        let tick = self.ipc.tick();
        if tick.reset {
            self.state.reset();
            self.last = None;
        }
        for (event, data) in &tick.events {
            self.state.apply(event, data);
        }

        let next = self.select_ie();
        let changed = self.last.as_ref().map(|l| (&l.rect, l.workarea))
            != next.as_ref().map(|n| (&n.rect, n.workarea));
        let window_moved = self.last.is_some() && changed;
        self.last = next;
        if changed || tick.reset {
            IeSnapshot {
                changed: true,
                active_ie: self.last.as_ref().map(|l| l.rect),
                workarea: self.last.as_ref().and_then(|l| l.workarea),
                window_moved,
            }
        } else {
            IeSnapshot::default()
        }
    }

    fn select_ie(&mut self) -> Option<LastIe> {
        let window = self.state.select_active_mode(self.ie_mode)?;
        let inset = self.ie_top_inset;
        let mut y = window.y;
        let mut h = window.h;
        // Un inset negativo sube la IE por encima del marco informado por Umbriel.
        let inset_fits = inset == 0
            || (h > 1
                && if inset > 0 {
                    inset < h
                } else {
                    (y as i64) > i32::MIN as i64 - inset as i64
                });
        if inset != 0 && inset_fits {
            y += inset;
            h -= inset;
        }
        let workarea = self
            .state
            .output_index(&window.output)
            .or_else(|| {
                self.state.output_for_point(
                    window.x.saturating_add(window.w / 2),
                    window.y.saturating_add(window.h / 2),
                )
            })
            .and_then(|index| self.state.outputs.get(index))
            .filter(|output| output.enabled && output.w > 0 && output.h > 0)
            .map(|output| Rect::new(output.x, output.y, output.w, output.h));
        Some(LastIe {
            id: window.id,
            rect: Rect::new(window.x, y, window.w, h),
            workarea,
        })
    }

    /// Envía una acción al compositor.
    pub fn send_window_action(
        &mut self,
        action: &str,
        anchor: Option<&str>,
        x: i32,
        y: i32,
        window_id: &str,
    ) -> bool {
        if !self.ipc.connected() || window_id.is_empty() {
            return false;
        }
        let mut request = serde_json::Map::new();
        request.insert(
            "action".to_string(),
            serde_json::Value::String(action.to_string()),
        );
        if let Some(anchor) = anchor {
            request.insert(
                "anchor".to_string(),
                serde_json::Value::String(anchor.to_string()),
            );
            request.insert("x".to_string(), serde_json::Value::from(x));
            request.insert("y".to_string(), serde_json::Value::from(y));
        }
        request.insert(
            "window".to_string(),
            serde_json::Value::String(window_id.to_string()),
        );
        self.ipc.send_action(&mut request)
    }

    /// Mueve la ventana IE a `(x, y)` en coordenadas globales, como
    /// `plugins_move_ie` del plugin C. Devuelve false si no se pudo enviar.
    pub fn move_ie(&mut self, x: i32, y: i32) -> bool {
        let Some(active) = self.state.select_active_mode(self.ie_mode) else {
            return false;
        };
        let center_x = active.x.saturating_add(active.w / 2);
        let center_y = active.y.saturating_add(active.h / 2);
        let output_index = self
            .state
            .output_for_point(center_x, center_y)
            .or_else(|| self.state.output_index(&active.output))
            .or_else(|| (!self.state.outputs.is_empty()).then_some(0));
        let (origin_x, origin_y) = output_index
            .and_then(|index| self.state.outputs.get(index))
            .map(|output| (output.x, output.y))
            .unwrap_or((0, 0));
        let sent = self.send_window_action(
            "window-move-to",
            Some("top_left"),
            x.saturating_sub(origin_x),
            y.saturating_sub(origin_y),
            &active.id,
        );
        if sent {
            log::trace!("IE movida a ({x},{y}) en {}", active.id);
        }
        sent
    }

    /// Devuelve a posiciones visibles las ventanas flotantes fuera de pantalla.
    pub fn restore_ies(&mut self) -> bool {
        if !self.ipc.connected() || !self.state.outputs_ready {
            return false;
        }
        let mut sent = false;
        let offscreen: Vec<String> = self
            .state
            .windows
            .iter()
            .filter(|w| w.floating && self.state.window_offscreen(w))
            .map(|w| w.id.clone())
            .collect();
        for id in offscreen {
            if self.send_window_action("window-move-to", Some("top_left"), 100, 100, &id) {
                sent = true;
            }
        }
        sent
    }
}

fn config_path() -> Option<PathBuf> {
    let base = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| env::var_os("HOME").filter(|v| !v.is_empty()))?;
    Some(PathBuf::from(base).join(IE_CONFIG_RELPATH))
}

fn read_config() -> (Option<IeMode>, Option<i32>) {
    let Some(path) = config_path() else {
        return (None, None);
    };
    let Ok(text) = fs::read_to_string(&path) else {
        return (None, None);
    };

    let mut mode = None;
    let mut inset = None;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        if (key.eq_ignore_ascii_case("ie_mode") || key.eq_ignore_ascii_case("UMBRIEL_IE_MODE"))
            && mode.is_none()
        {
            match IeMode::from_str(value) {
                Some(parsed) => mode = Some(parsed),
                None => log::warn!(
                    "ie_mode inválido '{value}' en {}; usando active",
                    path.display()
                ),
            }
        } else if (key.eq_ignore_ascii_case("ie_top_inset")
            || key.eq_ignore_ascii_case("UMBRIEL_IE_TOP_INSET"))
            && inset.is_none()
        {
            match value.parse::<i64>() {
                Ok(parsed) if (-64..=64).contains(&parsed) => inset = Some(parsed as i32),
                _ => log::warn!(
                    "ie_top_inset inválido '{value}' en {}; usando {IE_TOP_INSET_DEFAULT}",
                    path.display()
                ),
            }
        }
    }
    (mode, inset)
}

fn load_config() -> (IeMode, i32) {
    let (config_mode, config_inset) = read_config();

    let mode = match env::var("UMBRIEL_IE_MODE") {
        Ok(value) if !value.is_empty() => IeMode::from_str(&value).unwrap_or_else(|| {
            log::warn!("UMBRIEL_IE_MODE inválido '{value}'; usando active");
            IeMode::Active
        }),
        _ => config_mode.unwrap_or_default(),
    };

    let inset = match env::var("UMBRIEL_IE_TOP_INSET") {
        Ok(value) if !value.is_empty() => match value.parse::<i64>() {
            Ok(number) if (-64..=64).contains(&number) => number as i32,
            _ => {
                log::warn!(
                    "UMBRIEL_IE_TOP_INSET inválido '{value}'; usando {IE_TOP_INSET_DEFAULT}"
                );
                IE_TOP_INSET_DEFAULT
            }
        },
        _ => config_inset.unwrap_or(IE_TOP_INSET_DEFAULT),
    };
    (mode, inset)
}

fn display_name(display: &str) -> &str {
    if display.starts_with('/') {
        display.rsplit('/').next().unwrap_or(display)
    } else {
        display
    }
}

fn socket_path() -> Option<PathBuf> {
    if let Ok(path) = env::var("UMBRIEL_SOCKET") {
        if !path.is_empty() {
            return Some(PathBuf::from(path));
        }
    }
    let runtime = env::var("XDG_RUNTIME_DIR").ok()?;
    let display = env::var("WAYLAND_DISPLAY").ok()?;
    if runtime.is_empty() || display.is_empty() {
        return None;
    }
    Some(PathBuf::from(format!(
        "{runtime}/umbriel-{}.sock",
        display_name(&display)
    )))
}

fn fallback_socket_path() -> Option<PathBuf> {
    let display = env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "wayland-0".to_string());
    Some(PathBuf::from(format!(
        "/run/user/{}/umbriel-{}.sock",
        unsafe { libc::getuid() },
        display_name(&display)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inset_is_applied_to_top_and_height() {
        let mut backend = Backend {
            ipc: Ipc::new(PathBuf::from("/nonexistent")),
            state: State::default(),
            ie_mode: IeMode::Active,
            ie_top_inset: 20,
            last: None,
            enabled: false,
        };
        backend.state.apply(
            "windows",
            &serde_json::json!([{
                "id": "term", "output": "eDP-1", "x": 10, "y": 100,
                "w": 800, "h": 600, "active": true, "visible": true
            }]),
        );
        let ie = backend.select_ie().unwrap();
        assert_eq!(ie.rect, Rect::new(10, 120, 800, 580));
    }

    #[test]
    fn move_ie_uses_output_local_coordinates() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!("wl-umbriel-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("ipc.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (tx, rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(2000)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.contains("\"cmd\":\"subscribe\""));
            stream
                .write_all(
                    b"{\"event\":\"windows\",\"data\":[{\"id\":\"term\",\"output\":\"eDP-1\",\"x\":10,\"y\":100,\"w\":800,\"h\":600,\"active\":true,\"visible\":true,\"floating\":true}]}\n\
                      {\"event\":\"outputs\",\"data\":[{\"name\":\"eDP-1\",\"x\":100,\"y\":100,\"usable_area\":{\"x\":100,\"y\":100,\"width\":1920,\"height\":1080},\"enabled\":true,\"powered\":true}]}\n",
                )
                .unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            tx.send(line).unwrap();
        });

        let mut backend = Backend {
            ipc: Ipc::new(socket),
            state: State::default(),
            ie_mode: IeMode::Active,
            ie_top_inset: 0,
            last: None,
            enabled: true,
        };
        for _ in 0..50 {
            backend.tick();
            if backend.state.select_active_mode(IeMode::Active).is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(backend.state.select_active_mode(IeMode::Active).is_some());
        assert!(backend.move_ie(500, 620));

        let action: serde_json::Value =
            serde_json::from_str(&rx.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap();
        assert_eq!(action["action"], "window-move-to");
        assert_eq!(action["anchor"], "top_left");
        assert_eq!(action["x"], 400);
        assert_eq!(action["y"], 520);
        assert_eq!(action["window"], "term");
        server.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_backend_does_nothing() {
        let mut backend = Backend {
            ipc: Ipc::new(PathBuf::from("/nonexistent")),
            state: State::default(),
            ie_mode: IeMode::Active,
            ie_top_inset: 0,
            last: None,
            enabled: false,
        };
        assert_eq!(backend.tick(), IeSnapshot::default());
    }
}
