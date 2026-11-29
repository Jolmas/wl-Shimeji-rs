//! Carga de atlas de sprites QOI.

use crate::model::Sprite;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Carga todos los sprites `.qoi` bajo `root/asset_dir`.
///
/// Las claves del mapa son rutas relativas al directorio de assets, usando `/`
/// como separador, p. ej. `shime1.png.qoi` o `img/shime1.qoi` según el
/// empaquetado del prototipo.
pub fn load_atlas(root: &Path, asset_dir: &str) -> Result<HashMap<String, Arc<Sprite>>> {
    let dir = root.join(asset_dir);
    if !dir.exists() {
        // Algunos prototipos no tienen assets; devolver vacío en vez de fallar
        // solo si el directorio simplemente no existe.
        return Ok(HashMap::new());
    }
    let mut out = HashMap::new();
    let mut files = Vec::new();
    collect_qoi_files(&dir, &dir, &mut files)?;
    files.sort();
    for rel in files {
        let full = dir.join(&rel);
        let sprite = load_qoi_sprite(&full)
            .with_context(|| format!("Failed to decode QOI sprite {}", full.display()))?;
        let key = rel.to_string_lossy().replace('\\', "/");
        out.insert(key, Arc::new(sprite));
    }
    Ok(out)
}

fn collect_qoi_files(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_qoi_files(base, &path, out)?;
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("qoi"))
            .unwrap_or(false)
        {
            let rel = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
            out.push(rel);
        }
    }
    Ok(())
}

fn load_qoi_sprite(path: &Path) -> Result<Sprite> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let (header, rgba) = qoi::decode_to_vec(&bytes).context("qoi decode")?;
    Ok(Sprite::new(rgba, header.width, header.height))
}

/// Crea una copia reflejada horizontalmente de un sprite RGBA.
pub fn mirror_sprite(sprite: &Sprite) -> Sprite {
    let w = sprite.width as usize;
    let h = sprite.height as usize;
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let src = (y * w + x) * 4;
            let dst = (y * w + (w - 1 - x)) * 4;
            out[dst..dst + 4].copy_from_slice(&sprite.rgba[src..src + 4]);
        }
    }
    Sprite::new(out, sprite.width, sprite.height)
}
