//! Embeds the icon, manifest and version info with mingw's windres, which
//! lives next to the dlltool the build needs anyway.
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("resources.o");
    let ok = Command::new("windres").args(["-I", "assets", "assets/findwren.rc", "-O", "coff", "-o"]).arg(&out).status();
    match ok {
        Ok(s) if s.success() => println!("cargo:rustc-link-arg-bins={}", out.display()),
        r => panic!("windres failed ({r:?}); put the mingw64 bin folder on PATH"),
    }
}
