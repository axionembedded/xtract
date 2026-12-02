//! Select the linker memory map for the board chosen by feature.

use std::{env, fs, path::PathBuf};

fn main() {
    let memory: &[u8] = if env::var_os("CARGO_FEATURE_F411RE").is_some() {
        include_bytes!("memory/f411re.x")
    } else if env::var_os("CARGO_FEATURE_L031K6").is_some() {
        include_bytes!("memory/l031k6.x")
    } else if env::var_os("CARGO_FEATURE_H753ZI").is_some() {
        include_bytes!("memory/h753zi.x")
    } else {
        panic!("enable a board feature: f411re, l031k6 or h753zi (or use `cargo f411re` etc.)");
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("memory.x"), memory).unwrap();
    // cortex-m-rt's `device` feature (enabled by `uart`) includes device.x.
    // src/uart.rs defines the interrupt vectors itself, so it's empty.
    fs::write(out.join("device.x"), "").unwrap();
    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rerun-if-changed=memory");
}
