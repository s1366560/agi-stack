//! Build script for `agistack-opensky-ui`: compiles macOS Objective-C inline
//! IME bridge (`src/platform/macos/input.m`) and embeds Win32 `VERSIONINFO`.

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "macos" {
        build_macos_ime_bridge();
    } else if target_os == "windows"
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        embed_windows_version_info();
    }
}

fn build_macos_ime_bridge() {
    const INPUT_M: &str = "src/platform/macos/input.m";
    const DEPLOY_TARGET: &str = "MACOSX_DEPLOYMENT_TARGET";
    println!("cargo:rerun-if-changed={INPUT_M}");
    println!("cargo:rerun-if-env-changed={DEPLOY_TARGET}");

    let mut build = cc::Build::new();
    if std::env::var_os(DEPLOY_TARGET).is_none() {
        build.env(DEPLOY_TARGET, "11.0");
    }
    build
        .flag("-fobjc-arc")
        .flag("-fblocks")
        .file(INPUT_M)
        .compile("opensky_macos_input");

    for framework in [
        "AppKit",
        "Foundation",
        "CoreGraphics",
        "CoreFoundation",
        "Carbon",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}

fn embed_windows_version_info() {
    #[cfg(windows)]
    {
        use std::path::PathBuf;
        use std::process::Command;

        println!("cargo:rerun-if-changed=build.rs");
        let parse_part = |name: &str| -> u16 {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(0)
        };
        let major = parse_part("CARGO_PKG_VERSION_MAJOR");
        let minor = parse_part("CARGO_PKG_VERSION_MINOR");
        let patch = parse_part("CARGO_PKG_VERSION_PATCH");
        let num_ver = format!("{major},{minor},{patch},0");
        let str_ver = format!("{major}.{minor}.{patch}.0");

        let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("missing OUT_DIR"));
        let rc_path = out_dir.join("agistack-opensky-ui.rc");
        let res_path = out_dir.join("agistack-opensky-ui.res");
        let rc_source = format!(
            "1 VERSIONINFO\n\
FILEVERSION {num_ver}\n\
PRODUCTVERSION {num_ver}\n\
FILEFLAGSMASK 0x3fL\n\
FILEFLAGS 0x0L\n\
FILEOS 0x40004L\n\
FILETYPE 0x1L\n\
FILESUBTYPE 0x0L\n\
BEGIN\n\
  BLOCK \"StringFileInfo\"\n\
  BEGIN\n\
    BLOCK \"040904B0\"\n\
    BEGIN\n\
      VALUE \"FileDescription\", \"AGI Stack OpenSky Native UI\\0\"\n\
      VALUE \"FileVersion\", \"{str_ver}\\0\"\n\
      VALUE \"InternalName\", \"agistack-opensky-ui\\0\"\n\
      VALUE \"LegalCopyright\", \"AGI Stack contributors (MIT)\\0\"\n\
      VALUE \"OriginalFilename\", \"agistack-opensky-ui.exe\\0\"\n\
      VALUE \"ProductName\", \"AGI Stack\\0\"\n\
      VALUE \"ProductVersion\", \"{str_ver}\\0\"\n\
    END\n\
  END\n\
  BLOCK \"VarFileInfo\"\n\
  BEGIN\n\
    VALUE \"Translation\", 0x0409, 1200\n\
  END\n\
END\n"
        );
        if std::fs::write(&rc_path, rc_source).is_ok() {
            let target = std::env::var("TARGET").unwrap_or_default();
            let mut cmd = cc::windows_registry::find(&target, "rc.exe")
                .unwrap_or_else(|| Command::new("rc.exe"));
            if let Ok(output) = cmd
                .arg("/nologo")
                .arg("/fo")
                .arg(&res_path)
                .arg(&rc_path)
                .output()
            {
                if output.status.success() {
                    println!(
                        "cargo:rustc-link-arg-bin=agistack-opensky-ui={}",
                        res_path.display()
                    );
                }
            }
        }
    }
}
