//! Parsing de los snapshots JSON de Umbriel y selección de la ventana IE.
//!
//! Port directo del estado del plugin `UmbrielSupport`; se conservan los
//! límites y el orden de prioridades para que la ventana elegida sea la misma.

use serde_json::{Map, Value};

pub const UMB_ID_LEN: usize = 72;
pub const UMB_MAX_WINDOWS: usize = 256;
pub const UMB_MAX_OUTPUTS: usize = 16;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Window {
    pub id: String,
    pub output: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// Foco global de teclado.
    pub active: bool,
    /// Foco recordado por el workspace.
    pub focused: bool,
    pub visible: bool,
    pub fullscreen: bool,
    pub minimized: bool,
    pub floating: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Output {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub enabled: bool,
    pub powered: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IeMode {
    #[default]
    Active,
    Focused,
    Largest,
    None,
}

impl IeMode {
    pub fn from_str(text: &str) -> Option<Self> {
        if text.eq_ignore_ascii_case("active") || text.eq_ignore_ascii_case("seat") {
            Some(Self::Active)
        } else if text.eq_ignore_ascii_case("focused") || text.eq_ignore_ascii_case("workspace") {
            Some(Self::Focused)
        } else if text.eq_ignore_ascii_case("largest")
            || text.eq_ignore_ascii_case("biggest")
            || text.eq_ignore_ascii_case("max")
        {
            Some(Self::Largest)
        } else if text.eq_ignore_ascii_case("none")
            || text.eq_ignore_ascii_case("off")
            || text.eq_ignore_ascii_case("disabled")
        {
            Some(Self::None)
        } else {
            None
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Focused => "focused",
            Self::Largest => "largest",
            Self::None => "none",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct State {
    pub windows: Vec<Window>,
    pub outputs: Vec<Output>,
    pub windows_ready: bool,
    pub outputs_ready: bool,
}

fn get_string(object: Option<&Map<String, Value>>, key: &str) -> String {
    let Some(value) = object.and_then(|o| o.get(key)).and_then(Value::as_str) else {
        return String::new();
    };
    let mut bytes = value.as_bytes();
    if bytes.len() >= UMB_ID_LEN {
        bytes = &bytes[..UMB_ID_LEN - 1];
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn get_bool(object: Option<&Map<String, Value>>, key: &str, fallback: bool) -> bool {
    object
        .and_then(|o| o.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(fallback)
}

fn get_i32(object: Option<&Map<String, Value>>, key: &str, fallback: i32) -> i32 {
    let Some(number) = object.and_then(|o| o.get(key)).and_then(Value::as_number) else {
        return fallback;
    };
    let value = number
        .as_i64()
        .or_else(|| number.as_f64().map(|v| v as i64))
        .unwrap_or(fallback as i64);
    value.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

fn parse_window(entry: &Value) -> Window {
    let object = entry.as_object();
    Window {
        id: get_string(object, "id"),
        output: get_string(object, "output"),
        x: get_i32(object, "x", 0),
        y: get_i32(object, "y", 0),
        w: get_i32(object, "w", 0),
        h: get_i32(object, "h", 0),
        active: get_bool(object, "active", false),
        focused: get_bool(object, "focused", false),
        visible: get_bool(object, "visible", true),
        fullscreen: get_bool(object, "fullscreen", false),
        minimized: get_bool(object, "minimized", false),
        floating: get_bool(object, "floating", false),
    }
}

fn parse_output(entry: &Value) -> Output {
    let object = entry.as_object();
    let mut output = Output {
        name: get_string(object, "name"),
        enabled: get_bool(object, "enabled", true),
        powered: get_bool(object, "powered", true),
        ..Output::default()
    };

    if let Some(usable) = object
        .and_then(|o| o.get("usable_area"))
        .and_then(Value::as_object)
    {
        output.x = get_i32(Some(usable), "x", 0);
        output.y = get_i32(Some(usable), "y", 0);
        output.w = get_i32(Some(usable), "width", 0);
        output.h = get_i32(Some(usable), "height", 0);
        return output;
    }

    if let Some(position) = object
        .and_then(|o| o.get("position"))
        .and_then(Value::as_object)
    {
        output.x = get_i32(Some(position), "x", 0);
        output.y = get_i32(Some(position), "y", 0);
    }
    if let Some(logical) = object
        .and_then(|o| o.get("logical_size"))
        .and_then(Value::as_object)
    {
        output.w = get_i32(Some(logical), "width", 0);
        output.h = get_i32(Some(logical), "height", 0);
    }
    output
}

impl State {
    pub fn reset(&mut self) {
        *self = State::default();
    }

    /// Aplica un evento crudo. Devuelve true si era un snapshot aceptado.
    pub fn apply(&mut self, event: &str, data: &Value) -> bool {
        match event {
            "windows" => {
                let Some(array) = data.as_array() else {
                    return false;
                };
                self.windows = array
                    .iter()
                    .take(UMB_MAX_WINDOWS)
                    .map(parse_window)
                    .collect();
                self.windows_ready = true;
                true
            }
            "outputs" => {
                let Some(array) = data.as_array() else {
                    return false;
                };
                self.outputs = array
                    .iter()
                    .take(UMB_MAX_OUTPUTS)
                    .map(parse_output)
                    .collect();
                self.outputs_ready = true;
                true
            }
            _ => false,
        }
    }

    fn eligible(window: &Window) -> bool {
        window.visible && !window.fullscreen && !window.minimized && window.w > 0 && window.h > 0
    }

    fn select_flagged(&self, seat_focus: bool) -> Option<Window> {
        self.windows
            .iter()
            .find(|window| {
                let flagged = if seat_focus {
                    window.active
                } else {
                    window.focused
                };
                flagged && Self::eligible(window)
            })
            .cloned()
    }

    fn select_only_candidate(&self) -> Option<Window> {
        let mut result = None;
        let mut candidates = 0;
        for window in &self.windows {
            if Self::eligible(window) {
                result = Some(window.clone());
                candidates += 1;
            }
        }
        (candidates == 1).then_some(result).flatten()
    }

    fn select_largest(&self) -> Option<Window> {
        let mut best: Option<&Window> = None;
        let mut best_area = -1_i64;
        let mut best_priority = -1_i32;
        for window in &self.windows {
            if !Self::eligible(window) {
                continue;
            }
            let area = window.w as i64 * window.h as i64;
            let priority = (window.active as i32) * 2 + window.focused as i32;
            if area > best_area || (area == best_area && priority > best_priority) {
                best = Some(window);
                best_area = area;
                best_priority = priority;
            }
        }
        best.cloned()
    }

    pub fn select_active_mode(&self, mode: IeMode) -> Option<Window> {
        match mode {
            IeMode::None => None,
            IeMode::Focused => self
                .select_flagged(false)
                .or_else(|| self.select_flagged(true))
                .or_else(|| self.select_only_candidate()),
            IeMode::Largest => self.select_largest(),
            IeMode::Active => self
                .select_flagged(true)
                .or_else(|| self.select_flagged(false))
                .or_else(|| self.select_only_candidate()),
        }
    }

    pub fn output_index(&self, name: &str) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        self.outputs.iter().position(|o| o.name == name)
    }

    pub fn output_for_point(&self, x: i32, y: i32) -> Option<usize> {
        self.outputs.iter().position(|output| {
            output.enabled
                && output.powered
                && output.w > 0
                && output.h > 0
                && x >= output.x
                && (x as i64) < output.x as i64 + output.w as i64
                && y >= output.y
                && (y as i64) < output.y as i64 + output.h as i64
        })
    }

    /// `true` cuando el rectángulo no intersecta ningún área útil.
    pub fn window_offscreen(&self, window: &Window) -> bool {
        if window.w <= 0 || window.h <= 0 || self.outputs.is_empty() {
            return false;
        }
        !self.outputs.iter().any(|output| {
            output.enabled
                && output.powered
                && output.w > 0
                && output.h > 0
                && (window.x as i64) < output.x as i64 + output.w as i64
                && window.x as i64 + window.w as i64 > output.x as i64
                && (window.y as i64) < output.y as i64 + output.h as i64
                && window.y as i64 + window.h as i64 > output.y as i64
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn windows_and_ie_modes() {
        let data = json!([
            {"id":"full","x":0,"y":0,"w":1920,"h":1080,
             "active":true,"fullscreen":true,"visible":true,"output":"DP-1"},
            {"id":"term","x":100,"y":200,"w":800,"h":600,
             "active":false,"focused":true,"visible":true,"output":"DP-1"},
            {"id":"hidden","x":0,"y":0,"w":400,"h":300,"visible":false,"output":"DP-1"}
        ]);
        let mut state = State::default();
        assert!(state.apply("windows", &data));
        assert_eq!(state.windows.len(), 3);
        assert_eq!(state.select_active_mode(IeMode::Active).unwrap().id, "term");

        let data = json!([{"id":"fs","x":0,"y":0,"w":1920,"h":1080,
                           "active":true,"fullscreen":true,"visible":true}]);
        assert!(state.apply("windows", &data));
        assert!(state.select_active_mode(IeMode::Active).is_none());
    }

    #[test]
    fn ie_mode_selection_and_aliases() {
        let data = json!([
            {"id":"small","x":10,"y":20,"w":100,"h":100,"active":true,"visible":true},
            {"id":"medium","x":30,"y":40,"w":400,"h":300,"focused":true,"visible":true},
            {"id":"large","x":50,"y":60,"w":1000,"h":800,"visible":true}
        ]);
        let mut state = State::default();
        assert!(state.apply("windows", &data));
        assert_eq!(
            state.select_active_mode(IeMode::Active).unwrap().id,
            "small"
        );
        assert_eq!(
            state.select_active_mode(IeMode::Focused).unwrap().id,
            "medium"
        );
        assert_eq!(
            state.select_active_mode(IeMode::Largest).unwrap().id,
            "large"
        );
        assert_eq!(IeMode::from_str("Seat"), Some(IeMode::Active));
        assert_eq!(IeMode::from_str("workspace"), Some(IeMode::Focused));
    }
}
