//! Embeds the app icon and version info into the Windows executable, so Explorer, the
//! taskbar and Start menu shortcuts show it. Does nothing on other systems.

use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=assets/swarmshare.ico");
    println!("cargo:rerun-if-env-changed=WINDRES");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let icon = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("manifest dir"))
        .join("assets")
        .join("swarmshare.ico");
    let version = env::var("CARGO_PKG_VERSION").expect("version");
    let nums: Vec<u32> = version
        .split(['.', '-'])
        .take(3)
        .map(|p| p.parse().unwrap_or(0))
        .collect();
    let (a, b, c) = (nums[0], nums[1], nums[2]);
    let rc = out.join("swarmshare.rc");
    std::fs::write(
        &rc,
        format!(
            r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {a},{b},{c},0
PRODUCTVERSION {a},{b},{c},0
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "onebusiness.ai"
      VALUE "FileDescription", "SwarmShare"
      VALUE "FileVersion", "{version}"
      VALUE "ProductName", "SwarmShare"
      VALUE "ProductVersion", "{version}"
      VALUE "OriginalFilename", "swarmshare.exe"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
            icon = icon.display().to_string().replace('\\', "/"),
        ),
    )
    .expect("write .rc");

    let ok = if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let res = out.join("swarmshare.res");
        let ok = Command::new("rc")
            .arg("/nologo")
            .arg("/fo")
            .arg(&res)
            .arg(&rc)
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            println!("cargo:rustc-link-arg-bins={}", res.display());
        }
        ok
    } else {
        let windres = env::var("WINDRES").unwrap_or_else(|_| {
            if cfg!(windows) {
                "windres".into()
            } else {
                let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
                format!("{arch}-w64-mingw32-windres")
            }
        });
        let obj = out.join("swarmshare-res.o");
        let ok = Command::new(&windres)
            .args(["-O", "coff", "-i"])
            .arg(&rc)
            .arg("-o")
            .arg(&obj)
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            println!("cargo:rustc-link-arg-bins={}", obj.display());
        }
        ok
    };
    if !ok {
        println!("cargo:warning=could not embed the Windows icon (resource compiler not found)");
    }
}
