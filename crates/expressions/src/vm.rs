//! Máquina virtual de bytecode de expresiones, portada de `src/expressions.c`.
//!
//! La pila es de `f32`; las operaciones bit a bit convierten a `i32` antes de
//! aplicar el operador, como en el original. `STORE0..3` escriben bytes sueltos
//! en el float de la cima de la pila y `OP_PUSH` incrementa el puntero.

use std::f32::consts::PI;

/// Resultado de ejecutar un programa.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ExecutionResult {
    Ok(f32),
    Error,
}

/// Estado de ejecución, equivalente a `struct expression_vm_state`.
#[derive(Debug)]
pub struct Vm<'a> {
    pub bytecode: &'a [u8],
    /// Variables locales del mascot indexadas por `symtab_l`.
    pub locals: &'a [f32],
    /// Traducción de índice de `symtab_l` a índice en `locals`.
    pub local_map: &'a [u8],
    /// Valores globales (`math.*`, `mascot.count`, ...).
    pub globals: &'a [f32],
    /// Funciones externas invocables desde `CALL`.
    pub functions: &'a [fn(&mut Vm<'a>) -> bool],
    /// Un getter global puede empujar más de un valor (por ejemplo
    /// `mascot.anchor` empuja X e Y). `None` significa un valor por símbolo.
    global_widths: Option<&'a [u8]>,
    stack: [f32; 255],
    sp: usize,
    ip: usize,
}

impl<'a> Vm<'a> {
    pub fn new(
        bytecode: &'a [u8],
        locals: &'a [f32],
        local_map: &'a [u8],
        globals: &'a [f32],
        functions: &'a [fn(&mut Vm<'a>) -> bool],
    ) -> Self {
        Self::new_with_widths(bytecode, locals, local_map, globals, functions, None)
    }

    /// Igual que `new`, pero con getters globales que pueden empujar varios
    /// valores a la pila (`mascot.anchor`).
    pub fn new_with_widths(
        bytecode: &'a [u8],
        locals: &'a [f32],
        local_map: &'a [u8],
        globals: &'a [f32],
        functions: &'a [fn(&mut Vm<'a>) -> bool],
        global_widths: Option<&'a [u8]>,
    ) -> Self {
        let mut stack = [0.0f32; 255];
        stack[0] = 0.0;
        Self {
            bytecode,
            locals,
            local_map,
            globals,
            functions,
            global_widths,
            stack,
            sp: 1,
            ip: 0,
        }
    }

    /// Los dos valores superiores de la pila, tal como los consume una función
    /// `*.ison` del C (sin retirarlos todavía).
    pub fn anchor_pair(&self) -> Option<(f32, f32)> {
        if self.sp < 3 {
            return None;
        }
        Some((self.stack[self.sp - 2], self.stack[self.sp - 1]))
    }

    /// Reemplaza la pareja superior por un único resultado, como hacen las
    /// funciones `mascot.environment.*.ison` del original.
    pub fn collapse_pair(&mut self, value: f32) -> bool {
        if self.sp < 3 || self.sp >= 255 {
            return false;
        }
        self.stack[self.sp - 2] = value;
        self.sp -= 1;
        true
    }

    // El VM usa errores unitarios en todo su execute(); mantener la misma firma.
    #[allow(clippy::result_unit_err)]
    pub fn push(&mut self, value: f32) -> Result<(), ()> {
        if self.sp >= 255 {
            return Err(());
        }
        self.stack[self.sp] = value;
        self.sp += 1;
        Ok(())
    }

    fn pop_two(&mut self) -> Result<(f32, f32), ()> {
        if self.sp < 3 {
            return Err(());
        }
        let a = self.stack[self.sp - 2];
        let b = self.stack[self.sp - 1];
        self.stack[self.sp - 2] = 0.0;
        self.sp -= 1;
        Ok((a, b))
    }

    fn unary_top(&mut self) -> Result<f32, ()> {
        if self.sp < 2 {
            return Err(());
        }
        Ok(self.stack[self.sp - 1])
    }

    pub fn execute(&mut self) -> ExecutionResult {
        while self.ip + 1 < self.bytecode.len() {
            let opcode = self.bytecode[self.ip];
            let imm = self.bytecode[self.ip + 1];
            self.ip += 2;
            let outcome: Result<(), ()> = (|| match opcode {
                0x00 => Err(()),
                0x01 => {
                    if self.sp < 1 {
                        return Err(());
                    }
                    Ok(())
                }
                0x10 => {
                    let index = imm as usize;
                    let mapped = *self.local_map.get(index).ok_or(())? as usize;
                    let value = *self.locals.get(mapped).ok_or(())?;
                    self.push(value)
                }
                0x11 => {
                    let index = imm as usize;
                    let width = self
                        .global_widths
                        .and_then(|widths| widths.get(index).copied())
                        .unwrap_or(1)
                        .max(1) as usize;
                    let globals = self.globals;
                    for value in globals.get(index..index + width).ok_or(())? {
                        self.push(*value)?;
                    }
                    Ok(())
                }
                0x12..=0x15 => {
                    if self.sp >= 255 {
                        return Err(());
                    }
                    let top = &mut self.stack[self.sp];
                    let bytes = top.to_ne_bytes();
                    let mut bytes = bytes;
                    bytes[(opcode - 0x12) as usize] = imm;
                    *top = f32::from_ne_bytes(bytes);
                    Ok(())
                }
                0x20..=0x25 => {
                    let (a, b) = self.pop_two()?;
                    let result = match opcode {
                        0x20 => a + b,
                        0x21 => a - b,
                        0x22 => a * b,
                        0x23 => a / b,
                        0x24 => a % b,
                        _ => a.powf(b),
                    };
                    self.stack[self.sp - 1] = result;
                    Ok(())
                }
                0x30 | 0x31 | 0x32 | 0x34 | 0x35 => {
                    let (a, b) = self.pop_two()?;
                    let (a, b) = (a as i32, b as i32);
                    let result = match opcode {
                        0x30 => a & b,
                        0x31 => a | b,
                        0x32 => a ^ b,
                        0x34 => a.wrapping_shl(b as u32),
                        _ => a.wrapping_shr(b as u32),
                    };
                    self.stack[self.sp - 1] = result as f32;
                    Ok(())
                }
                0x33 | 0x52 => {
                    let value = self.unary_top()?;
                    self.stack[self.sp - 1] = ((value as i32) == 0) as i32 as f32;
                    Ok(())
                }
                0x40..=0x45 => {
                    let (a, b) = self.pop_two()?;
                    let result = match opcode {
                        0x40 => a < b,
                        0x41 => a <= b,
                        0x42 => a > b,
                        0x43 => a >= b,
                        0x44 => a == b,
                        _ => a != b,
                    };
                    self.stack[self.sp - 1] = result as i32 as f32;
                    Ok(())
                }
                0x50 | 0x51 => {
                    let (a, b) = self.pop_two()?;
                    let result = match opcode {
                        0x50 => (a as i32) != 0 && (b as i32) != 0,
                        _ => (a as i32) != 0 || (b as i32) != 0,
                    };
                    self.stack[self.sp - 1] = result as i32 as f32;
                    Ok(())
                }
                0x60 | 0x61 => {
                    let value = self.unary_top()?;
                    let take = if opcode == 0x60 {
                        (value as i32) == 0
                    } else {
                        (value as i32) != 0
                    };
                    if take {
                        let target = self.ip + imm as usize;
                        if target > self.bytecode.len() {
                            return Err(());
                        }
                        self.ip = target;
                    }
                    Ok(())
                }
                0x62 => {
                    let target = self.ip + imm as usize;
                    if target > self.bytecode.len() {
                        return Err(());
                    }
                    self.ip = target;
                    Ok(())
                }
                0x70 => {
                    let function = *self.functions.get(imm as usize).ok_or(())?;
                    if function(self) {
                        Ok(())
                    } else {
                        Err(())
                    }
                }
                0x80 => {
                    if self.sp >= 255 {
                        return Err(());
                    }
                    self.sp += 1;
                    Ok(())
                }
                _ => Err(()),
            })();
            if outcome.is_err() {
                return ExecutionResult::Error;
            }
            if opcode == 0x01 {
                return ExecutionResult::Ok(self.stack[self.sp - 1]);
            }
        }
        ExecutionResult::Error
    }
}

/// Tabla completa de símbolos globales/función del original
/// (`mascot_config_parser.c:globals_n_funcs`). Los índices de las funciones
/// están separados de los de los globales; `wl_actions` resuelve los nombres.
pub const GLOBAL_SYMBOL_COUNT: usize = 82;

/// Valores globales por índice de la tabla C. Las entradas que dependen del
/// entorno se rellenan en `wl_actions` y aquí quedan a cero.
pub fn math_globals() -> Vec<f32> {
    let mut values = vec![0.0f32; GLOBAL_SYMBOL_COUNT];
    values[0] = std::f32::consts::E;
    values[1] = std::f32::consts::LN_10;
    values[2] = std::f32::consts::LN_2;
    values[3] = std::f32::consts::LOG2_E;
    values[4] = std::f32::consts::LOG10_E;
    values[5] = PI;
    values[6] = std::f32::consts::FRAC_1_SQRT_2;
    values[7] = std::f32::consts::SQRT_2;
    values
}

macro_rules! unary_math {
    ($name:ident, $op:expr) => {
        fn $name(vm: &mut Vm<'_>) -> bool {
            if vm.sp >= 255 || vm.sp < 2 {
                return false;
            }
            let value = vm.stack[vm.sp - 1];
            vm.stack[vm.sp - 1] = $op(value);
            true
        }
    };
}

unary_math!(math_abs, f32::abs);
unary_math!(math_acos, f32::acos);
unary_math!(math_acosh, f32::acosh);
unary_math!(math_asin, f32::asin);
unary_math!(math_asinh, f32::asinh);
unary_math!(math_atan, f32::atan);
unary_math!(math_atanh, f32::atanh);
unary_math!(math_cbrt, f32::cbrt);
unary_math!(math_ceil, f32::ceil);
unary_math!(math_cos, f32::cos);
unary_math!(math_cosh, f32::cosh);
unary_math!(math_exp, f32::exp);
unary_math!(math_expm1, f32::exp_m1);
unary_math!(math_floor, f32::floor);
unary_math!(math_fround, |v: f32| { v });
unary_math!(math_log, f32::ln);
unary_math!(math_log1p, f32::ln_1p);
unary_math!(math_log2, f32::log2);
unary_math!(math_log10, f32::log10);
unary_math!(math_round, f32::round);
unary_math!(math_sin, f32::sin);
unary_math!(math_sinh, f32::sinh);
unary_math!(math_sqrt, f32::sqrt);
unary_math!(math_tan, f32::tan);
unary_math!(math_tanh, f32::tanh);
unary_math!(math_trunc, f32::trunc);

fn math_sign(vm: &mut Vm<'_>) -> bool {
    if vm.sp >= 255 || vm.sp < 2 {
        return false;
    }
    let value = vm.stack[vm.sp - 1];
    vm.stack[vm.sp - 1] = if value > 0.0 {
        1.0
    } else if value < 0.0 {
        -1.0
    } else {
        0.0
    };
    true
}

fn math_clz32(vm: &mut Vm<'_>) -> bool {
    if vm.sp >= 255 || vm.sp < 2 {
        return false;
    }
    let value = vm.stack[vm.sp - 1] as u32;
    vm.stack[vm.sp - 1] = value.leading_zeros() as f32;
    true
}

fn binary_math(vm: &mut Vm<'_>, op: fn(f32, f32) -> f32) -> bool {
    if vm.sp < 3 || vm.sp >= 255 {
        return false;
    }
    let a = vm.stack[vm.sp - 2];
    let b = vm.stack[vm.sp - 1];
    vm.stack[vm.sp - 2] = op(a, b);
    vm.sp -= 1;
    true
}

fn math_max(vm: &mut Vm<'_>) -> bool {
    binary_math(vm, f32::max)
}
fn math_min(vm: &mut Vm<'_>) -> bool {
    binary_math(vm, f32::min)
}
fn math_pow(vm: &mut Vm<'_>) -> bool {
    binary_math(vm, f32::powf)
}

fn math_random(vm: &mut Vm<'_>) -> bool {
    if vm.sp >= 254 {
        return false;
    }
    // `drand48` devuelve [0,1); el valor se calcula en `wl_actions` para poder
    // usar una fuente propria, aquí se usa una aproximación determinista.
    let value = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as f32 / 1_000_000_000.0)
        .unwrap_or(0.0);
    vm.stack[vm.sp] = value;
    vm.sp += 1;
    true
}

/// Funciones en el orden del `symtab_f` del original. Las funciones de entorno
/// se añaden en `wl_actions`, que conoce la salida y las mascotas activas.
pub fn math_functions() -> [fn(&mut Vm<'_>) -> bool; 32] {
    [
        math_abs,
        math_acos,
        math_acosh,
        math_asin,
        math_asinh,
        math_atan,
        math_atanh,
        math_cbrt,
        math_ceil,
        math_clz32,
        math_cos,
        math_cosh,
        math_exp,
        math_expm1,
        math_floor,
        math_fround,
        math_log,
        math_log1p,
        math_log2,
        math_log10,
        math_max,
        math_min,
        math_pow,
        math_random,
        math_round,
        math_sign,
        math_sin,
        math_sinh,
        math_sqrt,
        math_tan,
        math_tanh,
        math_trunc,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_and_add() {
        // STORE(1), STORE(2), ADD, RET en el formato del compilador.
        let bytecode = [
            0x12, 0x00, 0x13, 0x00, 0x14, 0x80, 0x15, 0x3f, 0x80, 0x00, 0x12, 0x00, 0x13, 0x00,
            0x14, 0x00, 0x15, 0x40, 0x80, 0x00, 0x20, 0x00, 0x01, 0x00,
        ];
        let locals = [];
        let map = [];
        let globals = [];
        let functions = [];
        let mut vm = Vm::new(&bytecode, &locals, &map, &globals, &functions);
        assert_eq!(vm.execute(), ExecutionResult::Ok(3.0));
    }
}
