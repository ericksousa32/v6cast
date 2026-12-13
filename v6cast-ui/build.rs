//! Windows: puts the v6cast icon and the program's name and version into
//! `v6cast.exe` (Explorer, the task bar and Task Manager show them). The
//! window loads the same icon from the resources (`src/shell.rs`).
//!
//! The resource script is written here, with the icon's absolute path, so
//! the resource compiler finds it wherever it runs from: `rc.exe` from the
//! Windows SDK with MSVC, `windres` with the GNU toolchain.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // CI sets it, so a build without the icon fails there.
    println!("cargo:rerun-if-env-changed=V6CAST_REQUIRE_ICON");
    println!("cargo:rerun-if-changed=assets/icon/v6cast.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest.join("assets").join("icon").join("v6cast.ico");
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    let numbers: Vec<u16> = version
        .split(|c: char| !c.is_ascii_digit())
        .take(3)
        .map(|n| n.parse().unwrap_or(0))
        .collect();
    let [major, minor, patch] = [0, 1, 2].map(|i| numbers.get(i).copied().unwrap_or(0));
    // FILEOS 0x40004: Windows NT; FILETYPE 0x1: an application.
    let script = format!(
        r#"1 ICON "{icon}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "v6cast"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "v6cast"
      VALUE "OriginalFilename", "v6cast.exe"
      VALUE "ProductName", "v6cast"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = icon.display().to_string().replace('\\', "\\\\"),
    );
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("v6cast.rc");
    fs::write(&out, script).unwrap();
    match embed_resource::compile(&out, embed_resource::NONE) {
        embed_resource::CompilationResult::NotAttempted(why) => {
            if env::var_os("V6CAST_REQUIRE_ICON").is_some() {
                panic!("v6cast.exe is built without its icon: no resource compiler ({why})");
            }
            println!(
                "cargo:warning=v6cast.exe is built without its icon: no resource compiler ({why})"
            );
        }
        embed_resource::CompilationResult::Failed(why) => {
            panic!("cannot compile v6cast.exe's resources: {why}")
        }
        _ => {}
    }
}
