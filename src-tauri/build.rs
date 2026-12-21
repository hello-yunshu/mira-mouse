// SPDX-License-Identifier: AGPL-3.0-or-later
fn main() {
    #[cfg(windows)]
    build_windows_tray_hdr();
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        build_tray_edr();
    }
    tauri_build::build();

    // 注入构建信息：Git commit 和构建日期
    let git_commit = std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=GIT_COMMIT={}", git_commit);

    let build_date = std::process::Command::new("git")
        .args(["log", "-1", "--format=%cd", "--date=short"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=BUILD_DATE={}", build_date);

    println!("cargo:rerun-if-changed=.git/HEAD");
}

fn build_tray_edr() {
    use std::{env, path::PathBuf, process::Command};

    let sources = ["src/tray/edr.m", "src/tray/panel.m"];
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let mut objects = Vec::new();
    let archive = out.join("libmira_tray_edr.a");
    let architecture = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86_64") => "x86_64",
        other => panic!("unsupported macOS architecture: {other:?}"),
    };
    for source in sources {
        println!("cargo:rerun-if-changed={source}");
        let object = out
            .join(PathBuf::from(source).file_stem().unwrap())
            .with_extension("o");
        let compiled = Command::new("xcrun")
            .args([
                "--sdk",
                "macosx",
                "clang",
                "-arch",
                architecture,
                "-fobjc-arc",
                "-mmacosx-version-min=13.3",
                "-c",
                source,
                "-o",
            ])
            .arg(&object)
            .status()
            .expect("launch clang for tray EDR");
        assert!(compiled.success(), "compile tray EDR");
        objects.push(object);
    }
    let archived = Command::new("xcrun")
        .args(["libtool", "-static", "-o"])
        .arg(&archive)
        .args(objects)
        .status()
        .expect("launch libtool for tray EDR");
    assert!(archived.success(), "archive tray EDR");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=mira_tray_edr");
    for framework in ["AppKit", "Metal", "MetalKit", "QuartzCore", "CoreGraphics"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
    // panel.m uses `@available(...)`, which clang lowers to
    // ___isPlatformVersionAtLeast from compiler-rt. rustc passes
    // -nodefaultlibs on macOS, so clang never adds libclang_rt.osx.a on its
    // own; release links then fail on that symbol. Link it explicitly.
    let runtime = Command::new("xcrun")
        .args([
            "--sdk",
            "macosx",
            "clang",
            "-arch",
            architecture,
            "--print-libgcc-file-name",
        ])
        .output()
        .expect("locate Apple compiler runtime");
    assert!(runtime.status.success(), "locate Apple compiler runtime");
    let runtime_path = String::from_utf8(runtime.stdout).expect("utf8 compiler runtime path");
    let runtime_path = runtime_path.trim();
    assert!(
        PathBuf::from(runtime_path).is_file(),
        "Apple compiler runtime missing: {runtime_path}"
    );
    println!("cargo:rustc-link-arg={runtime_path}");
}

#[cfg(windows)]
fn build_windows_tray_hdr() {
    let source = "src/tray/windows_hdr.cpp";
    cc::Build::new()
        .cpp(true)
        .flag_if_supported("/std:c++17")
        .file(source)
        .compile("mira_tray_windows_hdr");
    println!("cargo:rerun-if-changed={source}");
    for library in ["d3d11", "dxgi", "user32"] {
        println!("cargo:rustc-link-lib={library}");
    }
}
