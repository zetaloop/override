#[path = "../../src/editor.rs"]
mod editor;

pub use editor::*;

pub mod sysroot {
    include!(concat!(env!("OUT_DIR"), "/sysroot.rs"));
}
