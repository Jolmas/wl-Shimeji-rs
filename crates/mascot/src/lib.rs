//! Mascotas, atlas y prototipos `.wlshm`.

pub mod atlas;
pub mod model;
pub mod parser;
pub mod store;

pub use atlas::load_atlas;
pub use parser::{load_prototype, reload_prototypes};
