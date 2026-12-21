//! Embed the microphone purpose in the macOS command-line executable.

#![forbid(unsafe_code)]

use std::env;

fn main() -> Result<(), env::VarError> {
    println!("cargo::rerun-if-changed=Info.plist");
    if env::var("CARGO_CFG_TARGET_OS")? == "macos" {
        let directory = env::var("CARGO_MANIFEST_DIR")?;
        for arg in [
            "-sectcreate",
            "__TEXT",
            "__info_plist",
            &format!("{directory}/Info.plist"),
        ] {
            println!("cargo::rustc-link-arg-bin=orbe=-Xlinker");
            println!("cargo::rustc-link-arg-bin=orbe={arg}");
        }
    }
    Ok(())
}
