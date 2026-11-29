//! Intérprete y compilador de expresiones de wl_shimeji.
//!
//! El daemon ejecuta el bytecode `(opcode, operando)` contenido en los
//! `scripts.json` de los prototipos; la CLI usa el compilador cuando convierte
//! mascotas de Shimeji-EE.

pub mod compiler;
pub mod vm;

pub use compiler::{compile_programs, Program};
