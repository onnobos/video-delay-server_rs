use std::env;
use std::path::PathBuf;
use std::process::Command;

fn parse_runtime_library_paths(json: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let Some(idx) = json.find("\"runtimeLibraryPaths\"") else {
        return paths;
    };
    let rest = &json[idx..];
    let Some(start) = rest.find('[') else {
        return paths;
    };
    let Some(end) = rest[start..].find(']') else {
        return paths;
    };
    let array_body = &rest[start + 1..start + end];
    for part in array_body.split('"').skip(1).step_by(2) {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            paths.push(trimmed.to_string());
        }
    }
    paths
}

fn main() {
    println!("cargo:rerun-if-changed=bridge/macos_capture.swift");
    println!("cargo:rerun-if-changed=bridge/macos_capture.h");
    println!("cargo:rerun-if-changed=Info.plist");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
        let obj_path = out_dir.join("macos_capture.o");
        let lib_path = out_dir.join("libmacos_capture.a");

        let swift_arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
            Ok("aarch64") => "arm64",
            Ok("x86_64") => "x86_64",
            other => panic!("Unsupported macOS target arch: {other:?}"),
        };
        let deploy_target = env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| "13.0".into());
        let target_triple = format!("{swift_arch}-apple-macosx{deploy_target}");

        let sdk_out = Command::new("xcrun")
            .args(["--show-sdk-path"])
            .output()
            .expect("Failed to locate macOS SDK via xcrun");
        assert!(sdk_out.status.success(), "xcrun --show-sdk-path failed");
        let sdk_path = String::from_utf8(sdk_out.stdout).unwrap().trim().to_string();

        let mod_cache = out_dir.join("swift-module-cache");
        let swift_tmp = out_dir.join("swift-tmp");
        let _ = std::fs::create_dir_all(&mod_cache);
        let _ = std::fs::create_dir_all(&swift_tmp);

        let status = Command::new("swiftc")
            .env("TMPDIR", &swift_tmp)
            .args([
                "-O",
                "-swift-version",
                "5",
                "-parse-as-library",
                "-emit-object",
                "-module-cache-path",
                mod_cache.to_str().unwrap(),
                "-target",
                &target_triple,
                "-sdk",
                &sdk_path,
                "-import-objc-header",
                "bridge/macos_capture.h",
                "-o",
                obj_path.to_str().unwrap(),
                "bridge/macos_capture.swift",
            ])
            .status()
            .expect("Failed to invoke swiftc — install CommandLineTools via `xcode-select --install`");
        assert!(status.success(), "swiftc compilation of macos_capture.swift failed");

        let ar_status = Command::new("ar")
            .args(["rcs", lib_path.to_str().unwrap(), obj_path.to_str().unwrap()])
            .status()
            .expect("Failed to run ar");
        assert!(ar_status.success(), "ar static archive creation failed");

        println!("cargo:rustc-link-search=native={sdk_path}/usr/lib/swift");

        let info_out = Command::new("swiftc")
            .args(["-target", &target_triple, "-print-target-info"])
            .output()
            .expect("Failed to run swiftc -print-target-info");
        if info_out.status.success() {
            let info_str = String::from_utf8_lossy(&info_out.stdout);
            for p in parse_runtime_library_paths(&info_str) {
                println!("cargo:rustc-link-search=native={p}");
                println!("cargo:rustc-link-arg=-Wl,-rpath,{p}");
            }
        }

        println!("cargo:rustc-link-search=native={}", out_dir.display());
        println!("cargo:rustc-link-lib=static=macos_capture");
        println!("cargo:rustc-link-lib=dylib=swiftCore");

        for fw in [
            "AVFoundation",
            "CoreMedia",
            "CoreVideo",
            "VideoToolbox",
            "Foundation",
            "CoreGraphics",
            "CoreImage",
            "Vision",
        ] {
            println!("cargo:rustc-link-lib=framework={fw}");
        }

        let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap();
        let plist_path = PathBuf::from(manifest_dir).join("Info.plist");
        println!(
            "cargo:rustc-link-arg=-Wl,-sectcreate,__TEXT,__info_plist,{}",
            plist_path.display()
        );
    }
}
