//! Parser de prototipos `.wlshm` y directorios de manifiesto.

use crate::atlas::load_atlas;
use crate::model::{
    border_from_name, Action, ActionContent, ActionReference, ActionType, Animation, Behavior,
    BehaviorReference, EmbeddedAction, Expression, Hotspot, HotspotShape, LocalVariable, Pose,
    Prototype, PrototypeStore, Sprite, VariableKind, LOCAL_VARIABLE_NAMES,
};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const WLPK_MAGIC: &[u8; 4] = b"WLPK";
const WLPK_HEADER_SIZE: usize = 512;

/// Carga un prototipo desde un directorio con los cuatro JSON o desde un
/// archivo `.wlshm` con cabecera WLPK.
pub fn load_prototype(path: &Path) -> Result<Prototype> {
    let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    if meta.is_dir() {
        load_prototype_dir(path)
    } else {
        load_prototype_wlshm(path)
    }
}

/// Reescanea `store.location` buscando `*.wlshm` y directorios con
/// `manifest.json`, recarga y reemplaza el contenido preservando IDs cuando el
/// nombre del prototipo coincide.
pub fn reload_prototypes(store: &mut PrototypeStore) -> usize {
    let location = store.location.clone();
    let mut by_name: HashMap<String, u32> = HashMap::new();
    let mut max_id: u32 = 0;
    for proto in store.iter() {
        by_name.insert(proto.name.clone(), proto.id);
        max_id = max_id.max(proto.id);
    }

    let mut loaded: Vec<Prototype> = Vec::new();
    let entries = match fs::read_dir(&location) {
        Ok(e) => e,
        Err(err) => {
            log::warn!("reload_prototypes: read_dir {}: {err}", location.display());
            return 0;
        }
    };

    let mut paths: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    paths.sort();

    for path in paths {
        let is_wlshm = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("wlshm"))
            .unwrap_or(false);
        let is_dir_proto = path.is_dir() && path.join("manifest.json").exists();
        if !is_wlshm && !is_dir_proto {
            continue;
        }
        match load_prototype(&path) {
            Ok(mut proto) => {
                if let Some(id) = by_name.get(&proto.name).copied() {
                    proto.id = id;
                } else {
                    max_id += 1;
                    proto.id = max_id;
                }
                loaded.push(proto);
            }
            Err(err) => {
                log::warn!("reload_prototypes: {}: {err:#}", path.display());
            }
        }
    }

    loaded.sort_by(|a, b| a.name.cmp(&b.name));
    let count = loaded.len();
    let next_id = max_id.saturating_add(1).max(1);
    store.replace_all(loaded, next_id);
    count
}

fn load_prototype_dir(dir: &Path) -> Result<Prototype> {
    let manifest: Manifest = read_json(dir.join("manifest.json"))?;
    let scripts: ScriptsFile =
        read_json(dir.join(resolve_ref(&manifest.programs, "scripts.json")))?;
    let actions: Vec<ActionJson> =
        read_json(dir.join(resolve_ref(&manifest.actions, "actions.json")))?;
    let behaviors: BehaviorsFile =
        read_json(dir.join(resolve_ref(&manifest.behaviors, "behaviors.json")))?;

    let asset_dir = manifest.assets.as_deref().unwrap_or("assets");
    let atlas = load_atlas(dir, asset_dir)?;
    let icon = manifest
        .icon
        .as_deref()
        .and_then(|icon| atlas.get(icon).cloned());
    build_prototype(dir, &manifest, &scripts, &actions, &behaviors, atlas, icon)
}

fn load_prototype_wlshm(path: &Path) -> Result<Prototype> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    if bytes.len() < WLPK_HEADER_SIZE {
        bail!("{}: file too small for WLPK header", path.display());
    }
    if &bytes[0..4] != WLPK_MAGIC {
        bail!("{}: not a WLPK file", path.display());
    }
    let tar_bytes = extract_tar_payload(&bytes[WLPK_HEADER_SIZE..])?;
    let mut files: HashMap<String, Vec<u8>> = HashMap::new();
    let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
    for entry in archive.entries().context("tar entries")? {
        let mut entry = entry.context("tar entry")?;
        let path_name = entry
            .path()
            .context("tar path")?
            .to_string_lossy()
            .replace('\\', "/");
        let clean = path_name
            .trim_start_matches("./")
            .trim_start_matches('/')
            .to_string();
        if clean.is_empty() || entry.header().entry_type().is_dir() {
            continue;
        }
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).context("tar read")?;
        files.insert(clean, buf);
    }

    let manifest: Manifest = read_json_bytes(
        files
            .get("manifest.json")
            .context("manifest.json missing")?,
    )?;
    let scripts_name = resolve_ref(&manifest.programs, "scripts.json");
    let actions_name = resolve_ref(&manifest.actions, "actions.json");
    let behaviors_name = resolve_ref(&manifest.behaviors, "behaviors.json");
    let scripts: ScriptsFile = read_json_bytes(
        files
            .get(&scripts_name)
            .with_context(|| format!("{scripts_name} missing"))?,
    )?;
    let actions: Vec<ActionJson> = read_json_bytes(
        files
            .get(&actions_name)
            .with_context(|| format!("{actions_name} missing"))?,
    )?;
    let behaviors: BehaviorsFile = read_json_bytes(
        files
            .get(&behaviors_name)
            .with_context(|| format!("{behaviors_name} missing"))?,
    )?;

    let asset_dir = manifest
        .assets
        .as_deref()
        .unwrap_or("assets")
        .trim_end_matches('/')
        .to_string();
    let mut atlas: HashMap<String, Arc<Sprite>> = HashMap::new();
    let prefix = format!("{asset_dir}/");
    let mut asset_keys: Vec<String> = files
        .keys()
        .filter(|k| k.starts_with(&prefix) && k.to_ascii_lowercase().ends_with(".qoi"))
        .cloned()
        .collect();
    asset_keys.sort();
    for key in asset_keys {
        let rel = key[prefix.len()..].to_string();
        let bytes = &files[&key];
        let (header, rgba) = qoi::decode_to_vec(bytes).with_context(|| format!("decode {key}"))?;
        atlas.insert(
            rel,
            Arc::new(Sprite::new(rgba, header.width, header.height)),
        );
    }
    let icon = manifest
        .icon
        .as_deref()
        .and_then(|icon| atlas.get(icon).cloned());
    build_prototype(path, &manifest, &scripts, &actions, &behaviors, atlas, icon)
}

fn extract_tar_payload(payload: &[u8]) -> Result<Vec<u8>> {
    // WLPK actual usa TAR sin comprimir (convert.rs). Soportar también zstd.
    if payload.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        let mut dec =
            zstd::stream::read::Decoder::new(Cursor::new(payload)).context("zstd decoder")?;
        let mut out = Vec::new();
        dec.read_to_end(&mut out).context("zstd decode")?;
        return Ok(out);
    }
    Ok(payload.to_vec())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: PathBuf) -> Result<T> {
    let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    read_json_bytes(&bytes).with_context(|| format!("parse {}", path.display()))
}

fn read_json_bytes<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).context("json parse")
}

fn resolve_ref(value: &Option<String>, default: &str) -> String {
    value.clone().unwrap_or_else(|| default.to_string())
}

fn build_prototype(
    source_path: &Path,
    manifest: &Manifest,
    scripts: &ScriptsFile,
    actions_json: &[ActionJson],
    behaviors_json: &BehaviorsFile,
    atlas: HashMap<String, Arc<Sprite>>,
    icon: Option<Arc<Sprite>>,
) -> Result<Prototype> {
    let name = manifest
        .name
        .clone()
        .or_else(|| {
            source_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| "Unnamed".to_string());
    let mut proto = Prototype::new(name.clone());
    proto.display_name = manifest
        .display_name
        .clone()
        .unwrap_or_else(|| name.clone());
    proto.path = source_path.to_path_buf();
    let version = manifest
        .version
        .as_deref()
        .map(parse_version)
        .transpose()?
        .unwrap_or(0);
    if version != parse_version("0.0.1")? {
        bail!("unsupported mascot config version in manifest.json");
    }
    proto.version = version;

    // El atlas debe estar disponible antes de construir las acciones: `parse_pose`
    // resuelve las imágenes de cada frame en este momento. Asignarlo después
    // deja todos los sprites a `None` y las mascotas invocadas nunca se ven.
    proto.atlas = atlas;
    proto.icon = icon;

    build_expressions(&mut proto, scripts)?;
    build_variables(&mut proto);

    let mut action_indices: HashMap<String, usize> = HashMap::new();
    for (i, action) in actions_json.iter().enumerate() {
        if !action.name.is_empty() {
            action_indices.insert(action.name.clone(), i);
        }
    }
    build_actions(&mut proto, actions_json, &action_indices)?;
    build_behaviors(&mut proto, behaviors_json)?;
    ensure_builtin_behaviors(&mut proto);

    Ok(proto)
}

fn build_expressions(proto: &mut Prototype, scripts: &ScriptsFile) -> Result<()> {
    let mut by_index: Vec<Option<Expression>> = Vec::new();
    for (idx, p) in scripts.programs.iter().enumerate() {
        let slot = p.name.unwrap_or(idx);
        if by_index.len() <= slot {
            by_index.resize(slot + 1, None);
        }
        let bytecode = decode_hex(&p.instructions)
            .with_context(|| format!("decode program {slot} instructions"))?;
        by_index[slot] = Some(Expression {
            bytecode,
            locals: p.symtab_l.clone(),
            globals: p.symtab_g.clone(),
            functions: p.symtab_f.clone(),
            evaluate_once: p.evaluate_once,
            cached: None,
        });
    }
    // Fill holes with a constant-zero program (RET) so indices are stable.
    let zero = Expression {
        bytecode: vec![0x01, 0x00],
        locals: Vec::new(),
        globals: Vec::new(),
        functions: Vec::new(),
        evaluate_once: true,
        cached: Some(0.0),
    };
    proto.expressions = by_index
        .into_iter()
        .map(|e| e.unwrap_or_else(|| zero.clone()))
        .collect();
    Ok(())
}

fn build_variables(proto: &mut Prototype) {
    proto.variables.clear();
    proto.variable_by_name.clear();
    for (id, name) in LOCAL_VARIABLE_NAMES.iter().enumerate() {
        let kind = default_var_kind(name);
        let var = LocalVariable::new(*name, kind, None);
        proto.variables.push(var);
        proto
            .variable_by_name
            .insert(name.to_ascii_lowercase(), id as u16);
    }
}

fn default_var_kind(name: &str) -> VariableKind {
    match name.to_ascii_lowercase().as_str() {
        "mascot.gravity"
        | "mascot.airdragx"
        | "mascot.airdragy"
        | "mascot.velocityx"
        | "mascot.velocityy"
        | "mascot.velocityparam"
        | "mascot.initialvx"
        | "mascot.initialvy" => VariableKind::Float,
        _ => VariableKind::Int,
    }
}

fn build_actions(
    proto: &mut Prototype,
    actions_json: &[ActionJson],
    action_indices: &HashMap<String, usize>,
) -> Result<()> {
    proto.actions.clear();
    proto.action_by_name.clear();
    for (i, a) in actions_json.iter().enumerate() {
        let kind = ActionType::from_name(&a.kind).unwrap_or(ActionType::Animate);
        let embedded = if kind == ActionType::Embedded {
            EmbeddedAction::from_class(a.embedded_type.as_deref())
        } else {
            EmbeddedAction::None
        };
        let border_type = border_from_name(a.border_type.as_deref());
        let mut variables: Vec<u16> = Vec::new();
        let mut local_overrides: HashMap<String, usize> = HashMap::new();
        for (k, v) in &a.local_variables {
            if let Some(expr_idx) = value_to_expr_index(v) {
                let key = normalize_var_name(k);
                if let Some(var_id) = proto
                    .variable_by_name
                    .get(&key.to_ascii_lowercase())
                    .copied()
                {
                    variables.push(var_id);
                    local_overrides.insert(key.to_ascii_lowercase(), expr_idx);
                    if let Some(var) = proto.variables.get_mut(var_id as usize) {
                        var.expression = Some(expr_idx);
                    }
                }
            }
        }
        let action = Action {
            name: a.name.clone(),
            looped: a.r#loop.unwrap_or(true),
            kind,
            embedded,
            content: Vec::new(),
            border_type,
            variables,
            condition: a.condition,
            target_behavior: a.target_behavior.clone(),
            select_behavior: a.select_behavior.clone(),
            born_behavior: a.born_behavior.clone(),
            affordance: a.affordance.clone(),
            transform_target: a.transform_target.clone(),
            born_mascot: a.born_mascot.clone(),
            behavior: a.behavior.clone(),
            target_look: a.target_look.unwrap_or(false),
        };
        proto.action_by_name.insert(a.name.clone(), i);
        proto.actions.push(action);
        let _ = local_overrides; // overrides applied in content refs below
    }

    for i in 0..actions_json.len() {
        let content = parse_action_content(proto, &actions_json[i], action_indices)?;
        proto.actions[i].content = content;
    }
    Ok(())
}

fn parse_action_content(
    proto: &mut Prototype,
    action: &ActionJson,
    action_indices: &HashMap<String, usize>,
) -> Result<Vec<ActionContent>> {
    let mut out = Vec::new();
    for item in &action.content {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
        match ty.to_ascii_lowercase().as_str() {
            "animation" => {
                let anim = parse_animation(proto, obj)?;
                let idx = proto.animations.len();
                proto.animations.push(anim);
                out.push(ActionContent::Animation(idx));
            }
            "actionreference" | "action_reference" => {
                let name = obj
                    .get("action_name")
                    .or_else(|| obj.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(&action_idx) = action_indices.get(name) {
                    let locals = parse_local_overrides(proto, obj.get("locals_overrides"));
                    let duration = obj.get("duration").and_then(value_to_expr_index);
                    let condition = obj.get("condition").and_then(value_to_expr_index);
                    out.push(ActionContent::ActionReference(ActionReference {
                        action: action_idx,
                        locals,
                        duration,
                        condition,
                    }));
                }
            }
            "action" => {
                // Nested action definitions are uncommon in compiled output;
                // convert.rs inlines them as ActionReference. Ignore safely.
            }
            _ => {}
        }
    }
    Ok(out)
}

fn parse_animation(proto: &Prototype, obj: &serde_json::Map<String, Value>) -> Result<Animation> {
    let condition = obj.get("condition").and_then(value_to_expr_index);
    let mut frames = Vec::new();
    if let Some(arr) = obj.get("frames").and_then(Value::as_array) {
        for frame in arr {
            if let Some(fobj) = frame.as_object() {
                frames.push(parse_pose(proto, fobj));
            }
        }
    }
    let mut hotspots = Vec::new();
    if let Some(arr) = obj.get("hotspots").and_then(Value::as_array) {
        for hs in arr {
            if let Some(hobj) = hs.as_object() {
                hotspots.push(parse_hotspot(hobj));
            }
        }
    }
    Ok(Animation {
        condition,
        frames,
        hotspots,
    })
}

fn parse_pose(proto: &Prototype, obj: &serde_json::Map<String, Value>) -> Pose {
    let image = obj.get("image").and_then(Value::as_str).unwrap_or("");
    let image_right = obj.get("image_right").and_then(Value::as_str);
    // El parser C niega ambos anchors al leerlos (`pose_obj->anchor_x =
    // -atoi(...)`); el render los suma a la posición de la mascota. Sin la
    // negación el sprite cae fuera de la salida.
    let anchor_x = -(obj
        .get("image_anchor_x")
        .or_else(|| obj.get("anchor_x"))
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32);
    let anchor_y = -(obj
        .get("image_anchor_y")
        .or_else(|| obj.get("anchor_y"))
        .and_then(Value::as_i64)
        .unwrap_or(0) as i32);
    let velocity_x = obj.get("velocity_x").and_then(Value::as_i64).unwrap_or(0) as i32;
    let velocity_y = obj.get("velocity_y").and_then(Value::as_i64).unwrap_or(0) as i32;
    let duration = obj.get("duration").and_then(Value::as_u64).unwrap_or(0) as u32;

    let left = proto.atlas.get(image).cloned();
    // Sin `image_right` dejamos el hueco vacío: `Mascot::sprite()` genera el
    // espejo bajo demanda y lo cachea en el prototipo, compartiendo una copia
    // entre todas las poses que usan esta imagen.
    let right = image_right.and_then(|r| proto.atlas.get(r).cloned());
    Pose {
        sprite: [left, right],
        anchor_x,
        anchor_y,
        velocity_x,
        velocity_y,
        duration,
    }
}

fn parse_hotspot(obj: &serde_json::Map<String, Value>) -> Hotspot {
    let shape = match obj
        .get("shape")
        .and_then(Value::as_str)
        .unwrap_or("Rectangle")
        .to_ascii_lowercase()
        .as_str()
    {
        "ellipse" => HotspotShape::Ellipse,
        _ => HotspotShape::Rectangle,
    };
    let x = obj.get("x").and_then(Value::as_i64).unwrap_or(0) as i32;
    let y = obj.get("y").and_then(Value::as_i64).unwrap_or(0) as i32;
    let w = obj.get("width").and_then(Value::as_i64).unwrap_or(0) as u32;
    let h = obj.get("height").and_then(Value::as_i64).unwrap_or(0) as u32;
    let behavior = obj
        .get("behavior")
        .and_then(Value::as_str)
        .map(|s| s.to_string());
    Hotspot {
        shape,
        rect: common::Rect::new(x, y, w as i32, h as i32),
        behavior,
    }
}

fn parse_local_overrides(proto: &Prototype, value: Option<&Value>) -> Vec<(u16, usize)> {
    let mut out = Vec::new();
    let Some(obj) = value.and_then(Value::as_object) else {
        return out;
    };
    for (k, v) in obj {
        if let Some(expr_idx) = value_to_expr_index(v) {
            let key = normalize_var_name(k).to_ascii_lowercase();
            if let Some(var_id) = proto.variable_by_name.get(&key).copied() {
                out.push((var_id, expr_idx));
            }
        }
    }
    out
}

fn value_to_expr_index(v: &Value) -> Option<usize> {
    match v {
        Value::Number(n) => n.as_u64().map(|u| u as usize),
        Value::String(s) => s.parse::<usize>().ok(),
        _ => None,
    }
}

fn normalize_var_name(name: &str) -> String {
    let n = name.trim();
    if n.to_ascii_lowercase().starts_with("mascot.") {
        n.to_string()
    } else {
        format!("mascot.{n}")
    }
}

fn build_behaviors(proto: &mut Prototype, behaviors_json: &BehaviorsFile) -> Result<()> {
    proto.behaviors.clear();
    proto.behavior_by_name.clear();
    for (i, b) in behaviors_json.definitions.iter().enumerate() {
        let action = b
            .action
            .as_ref()
            .and_then(|name| proto.action_by_name.get(name).copied())
            .or_else(|| proto.action_by_name.get(&b.name).copied());
        let mut refs = Vec::new();
        for r in &b.next_behavior_list {
            if let Some(name) = r.name.as_ref() {
                if let Some(idx) = behaviors_json
                    .definitions
                    .iter()
                    .position(|x| x.name == *name)
                {
                    refs.push(BehaviorReference {
                        behavior: idx,
                        frequency: r.frequency.unwrap_or(0),
                        condition: None,
                    });
                }
            }
        }
        let behavior = Behavior {
            name: b.name.clone(),
            hidden: b.hidden.unwrap_or(b.is_conditioner.unwrap_or(false)),
            action,
            condition: b.condition,
            add_behaviors: b.next_behavior_list_add,
            next_behavior_list: refs,
            frequency: b.frequency.unwrap_or(0) as u32,
            is_condition: b.is_conditioner.unwrap_or(false),
        };
        proto.behavior_by_name.insert(b.name.clone(), i);
        proto.behaviors.push(behavior);
    }

    proto.root_behavior_list.clear();
    for r in &behaviors_json.root_behavior_list {
        if let Some(name) = r.name.as_ref() {
            if let Some(idx) = proto.behavior_by_name.get(name).copied() {
                proto.root_behavior_list.push(BehaviorReference {
                    behavior: idx,
                    frequency: r.frequency.unwrap_or(0),
                    condition: None,
                });
            }
        }
    }

    for r in &mut proto.root_behavior_list {
        if r.frequency > 1 {
            r.frequency /= 2;
        }
    }
    Ok(())
}

fn ensure_builtin_behaviors(proto: &mut Prototype) {
    // C loader sets fall/drag/thrown shortcuts if present. The Rust model does
    // not have these shortcut fields, but runtimes look them up by name.
    // If missing, synthesize minimal embedded actions+behaviors.
    ensure_simple_builtin(proto, "Fall", ActionType::Embedded, EmbeddedAction::Fall, 0);
    ensure_simple_builtin(
        proto,
        "Thrown",
        ActionType::Embedded,
        EmbeddedAction::Thrown,
        0,
    );
    ensure_simple_builtin(
        proto,
        "Dragged",
        ActionType::Embedded,
        EmbeddedAction::Drag,
        0,
    );
}

fn ensure_simple_builtin(
    proto: &mut Prototype,
    name: &str,
    kind: ActionType,
    embedded: EmbeddedAction,
    border_type: i32,
) {
    if proto.behavior_by_name.contains_key(name) {
        return;
    }
    let action_name = format!("__{name}");
    let action_idx = if let Some(idx) = proto.action_by_name.get(&action_name).copied() {
        idx
    } else {
        let idx = proto.actions.len();
        proto.actions.push(Action {
            name: action_name.clone(),
            looped: false,
            kind,
            embedded,
            content: Vec::new(),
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
        });
        proto.action_by_name.insert(action_name, idx);
        idx
    };
    let beh_idx = proto.behaviors.len();
    proto.behaviors.push(Behavior {
        name: name.to_string(),
        hidden: true,
        action: Some(action_idx),
        condition: None,
        add_behaviors: false,
        next_behavior_list: Vec::new(),
        frequency: 0,
        is_condition: false,
    });
    proto.behavior_by_name.insert(name.to_string(), beh_idx);
}

fn decode_hex(s: &str) -> Result<Vec<u8>> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if !clean.len().is_multiple_of(2) {
        bail!("hex string has odd length");
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    let bytes = clean.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = hex_nibble(bytes[i])?;
        let lo = hex_nibble(bytes[i + 1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => bail!("invalid hex byte {b}"),
    }
}

#[derive(Debug, Deserialize)]
struct Manifest {
    name: Option<String>,
    #[allow(dead_code)]
    version: Option<String>,
    display_name: Option<String>,
    programs: Option<String>,
    actions: Option<String>,
    behaviors: Option<String>,
    assets: Option<String>,
    icon: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ScriptsFile {
    #[serde(default)]
    programs: Vec<ProgramJson>,
}

#[derive(Debug, Deserialize)]
struct ProgramJson {
    #[serde(default)]
    name: Option<usize>,
    #[serde(default)]
    symtab_l: Vec<String>,
    #[serde(default)]
    symtab_g: Vec<String>,
    #[serde(default)]
    symtab_f: Vec<String>,
    #[serde(default)]
    instructions: String,
    #[serde(default = "default_true")]
    evaluate_once: bool,
}

fn default_true() -> bool {
    true
}

/// Equivalente a `version_to_i64` de `master_header.h`: 21 bits por componente.
fn parse_version(value: &str) -> Result<u64> {
    let mut parts = value.split('.');
    let mut out = 0u64;
    for (index, shift) in [(0, 42), (1, 21), (2, 0)] {
        let part = parts.next().context("version must be major.minor.patch")?;
        let number: u64 = part.parse().context("invalid version component")?;
        out |= (number & 0x1f_ffff) << shift;
        let _ = index;
    }
    if parts.next().is_some() {
        bail!("version must be major.minor.patch");
    }
    Ok(out)
}

#[derive(Debug, Deserialize, Clone)]
struct ActionJson {
    #[serde(default)]
    name: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    embedded_type: Option<String>,
    #[serde(default)]
    content: Vec<Value>,
    #[serde(default)]
    local_variables: HashMap<String, Value>,
    #[serde(rename = "loop", default)]
    r#loop: Option<bool>,
    #[serde(default)]
    condition: Option<usize>,
    #[serde(default)]
    border_type: Option<String>,
    #[serde(default)]
    target_behavior: Option<String>,
    #[serde(default)]
    born_behavior: Option<String>,
    #[serde(default)]
    select_behavior: Option<String>,
    #[serde(default)]
    affordance: Option<String>,
    #[serde(default)]
    transform_target: Option<String>,
    #[serde(default)]
    born_mascot: Option<String>,
    #[serde(default)]
    behavior: Option<String>,
    #[serde(default)]
    target_look: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct BehaviorsFile {
    #[serde(default)]
    definitions: Vec<BehaviorJson>,
    #[serde(default)]
    root_behavior_list: Vec<BehaviorRefJson>,
}

#[derive(Debug, Deserialize, Clone)]
struct BehaviorJson {
    #[serde(default)]
    name: String,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    next_behavior_list: Vec<BehaviorRefJson>,
    #[serde(default)]
    hidden: Option<bool>,
    #[serde(default)]
    condition: Option<usize>,
    #[serde(default)]
    is_conditioner: Option<bool>,
    #[serde(default = "default_true")]
    next_behavior_list_add: bool,
    #[serde(default)]
    frequency: Option<u64>,
}

#[derive(Debug, Deserialize, Clone)]
struct BehaviorRefJson {
    name: Option<String>,
    #[serde(default)]
    frequency: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Mascot;
    use std::io::Write;

    fn write_json(path: &Path, value: serde_json::Value) {
        let mut f = fs::File::create(path).unwrap();
        f.write_all(serde_json::to_string_pretty(&value).unwrap().as_bytes())
            .unwrap();
    }

    fn make_minimal_prototype(dir: &Path) {
        fs::create_dir_all(dir.join("assets")).unwrap();
        // Minimal QOI: 1x1 RGBA black opaque.
        let qoi = qoi::encode_to_vec([0u8, 0, 0, 255], 1, 1).unwrap();
        fs::write(dir.join("assets/test.qoi"), qoi).unwrap();

        write_json(
            &dir.join("manifest.json"),
            serde_json::json!({
                "name": "TestMascot",
                "version": "0.0.1",
                "display_name": "Test Mascot",
                "programs": "scripts.json",
                "actions": "actions.json",
                "behaviors": "behaviors.json",
                "assets": "assets"
            }),
        );
        write_json(
            &dir.join("scripts.json"),
            serde_json::json!({
                "programs": [
                    {"name":0,"symtab_l":["mascot.x"],"symtab_g":[],"symtab_f":[],"instructions":"0100","evaluate_once":true}
                ]
            }),
        );
        write_json(
            &dir.join("actions.json"),
            serde_json::json!([
                {
                    "name":"Stand",
                    "type":"Stay",
                    "loop":true,
                    "border_type":"Floor",
                    "content":[
                        {"type":"Animation","frames":[
                            {"image":"test.qoi","image_anchor_x":64,"image_anchor_y":125,"velocity_x":0,"velocity_y":0,"duration":40}
                        ],"hotspots":[]}
                    ],
                    "local_variables":{}
                },
                {"name":"FallAction","type":"Embedded","embedded_type":"Fall","loop":false,"content":[],"local_variables":{}},
                {"name":"DragAction","type":"Embedded","embedded_type":"Dragged","loop":false,"content":[],"local_variables":{}},
                {"name":"ThrowAction","type":"Embedded","embedded_type":"Thrown","loop":false,"content":[],"local_variables":{}}
            ]),
        );
        write_json(
            &dir.join("behaviors.json"),
            serde_json::json!({
                "definitions":[
                    {"name":"Stand","action":"Stand","hidden":false,"frequency":1,"next_behavior_list":[]},
                    {"name":"Fall","action":"FallAction","hidden":true,"frequency":0,"next_behavior_list":[]},
                    {"name":"Dragged","action":"DragAction","hidden":true,"frequency":0,"next_behavior_list":[]},
                    {"name":"Thrown","action":"ThrowAction","hidden":true,"frequency":0,"next_behavior_list":[]}
                ],
                "root_behavior_list":[{"name":"Stand","frequency":1}]
            }),
        );
    }

    #[test]
    fn load_directory_prototype() {
        let dir = std::env::temp_dir().join(format!("wl-mascot-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        make_minimal_prototype(&dir);
        let proto = load_prototype(&dir).unwrap();
        assert_eq!(proto.name, "TestMascot");
        assert_eq!(proto.display_name, "Test Mascot");
        assert!(proto.behavior_by_name.contains_key("Stand"));
        assert!(proto.behavior_by_name.contains_key("Fall"));
        assert!(proto.behavior_by_name.contains_key("Dragged"));
        assert!(proto.behavior_by_name.contains_key("Thrown"));
        assert!(!proto.animations.is_empty());
        // Como en el C, los anchors del JSON se niegan al cargarlos.
        assert_eq!(proto.animations[0].frames[0].anchor_x, -64);
        assert_eq!(proto.animations[0].frames[0].anchor_y, -125);
        // Regresión: el atlas debe resolverse al construir cada pose, no
        // después; si no, `Mascot::sprite()` devuelve `None` y la mascota
        // invocada nunca se ve.
        assert!(proto.animations[0].frames[0]
            .sprite
            .iter()
            .any(Option::is_some));
        assert_eq!(proto.expressions.len(), 1);
        assert_eq!(proto.variables.len(), LOCAL_VARIABLE_NAMES.len());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_wlpk_prototype() {
        let dir = std::env::temp_dir().join(format!("wl-mascot-wlpk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src = dir.join("src");
        make_minimal_prototype(&src);

        // Build WLPK file
        let mut tar_buf = Vec::new();
        {
            let mut tar = tar::Builder::new(&mut tar_buf);
            for name in [
                "manifest.json",
                "scripts.json",
                "actions.json",
                "behaviors.json",
            ] {
                let data = fs::read(src.join(name)).unwrap();
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, name, &data[..]).unwrap();
            }
            let qoi = fs::read(src.join("assets/test.qoi")).unwrap();
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Directory);
            h.set_size(0);
            h.set_mode(0o755);
            h.set_cksum();
            tar.append_data(&mut h, "assets/", std::io::empty())
                .unwrap();
            let mut h2 = tar::Header::new_gnu();
            h2.set_size(qoi.len() as u64);
            h2.set_mode(0o644);
            h2.set_cksum();
            tar.append_data(&mut h2, "assets/test.qoi", &qoi[..])
                .unwrap();
            tar.finish().unwrap();
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"WLPK");
        out.push(10);
        out.extend_from_slice(b"TestMascot");
        out.push(5);
        out.extend_from_slice(b"0.0.1");
        out.resize(512, 0);
        out.extend_from_slice(&tar_buf);
        let wlshm = dir.join("TestMascot.wlshm");
        fs::write(&wlshm, out).unwrap();

        let proto = load_prototype(&wlshm).unwrap();
        assert_eq!(proto.name, "TestMascot");
        assert!(proto.atlas.contains_key("test.qoi"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// El compositor sólo entrega clics dentro de la región de entrada; el
    /// original usa la caja de píxeles opacos (`_find_ireg`). Sin esto, un
    /// sprite con transparencia alrededor no recibe ningún clic.
    #[test]
    fn sprite_input_region_is_opaque_bounds() {
        let width = 8u32;
        let height = 8u32;
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        for y in 2..6u32 {
            for x in 1..7u32 {
                let i = ((y * width + x) * 4 + 3) as usize;
                rgba[i] = 255;
            }
        }
        let sprite = crate::model::Sprite::new(rgba, width, height);
        assert_eq!(sprite.input_region.x, 1);
        assert_eq!(sprite.input_region.y, 2);
        assert_eq!(sprite.input_region.width, 6);
        assert_eq!(sprite.input_region.height, 4);
    }

    #[test]
    fn right_facing_sprite_is_mirrored_lazily_and_shared() {
        let left = Arc::new(Sprite::new(vec![255, 0, 0, 255, 0, 0, 255, 255], 2, 1));
        let mut proto = Prototype::new("Mirror");
        proto.animations.push(Animation {
            condition: None,
            frames: vec![Pose {
                sprite: [Some(left), None],
                ..Pose::default()
            }],
            hotspots: Vec::new(),
        });
        let proto = Arc::new(proto);
        assert!(proto.animations[0].frames[0].sprite[1].is_none());

        let mut mascot = Mascot::new(proto.clone(), None, 0, 0, 0.0, 0.0, 1.0, 1.0, 1.0, true, 1);
        mascot.current_animation = Some(0);
        mascot.current_pose = Some(0);
        let right = mascot.sprite().unwrap();
        assert_eq!(&right.rgba[0..4], &[0, 0, 255, 255]);
        assert_eq!(&right.rgba[4..8], &[255, 0, 0, 255]);

        // Otra mascota con la misma imagen reutiliza el espejo ya creado.
        let mut other = Mascot::new(proto, None, 0, 0, 0.0, 0.0, 1.0, 1.0, 1.0, true, 1);
        other.current_animation = Some(0);
        other.current_pose = Some(0);
        assert!(Arc::ptr_eq(&right, &other.sprite().unwrap()));
    }

    #[test]
    fn reload_preserves_ids() {
        let dir = std::env::temp_dir().join(format!("wl-mascot-reload-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let pdir = dir.join("TestMascot");
        make_minimal_prototype(&pdir);

        let mut store = PrototypeStore::new(&dir);
        let n = reload_prototypes(&mut store);
        assert_eq!(n, 1);
        let id1 = store.get("TestMascot").unwrap().id;
        let n2 = reload_prototypes(&mut store);
        assert_eq!(n2, 1);
        let id2 = store.get("TestMascot").unwrap().id;
        assert_eq!(id1, id2);
        let _ = fs::remove_dir_all(&dir);
    }
}
