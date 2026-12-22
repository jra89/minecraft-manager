//! Build script.
//!
//! When building for a Windows target, embeds the application icon
//! (`assets/icon/icon.ico`) and file version metadata into the
//! executable.
//!
//! - **On a Windows host**, `winres` drives the SDK's `rc.exe` and does
//!   everything itself.
//! - **Cross-compiling from Linux/macOS** (GNU targets), winres's
//!   `compile()` wraps the resource object in a static archive and
//!   links it with a plain `static=resource`; the GNU linker then
//!   drops the object as "unused" (it defines no symbols), so the
//!   resource silently ends up missing from the exe. Instead we use
//!   `winres` only to generate the `.rc` file, compile it with the
//!   mingw-w64 cross `windres` (e.g. from Debian's
//!   `binutils-mingw-w64-x86-64`) and link the resulting object
//!   directly, so the resource is always included.
//!
//! Build scripts always run on the host, so the target is checked via
//! the `TARGET` environment variable (not `cfg!`, which would reflect
//! the host OS). For non-Windows targets the script does nothing: the
//! resource object cannot be linked into ELF/Mach-O binaries, and the
//! window icon still works at runtime (see `window_icon` in `main.rs`).

use std::path::Path;
use std::process::Command;

/// Look for the first of `candidates` on `PATH`.
fn find_tool(candidates: &[&str]) -> Option<String> {
    let path_var = std::env::var("PATH").ok()?;
    for dir in path_var.split(':') {
        for cand in candidates {
            let full = Path::new(dir).join(cand);
            if full.is_file() {
                return Some(full.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("windows") {
        return;
    }

    let mut res = winres::WindowsResource::new();
    res.set_icon("assets/icon/icon.ico");
    res.set("ProductName", "MC Manager");
    res.set("FileDescription", "Minecraft server & mod manager");
    res.set("InternalName", "mc-manager");
    res.set("OriginalFilename", "mc-manager.exe");
    res.set("LegalCopyright", "MC Manager");
    res.set("Comments", "Minecraft server & mod manager (eframe/egui)");

    // 0.1.0.0 (MAJOR << 48 | MINOR << 32 | PATCH << 16 | BUILD)
    let version = 1u64 << 32;
    res.set_version_info(winres::VersionInfo::FILEVERSION, version);
    res.set_version_info(winres::VersionInfo::PRODUCTVERSION, version);
    res.set_version_info(winres::VersionInfo::FILEOS, 0x0004_0004); // Windows NT
    res.set_version_info(winres::VersionInfo::FILETYPE, 1); // EXE

    if target_os_windows_host() {
        res.compile()
            .expect("failed to compile Windows resources (icon.ico?)");
        return;
    }

    // Cross-compiling from a non-Windows host: mingw-w64 tools are
    // required (e.g. Debian/Ubuntu `binutils-mingw-w64-x86-64`).
    let out_dir = std::env::var("OUT_DIR").unwrap();
    let rc_path = format!("{out_dir}/resource.rc");
    res.write_resource_file(&rc_path)
        .expect("failed to write resource.rc");

    let windres = find_tool(&["x86_64-w64-mingw32-windres", "windres"]).unwrap_or_else(|| {
        panic!("windres not found on PATH — install the mingw-w64 cross binutils (e.g. `binutils-mingw-w64-x86-64`) to cross-build for Windows")
    });
    let obj = format!("{out_dir}/resource.o");

    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let status = Command::new(&windres)
        .arg("-I")
        .arg(&manifest)
        .arg(&rc_path)
        .arg(&obj)
        .status()
        .expect("failed to run windres");
    assert!(status.success(), "windres failed");

    // Link the object directly (not via a static archive): the GNU
    // linker would drop an archive member that defines no symbols, so
    // the resource would silently end up missing from the exe.
    println!("cargo:rustc-link-arg={obj}");
}

/// Build scripts run on the host; `cfg!` therefore reports the host OS.
#[cfg(target_os = "windows")]
fn target_os_windows_host() -> bool {
    true
}

#[cfg(not(target_os = "windows"))]
fn target_os_windows_host() -> bool {
    false
}
