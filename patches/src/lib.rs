#[path = "../../src/editor.rs"]
mod editor;

pub use editor::*;

mod stdlib {
    include!(concat!(env!("OUT_DIR"), "/stdlib.rs"));
}
pub mod sysroot {
    include!(concat!(env!("OUT_DIR"), "/sysroot.rs"));
}
