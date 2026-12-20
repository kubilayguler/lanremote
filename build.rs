// Copies the Cisco OpenH264 DLL from vendor/ next to the built executable.
use std::path::PathBuf;

const DLL: &str = "openh264-2.6.0-win64.dll";

fn main() {
    println!("cargo:rerun-if-changed=vendor/{DLL}");
    let src = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("vendor")
        .join(DLL);
    if !src.exists() {
        println!("cargo:warning=vendor/{DLL} missing; video mode needs it next to the exe");
        return;
    }
    // OUT_DIR = target/<profile>/build/<pkg>[-<hash>|/<hash>]/out -> target/<profile>
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let profile_dir = out
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(|p| p.parent());
    if let Some(dir) = profile_dir {
        if let Err(e) = std::fs::copy(&src, dir.join(DLL)) {
            println!("cargo:warning=copy {DLL}: {e}");
        }
    }
}
