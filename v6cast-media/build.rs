//! Warns when openh264, the software H.264 encoder, is about to be built
//! without its SIMD assembly. Its build needs `nasm` for that and quietly
//! leaves the assembly out when `nasm` is missing, which makes the encoder
//! about three times slower: a share on the processor then falls from 1080p
//! to 720p (see docs/development.md, "Install the tools").

use std::env;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=NASM");
    println!("cargo:rerun-if-env-changed=OPENH264_NO_ASM");

    // openh264 only has nasm assembly for x86 and x86_64.
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if arch != "x86_64" && arch != "x86" {
        return;
    }
    if env::var_os("OPENH264_NO_ASM").is_some() {
        println!(
            "cargo:warning=OPENH264_NO_ASM is set: openh264 (the software video encoder) is \
             built without its SIMD routines and is about 3 times slower"
        );
        return;
    }
    // The same lookup as openh264's build: $NASM, else `nasm` on the PATH.
    let nasm = env::var_os("NASM").unwrap_or_else(|| "nasm".into());
    let found = Command::new(&nasm)
        .arg("-v")
        .output()
        .is_ok_and(|out| out.status.success());
    if !found {
        println!(
            "cargo:warning=nasm was not found: openh264 (the software video encoder) is built \
             without its SIMD routines and is about 3 times slower. Install nasm (Fedora: sudo \
             dnf install nasm; Windows: winget install NASM.NASM, then add it to the PATH), run \
             `cargo clean -p openh264-sys2 -p v6cast-media` and build again"
        );
    }
}
