//! Windows: puts the v6cast icon into the `host` and `view` programs
//! (`examples/`), as `v6cast-ui/build.rs` does for `v6cast.exe`.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // CI sets it, so a build without the icon fails there.
    println!("cargo:rerun-if-env-changed=V6CAST_REQUIRE_ICON");
    println!("cargo:rerun-if-changed=../v6cast-ui/assets/icon/v6cast.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest
        .join("..")
        .join("v6cast-ui")
        .join("assets")
        .join("icon")
        .join("v6cast.ico");
    let script = format!(
        "1 ICON \"{}\"\n",
        icon.display().to_string().replace('\\', "\\\\")
    );
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("v6cast-tools.rc");
    fs::write(&out, script).unwrap();
    match embed_resource::compile_for_examples(&out, embed_resource::NONE) {
        embed_resource::CompilationResult::NotAttempted(why) => {
            if env::var_os("V6CAST_REQUIRE_ICON").is_some() {
                panic!("the host and view programs are built without their icon: no resource compiler ({why})");
            }
            println!("cargo:warning=the host and view programs are built without their icon: no resource compiler ({why})");
        }
        embed_resource::CompilationResult::Failed(why) => {
            panic!("cannot compile the host and view programs' resources: {why}")
        }
        _ => {}
    }
}
