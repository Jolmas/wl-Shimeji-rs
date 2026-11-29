//! Física de los mascot.
//!
//! Traducción directa de `src/physics.c` / `src/physics.h` del proyecto C.
//! Se conservan las máscaras de borde, la aritmética entera y los límites
//! inclusivos de los rectángulos.

/// Bordes de un rectángulo (equivalente a `enum border_type`).
pub mod border {
    pub const NONE: i32 = 0x0;
    pub const FLOOR: i32 = 0x1;
    pub const CEILING: i32 = 0x2;
    pub const LEFT: i32 = 0x4;
    pub const RIGHT: i32 = 0x8;
    pub const ANY: i32 = 0xffff_ffffu32 as i32;
}

use border::{CEILING, FLOOR, LEFT, RIGHT};

/// `COLLIDED(x)` de la cabecera C.
pub const COLLISION_MASK: i32 = 0xf;
/// `COLLISION_RESULT_OOB`: la colisión cruzó una caja `INNER_COLLISION`.
pub const COLLISION_RESULT_OOB: i32 = 0x20;
/// `COLLISION_OPT_NOCLAMP`: no redondear la posición de salida al entero.
pub const COLLISION_OPT_NOCLAMP: i32 = 0x40;

pub const INNER_COLLISION: i32 = 0x0;
pub const OUTER_COLLISION: i32 = 0x1;

/// Equivalente a `struct bounding_box`.
#[derive(Clone, Copy, Debug)]
pub struct BoundingBox {
    pub collision_type: i32,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// `COLLIDED(x)` de la cabecera C.
#[inline]
pub fn collided(x: i32) -> bool {
    (x & 0xf) != 0
}

/// `BORDER_TYPE(x)` de la cabecera C.
#[inline]
pub fn border_type(x: i32) -> i32 {
    x & 0xf
}

/// `BORDER_IS_WALL(x)` de la cabecera C.
#[inline]
pub fn border_is_wall(x: i32) -> bool {
    ((x & 0xf) & RIGHT) != 0 || ((x & 0xf) & LEFT) != 0
}

/// `MOVE_OOB(x)` de la cabecera C.
#[inline]
pub fn move_oob(x: i32) -> bool {
    (x & COLLISION_RESULT_OOB) != 0
}

/// `APPLY_MASK(x, mask)` de la cabecera C.
#[inline]
pub fn apply_mask(x: i32, mask: i32) -> i32 {
    x & !mask
}

#[inline]
fn right(b: &BoundingBox) -> i32 {
    b.x.wrapping_add(b.width)
}

#[inline]
fn bottom(b: &BoundingBox) -> i32 {
    b.y.wrapping_add(b.height)
}

#[inline]
fn point_in_box(b: &BoundingBox, px: i32, py: i32) -> bool {
    px >= b.x && px <= right(b) && py >= b.y && py <= bottom(b)
}

/// Comprueba si un punto está sobre algún borde de la caja.
///
/// `border_mask` indica los bordes que se deben ignorar.
pub fn check_collision_at(b: &BoundingBox, x: i32, y: i32, border_mask: i32) -> i32 {
    let mut borders = 0x0;

    if x != b.x && x != right(b) && y != b.y && y != bottom(b) {
        return borders;
    }

    if y == b.y && x >= b.x && x <= right(b) {
        borders |= CEILING;
    }
    if x == b.x && y >= b.y && y <= bottom(b) {
        borders |= LEFT;
    }
    if x == right(b) && y >= b.y && y <= bottom(b) {
        borders |= RIGHT;
    }
    if y == bottom(b) && x >= b.x && x <= right(b) {
        borders |= FLOOR;
    }

    borders & !border_mask
}

/// Comprueba el movimiento de `(sx, sy)` a `(tx, ty)` contra una caja.
///
/// Las coordenadas de salida son el punto de colisión redondeado, salvo que
/// se especifique `COLLISION_OPT_NOCLAMP` (en cuyo caso se copia el objetivo).
#[allow(unused_assignments)] // El C asigna `best_t` en cada rama, incluso cuando no se relee.
#[allow(clippy::too_many_arguments)] // Firma espejo de `check_movement_collision` en C.
pub fn check_movement_collision(
    b: &BoundingBox,
    sx: i32,
    sy: i32,
    tx: i32,
    ty: i32,
    border_mask: i32,
    out_x: &mut i32,
    out_y: &mut i32,
) -> i32 {
    let mut result = 0;

    *out_x = tx;
    *out_y = ty;

    let no_clamp = (border_mask & COLLISION_OPT_NOCLAMP) != 0;
    let mut exclude = border_mask & (FLOOR | CEILING | LEFT | RIGHT);

    if sy == b.y && ty == b.y {
        exclude |= CEILING;
    }
    if sy == bottom(b) && ty == bottom(b) {
        exclude |= FLOOR;
    }
    if sx == b.x && tx == b.x {
        exclude |= LEFT;
    }
    if sx == right(b) && tx == right(b) {
        exclude |= RIGHT;
    }

    let start_in = point_in_box(b, sx, sy);
    let target_in = point_in_box(b, tx, ty);

    // Reglas INNER vs OUTER.
    if b.collision_type == INNER_COLLISION {
        if !start_in || target_in {
            return 0;
        }
    } else if start_in || !target_in {
        return 0;
    }

    let dx = (tx as f64) - (sx as f64);
    let dy = (ty as f64) - (sy as f64);

    let mut best_t = 2.0;
    let mut hit_all = 0;
    let mut ix = tx as f64;
    let mut iy = ty as f64;

    // LEFT & RIGHT
    if dx != 0.0 {
        let bx = b.x as f64;
        let t = (bx - sx as f64) / dx;
        if t > 0.0 && t <= 1.0 {
            let y_at = sy as f64 + t * dy;
            if y_at >= b.y as f64 && y_at <= bottom(b) as f64 {
                if t < best_t - 1e-9 {
                    best_t = t;
                    hit_all = LEFT;
                    ix = bx;
                    iy = y_at;
                } else if (t - best_t).abs() < 1e-9 {
                    hit_all |= LEFT;
                }
            }
        }

        let bx = right(b) as f64;
        let t = (bx - sx as f64) / dx;
        if t > 0.0 && t <= 1.0 {
            let y_at = sy as f64 + t * dy;
            if y_at >= b.y as f64 && y_at <= bottom(b) as f64 {
                if t < best_t - 1e-9 {
                    best_t = t;
                    hit_all = RIGHT;
                    ix = bx;
                    iy = y_at;
                } else if (t - best_t).abs() < 1e-9 {
                    hit_all |= RIGHT;
                }
            }
        }
    }

    // CEILING & FLOOR
    if dy != 0.0 {
        let by = b.y as f64;
        let t = (by - sy as f64) / dy;
        if t > 0.0 && t <= 1.0 {
            let x_at = sx as f64 + t * dx;
            if x_at >= b.x as f64 && x_at <= right(b) as f64 {
                if t < best_t - 1e-9 {
                    best_t = t;
                    hit_all = CEILING;
                    ix = x_at;
                    iy = by;
                } else if (t - best_t).abs() < 1e-9 {
                    hit_all |= CEILING;
                }
            }
        }

        let by = bottom(b) as f64;
        let t = (by - sy as f64) / dy;
        if t > 0.0 && t <= 1.0 {
            let x_at = sx as f64 + t * dx;
            if x_at >= b.x as f64 && x_at <= right(b) as f64 {
                if t < best_t - 1e-9 {
                    best_t = t;
                    hit_all = FLOOR;
                    ix = x_at;
                    iy = by;
                } else if (t - best_t).abs() < 1e-9 {
                    hit_all |= FLOOR;
                }
            }
        }
    }

    // `lround`: mitad redondeada hacia fuera de cero, igual que f64::round.
    if !no_clamp {
        *out_x = ix.round() as i32;
        *out_y = iy.round() as i32;
    }

    if hit_all != 0 && b.collision_type == INNER_COLLISION {
        result |= COLLISION_RESULT_OOB;
    }

    result |= hit_all & !exclude;

    if b.collision_type == INNER_COLLISION && start_in && !target_in {
        result |= COLLISION_RESULT_OOB;
    }

    result
}

/// 1 si el punto está dentro de la caja (bordes incluidos), 0 si no.
pub fn is_inside(b: &BoundingBox, x: i32, y: i32) -> i32 {
    i32::from(x >= b.x && x <= right(b) && y >= b.y && y <= bottom(b))
}

/// 1 si el punto está fuera de la caja, 0 si no.
pub fn is_outside(b: &BoundingBox, x: i32, y: i32) -> i32 {
    i32::from(x < b.x || x > right(b) || y < b.y || y > bottom(b))
}

/// Proyecta `(x, y)` sobre el borde indicado.
///
/// El orden de las pruebas de bits es el del C original; por eso `ANY`
/// (`0xffff_ffff`, es decir `-1`) entra por la rama `LEFT`.
pub fn project_coords_to_border(
    b: &BoundingBox,
    x: i32,
    y: i32,
    border: i32,
    out_x: &mut i32,
    out_y: &mut i32,
) -> i32 {
    if border & LEFT != 0 {
        *out_x = b.x;
        *out_y = y;
    } else if border & RIGHT != 0 {
        *out_x = right(b);
        *out_y = y;
    } else if border & CEILING != 0 {
        *out_x = x;
        *out_y = b.y;
    } else if border & FLOOR != 0 {
        *out_x = x;
        *out_y = bottom(b);
    } else if border == border::ANY {
        if x < b.x {
            *out_x = b.x;
        } else if x > right(b) {
            *out_x = right(b);
        } else {
            *out_x = x;
        }

        if y < b.y {
            *out_y = b.y;
        } else if y > bottom(b) {
            *out_y = bottom(b);
        } else {
            *out_y = y;
        }
    } else {
        return -1;
    }

    0
}

/// Calcula la intersección de dos cajas (bordes exclusivos).
///
/// Devuelve 1 y escribe `x`, `y`, `width` y `height` en `out` si hay
/// intersección; `collision_type` no se modifica, como en el C original.
pub fn bounding_boxes_intersect(a: &BoundingBox, b: &BoundingBox, out: &mut BoundingBox) -> i32 {
    let x1 = if a.x > b.x { a.x } else { b.x };
    let y1 = if a.y > b.y { a.y } else { b.y };
    let x2 = if right(a) < right(b) {
        right(a)
    } else {
        right(b)
    };
    let y2 = if bottom(a) < bottom(b) {
        bottom(a)
    } else {
        bottom(b)
    };

    if x1 < x2 && y1 < y2 {
        out.x = x1;
        out.y = y1;
        out.width = x2.wrapping_sub(x1);
        out.height = y2.wrapping_sub(y1);
        return 1;
    }

    0
}

/// 1 si un borde de `a` toca `b`, filtrando los bordes de `border_mask`.
pub fn bounding_box_touches(a: &BoundingBox, b: &BoundingBox, border_mask: i32) -> i32 {
    let mut result = 0x0;

    if a.x == right(b) && a.y < bottom(b) && bottom(a) > b.y {
        result |= LEFT;
    } else if right(a) == b.x && a.y < bottom(b) && bottom(a) > b.y {
        result |= RIGHT;
    } else if a.y == bottom(b) && a.x < right(b) && right(a) > b.x {
        result |= CEILING;
    } else if bottom(a) == b.y && a.x < right(b) && right(a) > b.x {
        result |= FLOOR;
    }

    result & !border_mask
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_at(collision_type: i32, x: i32, y: i32, width: i32, height: i32) -> BoundingBox {
        BoundingBox {
            collision_type,
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn collision_at_detects_corners_and_respects_mask() {
        let b = box_at(OUTER_COLLISION, 10, 20, 30, 40);

        assert_eq!(check_collision_at(&b, 15, 25, 0), 0);
        assert_eq!(check_collision_at(&b, 10, 30, 0), LEFT);
        assert_eq!(check_collision_at(&b, 40, 30, 0), RIGHT);
        assert_eq!(check_collision_at(&b, 20, 20, 0), CEILING);
        assert_eq!(check_collision_at(&b, 20, 60, 0), FLOOR);
        assert_eq!(check_collision_at(&b, 10, 20, 0), LEFT | CEILING);
        assert_eq!(check_collision_at(&b, 40, 60, 0), RIGHT | FLOOR);
        assert_eq!(check_collision_at(&b, 10, 20, LEFT), CEILING);
    }

    #[test]
    fn inside_and_outside_are_inclusive_complements() {
        let b = box_at(OUTER_COLLISION, 0, 0, 10, 10);

        assert_eq!(is_inside(&b, 0, 0), 1);
        assert_eq!(is_inside(&b, 10, 10), 1);
        assert_eq!(is_inside(&b, 11, 5), 0);
        assert_eq!(is_outside(&b, 11, 5), 1);
        assert_eq!(is_outside(&b, 10, 10), 0);
    }

    #[test]
    fn outer_movement_hits_floor_and_clamps() {
        let b = box_at(OUTER_COLLISION, 0, 0, 10, 10);
        let (mut ox, mut oy) = (0, 0);
        let r = check_movement_collision(&b, 5, 15, 5, 5, 0, &mut ox, &mut oy);

        assert_eq!(r & 0xf, FLOOR);
        assert_eq!((ox, oy), (5, 10));
    }

    #[test]
    fn inner_movement_sets_oob_and_noclamp_keeps_target() {
        let b = box_at(INNER_COLLISION, 0, 0, 10, 10);
        let (mut ox, mut oy) = (0, 0);
        let r = check_movement_collision(&b, 5, 5, 15, 5, 0, &mut ox, &mut oy);

        assert_eq!(r, RIGHT | COLLISION_RESULT_OOB);
        assert_eq!((ox, oy), (10, 5));

        let (mut ox, mut oy) = (0, 0);
        let r = check_movement_collision(&b, 5, 5, 15, 5, COLLISION_OPT_NOCLAMP, &mut ox, &mut oy);
        assert_eq!(r, RIGHT | COLLISION_RESULT_OOB);
        assert_eq!((ox, oy), (15, 5));
    }

    #[test]
    fn movement_ignores_excluded_borders() {
        let b = box_at(OUTER_COLLISION, 0, 0, 10, 10);
        let (mut ox, mut oy) = (0, 0);
        let r = check_movement_collision(&b, 5, 15, 5, 5, FLOOR, &mut ox, &mut oy);

        // La máscara solo suprime el borde devuelto: el clamp sigue activo.
        assert_eq!(r, 0);
        assert_eq!((ox, oy), (5, 10));
    }

    #[test]
    fn movement_requires_crossing_from_outside_to_inside_or_vice_versa() {
        let outer = box_at(OUTER_COLLISION, 0, 0, 10, 10);
        let inner = box_at(INNER_COLLISION, 0, 0, 10, 10);
        let mut out = (0, 0);

        assert_eq!(
            check_movement_collision(&outer, 2, 2, 8, 8, 0, &mut out.0, &mut out.1),
            0
        );
        assert_eq!(
            check_movement_collision(&inner, -2, -2, -1, -1, 0, &mut out.0, &mut out.1),
            0
        );
    }

    #[test]
    fn projection_matches_c_bit_order() {
        let b = box_at(OUTER_COLLISION, 10, 20, 30, 40);
        let (mut ox, mut oy) = (0, 0);

        assert_eq!(
            project_coords_to_border(&b, 15, 25, LEFT, &mut ox, &mut oy),
            0
        );
        assert_eq!((ox, oy), (10, 25));
        assert_eq!(
            project_coords_to_border(&b, 15, 25, RIGHT, &mut ox, &mut oy),
            0
        );
        assert_eq!((ox, oy), (40, 25));
        assert_eq!(
            project_coords_to_border(&b, 15, 25, CEILING, &mut ox, &mut oy),
            0
        );
        assert_eq!((ox, oy), (15, 20));
        assert_eq!(
            project_coords_to_border(&b, 15, 25, FLOOR, &mut ox, &mut oy),
            0
        );
        assert_eq!((ox, oy), (15, 60));
        assert_eq!(
            project_coords_to_border(&b, 15, 25, border::NONE, &mut ox, &mut oy),
            -1
        );
        // En C, ANY = 0xffffffff tiene todos los bits puestos: la primera
        // rama (LEFT) gana antes de llegar al caso de recorte.
        assert_eq!(
            project_coords_to_border(&b, 15, 25, border::ANY, &mut ox, &mut oy),
            0
        );
        assert_eq!((ox, oy), (10, 25));
    }

    #[test]
    fn intersection_uses_strict_overlap_and_leaves_collision_type_untouched() {
        let a = box_at(OUTER_COLLISION, 0, 0, 10, 10);
        let b = box_at(INNER_COLLISION, 5, 5, 10, 10);
        let mut out = box_at(OUTER_COLLISION, -1, -1, -1, -1);

        assert_eq!(bounding_boxes_intersect(&a, &b, &mut out), 1);
        assert_eq!((out.x, out.y, out.width, out.height), (5, 5, 5, 5));
        assert_eq!(out.collision_type, OUTER_COLLISION);

        let touching = box_at(OUTER_COLLISION, 10, 0, 10, 10);
        assert_eq!(bounding_boxes_intersect(&a, &touching, &mut out), 0);
    }

    #[test]
    fn touches_uses_else_if_chain_and_mask() {
        let a = box_at(OUTER_COLLISION, 10, 2, 5, 5);
        let b = box_at(OUTER_COLLISION, 0, 0, 10, 10);

        assert_eq!(bounding_box_touches(&a, &b, 0), LEFT);
        assert_eq!(bounding_box_touches(&a, &b, LEFT), 0);

        let below = box_at(OUTER_COLLISION, 2, 10, 5, 5);
        assert_eq!(bounding_box_touches(&below, &b, 0), CEILING);
        let no_overlap = box_at(OUTER_COLLISION, 10, 20, 5, 5);
        assert_eq!(bounding_box_touches(&no_overlap, &b, 0), 0);
    }

    #[test]
    fn header_macros_are_preserved() {
        assert!(collided(LEFT | 0x20));
        assert!(!collided(COLLISION_RESULT_OOB));
        assert!(border_is_wall(LEFT));
        assert!(!border_is_wall(CEILING));
        assert_eq!(border_type(RIGHT | 0x40), RIGHT);
        assert!(move_oob(RIGHT | COLLISION_RESULT_OOB));
        assert_eq!(apply_mask(RIGHT | LEFT, LEFT), RIGHT);
    }
}
