// Embeds assets/icon.ico as the exe icon resource. Without a resource compiler the build continues without it.
// It also settles the version the program reports: `KCFITS_VERSION` when set, else the package version.
use std::path::{Path, PathBuf};
use std::process::Command;

#[allow(dead_code)]
#[path = "src/version.rs"]
mod version;

/// The version compiled in. A release build sets `KCFITS_VERSION` (no leading `v`); it may only
/// add a pre-release part to the version in `Cargo.toml`.
fn app_version() -> Result<String, String> {
    let package = std::env::var("CARGO_PKG_VERSION").map_err(|e| format!("CARGO_PKG_VERSION: {e}"))?;
    let chosen = std::env::var("KCFITS_VERSION").unwrap_or_else(|_| package.clone());
    let v = version::Version::parse(&chosen)
        .ok_or(format!("version {chosen:?} is not X.Y.Z, X.Y.Z-beta.N or X.Y.Z-beta.N.alpha.M"))?;
    if v.core() != package {
        return Err(format!("KCFITS_VERSION {chosen} does not match version {package} in Cargo.toml"));
    }
    Ok(chosen)
}

/// Directory holding windres: PATH first, then the per-user WinLibs install.
fn find_windres() -> Option<PathBuf> {
    let on_path = std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).find(|d| d.join("windres.exe").is_file()));
    if on_path.is_some() {
        return on_path;
    }
    let packages = Path::new(&std::env::var_os("LOCALAPPDATA")?).join("Microsoft/WinGet/Packages");
    std::fs::read_dir(packages)
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("WinLibs"))
        .map(|e| e.path().join("mingw64/bin"))
        .find(|d| d.join("windres.exe").is_file())
}

/// windres output format and COFF machine number for the target architecture.
fn target_format(arch: &str) -> Option<(&'static str, u16)> {
    match arch {
        "x86_64" => Some(("pe-x86-64", 0x8664)),
        "x86" => Some(("pe-i386", 0x14c)),
        _ => None,
    }
}

/// Compiles the icon resource into an object for the target; any failure is reported and the
/// build goes on without the icon.
fn icon_object() -> Result<PathBuf, String> {
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let (format, machine) = target_format(&arch).ok_or(format!("no windres format for target {arch}"))?;
    let bin = find_windres().ok_or("windres not found")?;
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").ok_or("CARGO_MANIFEST_DIR unset")?);
    let out = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("OUT_DIR unset")?);
    let icon = manifest.join("assets/icon.ico").to_string_lossy().replace('\\', "/");
    let rc = out.join("icon.rc");
    let obj = out.join("icon.o");
    std::fs::write(&rc, format!("1 ICON \"{icon}\"\n")).map_err(|e| e.to_string())?;
    // windres runs gcc as its preprocessor, so its directory must be on PATH.
    let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())))
        .map_err(|e| e.to_string())?;
    let status = Command::new(bin.join("windres.exe"))
        .env("PATH", path)
        .args(["-O", "coff", "--target", format, "-i"])
        .arg(&rc)
        .arg("-o")
        .arg(&obj)
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("windres failed ({status})"));
    }
    // A windres that ignored --target would make the link fail: check the COFF machine field.
    let head = std::fs::read(&obj).map_err(|e| e.to_string())?;
    if head.get(..2) != Some(&machine.to_le_bytes()[..]) {
        return Err(format!("windres made an object for another machine than {format}"));
    }
    Ok(obj)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=src/version.rs");
    println!("cargo:rerun-if-env-changed=KCFITS_VERSION");
    match app_version() {
        Ok(v) => println!("cargo:rustc-env=KCFITS_VERSION={v}"),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    match icon_object() {
        Ok(obj) => println!("cargo:rustc-link-arg-bins={}", obj.display()),
        Err(e) => println!("cargo:warning={e}; building without the exe icon"),
    }
}
