//! Convertidor de mascotas Shimeji-EE a `.wlshm`.
//!
//! Portaje de `client.py:converter_handler`, `converter.py` y `compiler.py`.
//! La salida es una cabecera `WLPK` de 512 bytes seguida de un TAR sin
//! comprimir con `manifest.json`, los tres JSON generados y los assets QOI.

use anyhow::{anyhow, Context, Result};
use quick_xml::events::Event;
use quick_xml::reader::Reader as XmlReader;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::ConvertArgs;

static INLINED_ACTION: AtomicUsize = AtomicUsize::new(0);
static INLINED_CONDITION: AtomicUsize = AtomicUsize::new(0);

const MASCOT_VAR_NAMES: &[&str] = &[
    "X",
    "Y",
    "TargetX",
    "TargetY",
    "VelocityParam",
    "InitialVX",
    "InitialVY",
    "Gravity",
    "RegistanceX",
    "RegistanceY",
    "LookRight",
    "IeOffsetX",
    "IeOffsetY",
    "BornX",
    "BornY",
    "Duration",
    "BornInterval",
    "BornCount",
    "BornTransient",
    "Loop",
    "Duration",
    "FootX",
    "FootDX",
    "OffsetX",
    "OffsetY",
    "Gap",
];

const ACTION_TYPES: &[&str] = &[
    "Fall", "Move", "Embedded", "Stay", "Animate", "Sequence", "Select",
];

const EMBEDDED_TYPES: &[&str] = &[
    "Jump",
    "Fall",
    "Look",
    "Offset",
    "FallWithIE",
    "JumpWithIE",
    "WalkWithIE",
    "ThrowIE",
    "Dragged",
    "Resist",
    "Breed",
    "Broadcast",
    "ScanMove",
    "Interact",
    "Transform",
    "Scanjump",
    "Dispose",
    "Mute",
];

#[derive(Debug)]
enum ConvError {
    Syntax(String),
    Redefinition(String),
}

impl From<ConvError> for anyhow::Error {
    fn from(err: ConvError) -> Self {
        match err {
            ConvError::Syntax(msg) => anyhow!("{msg}"),
            ConvError::Redefinition(msg) => anyhow!("{msg}"),
        }
    }
}

type CResult<T> = Result<T, ConvError>;

fn syntax(msg: impl Into<String>) -> ConvError {
    ConvError::Syntax(msg.into())
}

fn redefinition(msg: impl Into<String>) -> ConvError {
    ConvError::Redefinition(msg.into())
}

fn local_name(tag: &str) -> String {
    let local = tag.rsplit(':').next().unwrap_or(tag);
    if local.starts_with('{') {
        local.split('}').nth(1).unwrap_or(local).to_string()
    } else {
        local.to_string()
    }
}

#[derive(Clone, Debug)]
struct XmlNode {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<XmlNode>,
    text: String,
}

impl XmlNode {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn is(&self, name: &str) -> bool {
        self.tag == name
    }
}

fn parse_xml(text: &str) -> Result<XmlNode> {
    let mut reader = XmlReader::from_str(text);
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;
    loop {
        let event = reader.read_event().with_context(|| "Invalid XML format")?;
        match event {
            Event::Start(e) => {
                let tag = local_name(&String::from_utf8_lossy(e.name().as_ref()));
                let mut attrs = Vec::new();
                for attr in e.attributes() {
                    let attr = attr.with_context(|| "Invalid XML format")?;
                    let key = local_name(&String::from_utf8_lossy(attr.key.as_ref()));
                    let value = attr.unescape_value()?.into_owned();
                    attrs.push((key, value));
                }
                stack.push(XmlNode {
                    tag,
                    attrs,
                    children: Vec::new(),
                    text: String::new(),
                });
            }
            Event::Empty(e) => {
                let tag = local_name(&String::from_utf8_lossy(e.name().as_ref()));
                let mut attrs = Vec::new();
                for attr in e.attributes() {
                    let attr = attr.with_context(|| "Invalid XML format")?;
                    let key = local_name(&String::from_utf8_lossy(attr.key.as_ref()));
                    let value = attr.unescape_value()?.into_owned();
                    attrs.push((key, value));
                }
                let node = XmlNode {
                    tag,
                    attrs,
                    children: Vec::new(),
                    text: String::new(),
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Event::End(_) => {
                let node = stack.pop().ok_or_else(|| anyhow!("Invalid XML format"))?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Event::Text(e) => {
                let text = e.unescape().unwrap_or_default().into_owned();
                if let Some(node) = stack.last_mut() {
                    node.text.push_str(&text);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    root.ok_or_else(|| anyhow!("Invalid XML format"))
}

fn walk<'a>(node: &'a XmlNode, out: &mut Vec<&'a XmlNode>) {
    out.push(node);
    for child in &node.children {
        walk(child, out);
    }
}

fn vector_to_tuple(value: Option<&str>) -> (i64, i64) {
    let Some(value) = value else { return (0, 0) };
    let parts: Vec<&str> = value.split(',').collect();
    let first = parts
        .first()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    if parts.len() != 2 {
        return (first, first);
    }
    let second = parts[1].trim().parse().unwrap_or(first);
    (first, second)
}

fn program_index(programs: &[String], value: Option<&str>) -> CResult<Option<usize>> {
    match value {
        None => Ok(None),
        Some(value) => programs
            .iter()
            .position(|p| p == value)
            .map(Some)
            .ok_or_else(|| syntax(format!("Program '{value}' not found"))),
    }
}

fn parse_int(value: Option<&str>) -> i64 {
    value.and_then(|v| v.trim().parse().ok()).unwrap_or(0)
}

fn parse_bool_strict(value: Option<&str>) -> bool {
    matches!(value, Some("true"))
}

fn embedded_type(class: Option<&str>) -> Option<String> {
    let class = class?;
    let simple = class.rsplit('.').next().unwrap_or(class);
    let mapped = match simple {
        "Regist" => "Resist",
        "SelfDestruct" => "Dispose",
        other => other,
    };
    if EMBEDDED_TYPES.contains(&mapped) {
        Some(mapped.to_string())
    } else {
        None
    }
}

fn parse_animation(node: &XmlNode, programs: &[String]) -> CResult<Value> {
    if !node.is("Animation") {
        return Err(syntax("Invalid XML format: Expected Animation"));
    }
    let mut frames = Vec::new();
    let mut hotspots = Vec::new();
    for child in &node.children {
        if child.is("Pose") {
            let mut image = child.attr("Image").map(str::to_string);
            let mut image_right = child.attr("ImageRight").map(str::to_string);
            if let Some(value) = image.as_mut() {
                *value = value.trim_start_matches('/').replace(".png", ".qoi");
            }
            if let Some(value) = image_right.as_mut() {
                *value = value.trim_start_matches('/').replace(".png", ".qoi");
            }
            let (ax, ay) = vector_to_tuple(child.attr("ImageAnchor"));
            let (vx, vy) = vector_to_tuple(child.attr("Velocity"));
            frames.push(json!({
                "type": "Frame",
                "image": image,
                "image_right": image_right,
                "image_anchor_x": ax,
                "image_anchor_y": ay,
                "velocity_x": vx,
                "velocity_y": vy,
                "duration": parse_int(child.attr("Duration")),
            }));
        } else if child.is("Hotspot") {
            let origin = vector_to_tuple(Some(child.attr("Origin").unwrap_or("0,0")));
            let size = vector_to_tuple(Some(child.attr("Size").unwrap_or("0,0")));
            hotspots.push(json!({
                "type": "Hotspot",
                "shape": child.attr("Shape").unwrap_or("Rectangle"),
                "x": origin.0,
                "y": origin.1,
                "width": size.0,
                "height": size.1,
                "behavior": child.attr("Behavior"),
            }));
        } else {
            eprintln!("Unknown tag in animation: {}; skipping...", child.tag);
        }
    }
    Ok(json!({
        "type": "Animation",
        "condition": program_index(programs, node.attr("Condition"))?,
        "frames": frames,
        "hotspots": hotspots,
        "frame_count": frames.len(),
        "hotspots_count": hotspots.len(),
    }))
}

fn action_reference(node: &XmlNode, programs: &[String]) -> CResult<Value> {
    if !node.is("ActionReference") {
        return Err(syntax("Invalid XML format: Expected ActionReference"));
    }
    let name = node
        .attr("Name")
        .ok_or_else(|| syntax("Invalid XML format: ActionReference name not found"))?;
    let mut locals = Map::new();
    let mut count = 0usize;
    for (key, value) in &node.attrs {
        if MASCOT_VAR_NAMES.contains(&key.as_str()) {
            let index =
                program_index(programs, Some(value))?.ok_or_else(|| syntax("Missing program"))?;
            locals.insert(format!("mascot.{key}"), json!(index));
            count += 1;
        }
    }
    if let Some(value) = locals.remove("mascot.Duration") {
        if value.as_u64().unwrap_or(0) != 0 {
            count -= 1;
        }
    }
    if let Some(value) = locals.remove("mascot.Loop") {
        if value.as_u64().unwrap_or(0) != 0 {
            count -= 1;
        }
    }
    Ok(json!({
        "type": "ActionReference",
        "action_name": name,
        "duration": program_index(programs, node.attr("Duration"))?,
        "condition": program_index(programs, node.attr("Condition"))?,
        "locals_overrides": locals,
        "locals_count": count,
    }))
}

fn parse_action(
    action: &XmlNode,
    definitions: &mut Map<String, Value>,
    programs: &[String],
    depth: usize,
) -> CResult<Value> {
    let action_type = action
        .attr("Type")
        .ok_or_else(|| syntax("Invalid XML format: Action type not found"))?;
    if !ACTION_TYPES.contains(&action_type) {
        return Err(syntax(format!("Invalid action type: {action_type}")));
    }
    let mut name = action.attr("Name").map(str::to_string);
    if name.is_none() {
        if depth == 0 {
            return Err(syntax("Invalid XML format: Root action must have a name"));
        }
        let index = INLINED_ACTION.fetch_add(1, Ordering::Relaxed);
        name = Some(format!("___INLINED_ACTION_{index}"));
    }
    let name = name.unwrap();

    let mut content = Vec::new();
    let composite = action_type == "Sequence" || action_type == "Select";
    for child in &action.children {
        if child.is("Action") {
            if !composite {
                eprintln!(
                    "{}Warning: Action type {action_type} does not support nested actions",
                    " ".repeat(depth)
                );
                continue;
            }
            let nested = parse_action(child, definitions, programs, depth + 1)?;
            let nested_name = nested["name"].as_str().unwrap_or("").to_string();
            content.push(json!({
                "type": "ActionReference",
                "action_name": nested_name,
                "duration": program_index(programs, child.attr("Duration"))?,
                "condition": program_index(programs, child.attr("Condition"))?,
                "locals_overrides": {},
                "locals_count": 0,
            }));
        } else if child.is("ActionReference") {
            if !composite {
                eprintln!(
                    "{}Warning: Action type {action_type} does not support nested actions",
                    " ".repeat(depth)
                );
                continue;
            }
            content.push(action_reference(child, programs)?);
        } else if child.is("Animation") {
            if composite {
                eprintln!(
                    "{}Warning: Action type {action_type} does not support animations",
                    " ".repeat(depth)
                );
                continue;
            }
            content.push(parse_animation(child, programs)?);
        }
    }

    let mut locals = Map::new();
    let mut locals_count = 0usize;
    let mut object = Map::new();
    for (key, value) in &action.attrs {
        if MASCOT_VAR_NAMES.contains(&key.as_str()) {
            let index =
                program_index(programs, Some(value))?.ok_or_else(|| syntax("Missing program"))?;
            locals.insert(format!("mascot.{key}"), json!(index));
            locals_count += 1;
        }
        match key.as_str() {
            "TargetBehavior" => {
                object.insert("target_behavior".into(), json!(value));
            }
            "BornBehavior" => {
                object.insert("born_behavior".into(), json!(value));
            }
            "SelectBehavior" => {
                object.insert("select_behavior".into(), json!(value));
            }
            "Affordance" => {
                object.insert("affordance".into(), json!(value));
            }
            "TransformMascot" => {
                object.insert("transform_target".into(), json!(value));
            }
            "Behavior" => {
                object.insert("behavior".into(), json!(value));
            }
            "BornMascot" => {
                object.insert("born_mascot".into(), json!(value));
            }
            "TargetLook" => {
                object.insert(
                    "target_look".into(),
                    json!(matches!(value.as_str(), "true")),
                );
            }
            _ => {}
        }
    }
    if let Some(value) = locals.remove("mascot.Duration") {
        if value.as_u64().unwrap_or(0) != 0 {
            locals_count -= 1;
        }
    }
    if let Some(value) = locals.remove("mascot.Loop") {
        if value.as_u64().unwrap_or(0) != 0 {
            locals_count -= 1;
        }
    }
    if definitions.contains_key(&name) {
        return Err(syntax(format!("Action {name} redefinition")));
    }

    object.insert("type".into(), json!(action_type));
    object.insert("name".into(), json!(name.clone()));
    object.insert("content".into(), json!(content));
    object.insert("content_count".into(), json!(content.len()));
    object.insert("local_variables".into(), json!(locals));
    object.insert("local_variables_count".into(), json!(locals_count));
    object.insert(
        "embedded_type".into(),
        json!(embedded_type(action.attr("Class"))),
    );
    object.insert("loop".into(), json!(parse_bool_strict(action.attr("Loop"))));
    object.insert(
        "condition".into(),
        json!(program_index(programs, action.attr("Condition"))?),
    );
    object.insert(
        "border_type".into(),
        json!(action.attr("BorderType").unwrap_or("Any")),
    );
    let value = Value::Object(object);
    definitions.insert(name, value.clone());
    Ok(value)
}

fn parse_action_list(
    node: &XmlNode,
    definitions: &mut Map<String, Value>,
    programs: &[String],
) -> CResult<()> {
    for action in &node.children {
        if action.is("Action") {
            parse_action(action, definitions, programs, 0)?;
        } else {
            return Err(syntax("Invalid XML format"));
        }
    }
    Ok(())
}

fn behavior_ref(value: &Value) -> Value {
    json!({
        "name": value.get("name").cloned().unwrap_or(Value::Null),
        "frequency": value.get("frequency").cloned().unwrap_or(json!(0)),
    })
}

fn parse_behavior(
    behavior: &XmlNode,
    definitions: &mut Map<String, Value>,
    actions: &Map<String, Value>,
    programs: &[String],
) -> CResult<Value> {
    let mut name = behavior.attr("Name").map(str::to_string);
    if behavior.is("Condition") {
        let index = INLINED_CONDITION.fetch_add(1, Ordering::Relaxed);
        name = Some(format!("___CONDITION_{index}"));
    }
    let name = name.unwrap_or_default();
    let conditioner = behavior.is("Condition");
    let frequency = if conditioner {
        0
    } else {
        behavior
            .attr("Frequency")
            .and_then(|v| parse_int(Some(v)).try_into().ok())
            .unwrap_or(0)
    };
    let mut object = Map::new();
    object.insert("name".into(), json!(name.clone()));
    object.insert("action".into(), Value::Null);
    object.insert("next_behavior_list".into(), json!([]));
    object.insert("next_behavior_list_count".into(), json!(0));
    object.insert("hidden".into(), json!(conditioner));
    object.insert(
        "condition".into(),
        json!(program_index(programs, behavior.attr("Condition"))?),
    );
    object.insert("is_conditioner".into(), json!(conditioner));
    object.insert("next_behavior_list_add".into(), json!(true));
    object.insert("frequency".into(), json!(frequency));

    let mut refs = Vec::new();
    if conditioner {
        for child in &behavior.children {
            match parse_behavior(child, definitions, actions, programs) {
                Ok(value) => refs.push(behavior_ref(&value)),
                Err(ConvError::Redefinition(_)) => {
                    refs.push(json!({
                        "name": child.attr("Name"),
                        "frequency": parse_int(child.attr("Frequency")),
                    }));
                }
                Err(err) => return Err(err),
            }
        }
    } else if behavior.is("Behavior") {
        for child in &behavior.children {
            if child.is("NextBehaviorList") {
                if child.attr("Add") == Some("false") {
                    object.insert("next_behavior_list_add".into(), json!(false));
                }
                for subchild in &child.children {
                    if subchild.is("Behavior") {
                        match parse_behavior(subchild, definitions, actions, programs) {
                            Ok(value) => refs.push(behavior_ref(&value)),
                            Err(ConvError::Redefinition(_)) => {
                                refs.push(json!({
                                    "name": subchild.attr("Name"),
                                    "frequency": parse_int(subchild.attr("Frequency")),
                                }));
                            }
                            Err(err) => return Err(err),
                        }
                    } else if subchild.is("Condition") {
                        let value = parse_behavior(subchild, definitions, actions, programs)?;
                        refs.push(behavior_ref(&value));
                    } else if subchild.is("BehaviorReference") {
                        refs.push(json!({
                            "name": subchild.attr("Name"),
                            "frequency": parse_int(subchild.attr("Frequency")),
                        }));
                    } else {
                        return Err(syntax("Invalid XML format"));
                    }
                }
            }
        }
        let action_name = behavior
            .attr("Action")
            .map(str::to_string)
            .unwrap_or_else(|| name.clone());
        if !actions.contains_key(&action_name) {
            return Err(syntax(format!("Action {action_name} not defined")));
        }
        object.insert("action".into(), json!(action_name));
    } else {
        return Err(syntax("Invalid XML format"));
    }

    object.insert("next_behavior_list".into(), json!(refs));
    object.insert("next_behavior_list_count".into(), json!(refs.len()));
    if definitions.contains_key(&name) {
        return Err(redefinition(format!("Behavior {name} redefinition")));
    }
    let value = Value::Object(object);
    definitions.insert(name, value.clone());
    Ok(value)
}

fn parse_behavior_list(
    node: &XmlNode,
    definitions: &mut Map<String, Value>,
    actions: &Map<String, Value>,
    programs: &[String],
    roots: &mut Vec<Value>,
) -> CResult<()> {
    for child in &node.children {
        if child.is("Behavior") || child.is("Condition") {
            let value = parse_behavior(child, definitions, actions, programs)?;
            roots.push(behavior_ref(&value));
        } else {
            return Err(syntax("Invalid XML format"));
        }
    }
    Ok(())
}

fn shmconv(actions_xml: &str, behaviors_xml: &str) -> Result<(Vec<String>, Vec<Value>, Value)> {
    let actions_root = parse_xml(actions_xml)?;
    let behaviors_root = parse_xml(behaviors_xml)?;

    let mut programs: Vec<String> = Vec::new();
    let mut nodes = Vec::new();
    walk(&actions_root, &mut nodes);
    walk(&behaviors_root, &mut nodes);
    for node in nodes {
        for (key, value) in &node.attrs {
            if programs.iter().any(|p| p == value) {
                continue;
            }
            if MASCOT_VAR_NAMES.contains(&key.as_str())
                || value.starts_with("${")
                || value.starts_with("#{")
            {
                programs.push(value.clone());
            }
        }
    }

    let mut action_defs: Map<String, Value> = Map::new();
    for node in &actions_root.children {
        if node.is("ActionList") {
            parse_action_list(node, &mut action_defs, &programs)?;
        }
    }
    // Las definiciones simples van antes que Sequence/Select (orden estable).
    let mut action_entries: Vec<(String, Value)> = action_defs.into_iter().collect();
    action_entries.sort_by_key(|(_, value)| {
        matches!(
            value.get("type").and_then(Value::as_str),
            Some("Sequence" | "Select")
        )
    });
    let action_values: Vec<Value> = action_entries.into_iter().map(|(_, v)| v).collect();
    let action_map: Map<String, Value> = action_values
        .iter()
        .filter_map(|v| {
            v.get("name")
                .and_then(Value::as_str)
                .map(|n| (n.to_string(), v.clone()))
        })
        .collect();

    let mut behavior_defs: Map<String, Value> = Map::new();
    let mut roots = Vec::new();
    for node in &behaviors_root.children {
        if node.is("BehaviorList") {
            parse_behavior_list(node, &mut behavior_defs, &action_map, &programs, &mut roots)?;
        }
    }
    for required in ["Fall", "Dragged", "Thrown"] {
        if !behavior_defs.contains_key(required) {
            eprintln!("Warning: {required} behavior not defined; It is required for execution and will not load");
        }
    }
    let behaviors = json!({
        "definitions": behavior_defs.into_values().collect::<Vec<_>>(),
        "root_behavior_list": roots,
    });
    Ok((programs, action_values, behaviors))
}

/// Escapa no ASCII como `\uXXXX`, igual que `json.dumps(ensure_ascii=True)`.
fn ensure_ascii(text: String) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let code = ch as u32;
            if code <= 0xffff {
                out.push_str(&format!("\\u{code:04x}"));
            } else {
                let adjusted = code - 0x1_0000;
                let high = 0xd800 + (adjusted >> 10);
                let low = 0xdc00 + (adjusted & 0x3ff);
                out.push_str(&format!("\\u{high:04x}\\u{low:04x}"));
            }
        }
    }
    out
}

fn to_json_pretty(value: &Value) -> Result<String> {
    let mut buffer = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut buffer, formatter);
    value.serialize(&mut serializer)?;
    Ok(ensure_ascii(String::from_utf8(buffer)?))
}

struct Compiled {
    scripts: String,
    actions: String,
    behaviors: String,
}

fn compile_shimeji(actions_xml: &str, behaviors_xml: &str) -> Result<Compiled> {
    let (programs, actions, behaviors) = shmconv(actions_xml, behaviors_xml)?;
    let scripts = wl_expressions::compile_programs(&programs);
    Ok(Compiled {
        scripts: to_json_pretty(&scripts)?,
        actions: to_json_pretty(&json!(actions))?,
        behaviors: to_json_pretty(&behaviors)?,
    })
}

#[derive(Clone)]
struct Manifest {
    name: String,
    version: String,
    display_name: String,
    icon: Option<String>,
    artist: Option<String>,
    scripter: Option<String>,
    commissioner: Option<String>,
    support: Option<String>,
}

impl Manifest {
    fn to_value(&self) -> Value {
        json!({
            "name": self.name,
            "version": self.version,
            "description": "",
            "display_name": self.display_name,
            "programs": "scripts.json",
            "actions": "actions.json",
            "behaviors": "behaviors.json",
            "assets": "assets",
            "icon": self.icon,
            "artist": self.artist,
            "scripter": self.scripter,
            "commissioner": self.commissioner,
            "support": self.support,
        })
    }
}

/// Lee `info.xml` del directorio de trabajo actual, como el original.
fn read_info_xml(prototype: &str) -> Manifest {
    let mut manifest = Manifest {
        name: format!("Shimeji.{prototype}"),
        version: "0.0.1".into(),
        display_name: prototype.to_string(),
        icon: None,
        artist: None,
        scripter: None,
        commissioner: None,
        support: None,
    };
    let Ok(text) = fs::read_to_string(Path::new(prototype).join("info.xml")) else {
        return manifest;
    };
    if let Ok(root) = parse_xml(&text) {
        let mut nodes = Vec::new();
        walk(&root, &mut nodes);
        let collect = |tag: &str| -> Option<String> {
            nodes
                .iter()
                .find(|node| node.is(tag) || node.attr("Name") == Some(tag))
                .map(|node| node.text.trim().to_string())
        };
        manifest.display_name = collect("Name").unwrap_or(manifest.display_name);
        manifest.artist = collect("Artist");
        manifest.scripter = collect("Scripter");
        manifest.commissioner = collect("Commissioner");
        manifest.support = collect("Support");
        if let Some(icon) = collect("PreviewImage") {
            let icon = icon.trim();
            let icon = icon.strip_prefix('/').unwrap_or(icon);
            let icon = [".png", ".jpg", ".jpeg", ".gif", ".webp"]
                .iter()
                .fold(icon.to_string(), |acc, ext| {
                    acc.strip_suffix(ext).unwrap_or(&acc).to_string()
                });
            manifest.icon = Some(format!("{icon}.qoi"));
        }
    }
    manifest
}

fn append_bytes<W: Write>(
    builder: &mut tar::Builder<W>,
    path: &str,
    data: &[u8],
) -> io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_cksum();
    builder.append_data(&mut header, path, data)
}

fn append_dir<W: Write>(builder: &mut tar::Builder<W>, path: &str) -> io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);
    header.set_mode(0o755);
    header.set_mtime(0);
    header.set_cksum();
    builder.append_data(&mut header, path, io::empty())
}

fn encode_image(path: &Path) -> Result<Vec<u8>> {
    let image = image::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let rgb = image.to_rgb8();
    qoi::encode_to_vec(rgb.as_raw(), rgb.width(), rgb.height())
        .context("Failed to encode QOI image")
}

fn convert_prototype(
    root: &Path,
    prototype: &str,
    conf_dir: &Path,
    output: &Path,
    force: bool,
) -> Result<()> {
    let name = format!("Shimeji.{prototype}.wlshm");
    let destination = output.join(name);
    if destination.exists() && !force {
        println!("File {} already exists", destination.display());
        return Ok(());
    }
    let actions_path = conf_dir.join("actions.xml");
    let behaviors_path = conf_dir.join("behaviors.xml");
    for path in [&actions_path, &behaviors_path] {
        if !path.is_file() {
            return Err(anyhow!(
                "No {} file found.",
                path.file_name().unwrap().to_string_lossy()
            ));
        }
    }
    let compiled = compile_shimeji(
        &fs::read_to_string(&actions_path)?,
        &fs::read_to_string(&behaviors_path)?,
    )?;
    let manifest = read_info_xml(prototype);
    let manifest_json = ensure_ascii(serde_json::to_string(&manifest.to_value())?);

    let mut buffer = Vec::new();
    {
        let mut tar = tar::Builder::new(&mut buffer);
        append_bytes(&mut tar, "manifest.json", manifest_json.as_bytes())?;
        append_bytes(&mut tar, "scripts.json", compiled.scripts.as_bytes())?;
        append_bytes(&mut tar, "actions.json", compiled.actions.as_bytes())?;
        append_bytes(&mut tar, "behaviors.json", compiled.behaviors.as_bytes())?;
        append_dir(&mut tar, "assets/")?;

        let img_root = root.join("img").join(prototype);
        let mut dirs: Vec<PathBuf> = Vec::new();
        collect_dirs(&img_root, &img_root, &mut dirs)?;
        for dir in dirs {
            let relative = dir.strip_prefix(root)?.to_string_lossy().replace('\\', "/");
            append_dir(&mut tar, &format!("assets/{relative}"))?;
        }
        let files = collect_images(&img_root)?;
        for path in files {
            let relative = path
                .strip_prefix(&img_root)?
                .to_string_lossy()
                .replace('\\', "/");
            let mut name = format!("assets/{relative}");
            for ext in [".png", ".jpg", ".jpeg", ".gif", ".webp", ".qoi"] {
                if name.to_lowercase().ends_with(ext) {
                    let at = name.len() - ext.len();
                    name.replace_range(at.., ".qoi");
                    break;
                }
            }
            let encoded = encode_image(&path)?;
            append_bytes(&mut tar, &name, &encoded)?;
        }
        tar.finish()?;
    }

    let mut header = Vec::with_capacity(512);
    header.extend_from_slice(b"WLPK");
    header.push(manifest.name.len().min(255) as u8);
    header.extend_from_slice(&manifest.name.as_bytes()[..manifest.name.len().min(255)]);
    header.push(manifest.version.len().min(255) as u8);
    header.extend_from_slice(&manifest.version.as_bytes()[..manifest.version.len().min(255)]);
    header.resize(512, 0);

    let mut file = BufWriter::new(File::create(&destination)?);
    file.write_all(&header)?;
    file.write_all(&buffer)?;
    file.flush()?;
    println!("Converted {prototype} to {}", destination.display());
    Ok(())
}

fn collect_dirs(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if path != root {
                out.push(path.clone());
            }
            collect_dirs(root, &path, out)?;
        }
    }
    Ok(())
}

fn collect_images(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            out.extend(collect_images(&path)?);
        } else {
            let lower = path.to_string_lossy().to_lowercase();
            if [".png", ".jpg", ".jpeg", ".gif", ".webp"]
                .iter()
                .any(|ext| lower.ends_with(ext))
            {
                out.push(path);
            }
        }
    }
    Ok(out)
}

/// Extrae un ZIP a un directorio temporal si la entrada no es un directorio.
fn prepare_root(input: &Path, temp: &Path) -> Result<PathBuf> {
    if input.is_dir() {
        return Ok(input.to_path_buf());
    }
    let archive = zip::ZipArchive::new(
        File::open(input)
            .with_context(|| "Failed to parse Shimeji-EE instance: Cannot open zip file")?,
    )?;
    let mut archive = archive;
    archive
        .extract(temp)
        .context("Failed to parse Shimeji-EE instance: Cannot open zip file")?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(temp)? {
        entries.push(entry?.path());
    }
    if entries.len() == 1 && entries[0].is_dir() {
        return Ok(entries[0].clone());
    }
    Ok(temp.to_path_buf())
}

/// Ejecuta la categoría `convert` de la CLI.
pub fn run(args: &ConvertArgs) -> Result<i32> {
    if !args.input.exists() {
        eprintln!(
            "ERROR:__main__:Input path does not exist: {}",
            args.input.display()
        );
        return Ok(1);
    }
    if !args.output.is_dir() {
        eprintln!(
            "ERROR:__main__:Output path is not a directory: {}",
            args.output.display()
        );
        return Ok(1);
    }
    let temp = std::env::temp_dir().join(format!("wlshm-convert-{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp);
    fs::create_dir_all(&temp)?;
    let root = prepare_root(&args.input, &temp)?;
    let img_dir = root.join("img");
    let conf_dir = root.join("conf");
    if !img_dir.is_dir() || !conf_dir.is_dir() {
        eprintln!(
            "ERROR:__main__:Invalid Shimeji-EE instance: img/ and conf/ directories are required"
        );
        let _ = fs::remove_dir_all(&temp);
        return Ok(1);
    }

    let mut candidates: Vec<String> = Vec::new();
    for entry in fs::read_dir(&img_dir)? {
        let entry = entry?;
        if entry.path().is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name != "unused" {
                candidates.push(name);
            }
        }
    }
    candidates.sort();
    if candidates.is_empty() {
        println!("No prototypes found");
        let _ = fs::remove_dir_all(&temp);
        return Ok(1);
    }
    for (index, name) in candidates.iter().enumerate() {
        println!("{}: {}", index + 1, name);
    }
    print!("> ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let selection = line.trim();
    let selected: Vec<String> = if selection.eq_ignore_ascii_case("A") {
        candidates.clone()
    } else {
        let mut chosen = Vec::new();
        let mut seen = HashSet::new();
        for token in selection.split(',') {
            let token = token.trim();
            let candidate = token
                .parse::<usize>()
                .ok()
                .and_then(|n| candidates.get(n.saturating_sub(1)))
                .cloned();
            let candidate = candidate.or_else(|| candidates.iter().find(|c| *c == token).cloned());
            if let Some(candidate) = candidate {
                if seen.insert(candidate.clone()) {
                    chosen.push(candidate);
                }
            }
        }
        chosen
    };
    if selected.is_empty() {
        println!("No prototypes selected");
        let _ = fs::remove_dir_all(&temp);
        return Ok(1);
    }

    let mut failures = 0;
    for prototype in selected {
        let per_prototype_conf = img_dir.join(&prototype).join("conf");
        let conf = if per_prototype_conf.is_dir() {
            per_prototype_conf
        } else {
            conf_dir.clone()
        };
        match convert_prototype(&root, &prototype, &conf, &args.output, args.force) {
            Ok(()) => {}
            Err(err) => {
                eprintln!("ERROR:__main__:Conversion failed for {prototype}: {err}");
                failures += 1;
            }
        }
    }
    let _ = fs::remove_dir_all(&temp);
    Ok(if failures == 0 { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_escaping() {
        assert_eq!(ensure_ascii("café".to_string()), r"caf\u00e9");
    }

    #[test]
    fn programs_are_collected_in_attribute_order() {
        let actions = r##"<Mascot><ActionList><Action Type="Fall" Name="Fall" X="${X}" Y="#{Y}"></Action></ActionList></Mascot>"##;
        let behaviors = r#"<Mascot><BehaviorList></BehaviorList></Mascot>"#;
        let (programs, _, _) = shmconv(actions, behaviors).unwrap();
        assert_eq!(programs, vec!["${X}", "#{Y}"]);
    }
}
