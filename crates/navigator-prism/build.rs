//! Find the prism library and link it.
//!
//! Resolution order for the base directory:
//!   1. `PRISM_DIR` env var (must contain `include/prism.h` + a `dynamic`/`static` tree)
//!   2. Default: the prebuilt prism shipped with this crate at
//!      `<crate>/vendor/prism-windows-x64` — so a fresh clone builds with no
//!      external setup. Only the *dynamic* tree is vendored; for `--features
//!      static` you must point `PRISM_DIR` at a full distribution.
//!
//! Static linking is selected with `--features static`; otherwise the DLL
//! import lib is used and `prism.dll` is copied next to the final binary.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=PRISM_DIR");
    println!("cargo:rerun-if-changed=build.rs");

    if cfg!(not(target_os = "windows")) {
        panic!("navigator-prism currently targets Windows only");
    }

    let vendored = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vendor/prism-windows-x64");
    let base: PathBuf = env::var_os("PRISM_DIR")
        .map(PathBuf::from)
        .unwrap_or(vendored);

    let profile = env::var("PROFILE").unwrap_or_else(|_| "release".into());
    let flavor = if profile == "debug" {
        "debug"
    } else {
        "release"
    };

    let (lib_dir, link_kind): (PathBuf, &str) = if cfg!(feature = "static") {
        (base.join("static").join(flavor).join("lib"), "static")
    } else {
        (base.join("dynamic").join(flavor).join("lib"), "dylib")
    };

    if !lib_dir.join("prism.lib").is_file() {
        if cfg!(feature = "static") {
            panic!(
                "prism.lib not found under {} — the prism build vendored in this crate \
                 is dynamic-only. For `--features static`, set PRISM_DIR to a full prism \
                 distribution that contains the `static` tree.",
                lib_dir.display()
            );
        }
        panic!(
            "prism.lib not found under {} — set PRISM_DIR to a prism distribution \
             containing include/ + dynamic/<profile>/lib/prism.lib.",
            lib_dir.display()
        );
    }

    // Re-link and re-stage when the vendored prism itself changes — without
    // this a prism upgrade left the old prism.dll next to the binary.
    println!(
        "cargo:rerun-if-changed={}",
        lib_dir.join("prism.lib").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        base.join("dynamic")
            .join(flavor)
            .join("bin")
            .join("prism.dll")
            .display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        base.join("include").join("prism.h").display()
    );

    // The version the bindings were written against, read from the
    // distribution's own header so it cannot drift from the vendored DLL.
    // `Prism::init` compares it against the DLL that actually loaded.
    let version_h = base.join("include").join("prism_version.h");
    println!("cargo:rerun-if-changed={}", version_h.display());
    let version = fs::read_to_string(&version_h)
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|l| l.trim().strip_prefix("#define PRISM_VERSION_STRING"))
                .map(|v| v.trim().trim_matches('"').to_string())
        })
        .unwrap_or_else(|| panic!("PRISM_VERSION_STRING not found in {}", version_h.display()));
    println!("cargo:rustc-env=PRISM_VERSION_STRING={version}");

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib={link_kind}=prism");

    // For dynamic linking, stage prism.dll alongside the target binary so the
    // process can find it without touching PATH.
    if link_kind == "dylib" {
        let bin_src = base
            .join("dynamic")
            .join(flavor)
            .join("bin")
            .join("prism.dll");
        if bin_src.is_file() {
            if let Some(out_dir) = target_bin_dir() {
                let dst = out_dir.join("prism.dll");
                let _ = fs::create_dir_all(&out_dir);
                if let Err(e) = fs::copy(&bin_src, &dst) {
                    println!(
                        "cargo:warning=failed to copy prism.dll to {}: {e}",
                        dst.display()
                    );
                }
            }
        } else {
            println!("cargo:warning=prism.dll missing at {}", bin_src.display());
        }
    }
}

fn target_bin_dir() -> Option<PathBuf> {
    // OUT_DIR is target/<profile>/build/<crate>-<hash>/out on older cargo
    // and target/<profile>/build/<crate>/<hash>/out since cargo's newer
    // build-dir layout, so a fixed number of `parent()` hops lands in the
    // wrong place on one of them (it did: prism.dll went to
    // target/release/build/, the install script found none, and the
    // installed exe ran against a stale DLL). The profile directory is the
    // parent of the nearest ancestor named `build`, in both.
    let out_dir = PathBuf::from(env::var_os("OUT_DIR")?);
    let build = out_dir
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))?;
    build.parent().map(Path::to_path_buf)
}
