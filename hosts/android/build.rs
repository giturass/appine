//! Builds libghostty-vt (static, with Zig) and vt.c, the terminal emulator of the app's tabs
//! (src/vt.rs), which also uses the Wuffs that libghostty-vt links. For a host other than Android
//! (where the crate is empty) it does nothing.
//!
//! The libghostty-vt source comes from scripts/fetch-ghostty
//! (target/ghostty/libghostty-vt-<version>, or APPINE_GHOSTTY_SRC), with the release's Zig
//! packages beside it (the same path with `-deps`), which `zig build --system` takes, so this build
//! needs no network. The Zig binary is `zig` on PATH or ZIG; the build finds the NDK through
//! ANDROID_NDK_HOME, which the Gradle task sets.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

const GHOSTTY: &str = "libghostty-vt-1.1.0";

fn main() {
    println!("cargo:rerun-if-changed=src/vt.c");
    println!("cargo:rerun-if-env-changed=APPINE_GHOSTTY_SRC");
    println!("cargo:rerun-if-env-changed=ZIG");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        return;
    }

    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    build_venus(&manifest);
    let src = env::var_os("APPINE_GHOSTTY_SRC").map_or_else(
        || manifest.join("../../target/ghostty").join(GHOSTTY),
        PathBuf::from,
    );
    assert!(
        src.join("build.zig").is_file(),
        "no libghostty-vt source at {}: run scripts/fetch-ghostty",
        src.display()
    );
    let mut deps = src.clone().into_os_string();
    deps.push("-deps");
    let deps = PathBuf::from(deps);
    assert!(
        deps.is_dir(),
        "no libghostty-vt packages at {}: run scripts/fetch-ghostty",
        deps.display()
    );
    // The release's version and its packages' hashes
    let lib_version = src.join("LIB_VERSION");
    let build_zon = src.join("build.zig.zon");
    println!("cargo:rerun-if-changed={}", lib_version.display());
    println!("cargo:rerun-if-changed={}", build_zon.display());

    let target = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "aarch64-linux-android",
        other => panic!("libghostty-vt: unsupported Android architecture {other:?}"),
    };
    let prefix = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("ghostty");
    let zig = env::var_os("ZIG").unwrap_or_else(|| "zig".into());
    let ghostty_lib = prefix.join("lib/libghostty-vt.a");
    let ghostty_hdr = prefix.join("include/ghostty/vt.h");
    let ghostty_stamp = prefix.join(".appine-zig-stamp");
    let expected_stamp = format!("{}\n{}\n{target}\n", zig.to_string_lossy(), src.display());
    let ghostty_inputs = [
        lib_version,
        build_zon,
        src.join("build.zig"),
        manifest.join("build.rs"),
    ];
    let ghostty_up_to_date = ghostty_hdr.is_file()
        && fs::read_to_string(&ghostty_stamp).ok().as_deref() == Some(expected_stamp.as_str())
        && is_up_to_date(&ghostty_lib, &ghostty_inputs);

    if !ghostty_up_to_date {
        // --system takes the packages from the release's dependency tarball and never fetches. The
        // global cache is the source's own, beside Zig's local cache in it (.zig-cache), so the
        // builds of every profile share it: one that holds a package's archive, as the user's
        // ~/.cache/zig may, crashes Zig 0.17's build with "reached unreachable code"
        // (PACKAGING-LIBGHOSTTY.md)
        let mut cmd = Command::new(&zig);
        cmd.current_dir(&src)
            .args([
                "build",
                "-Demit-lib-vt",
                "-Dcpu=baseline",
                "-Doptimize=ReleaseFast",
            ])
            .arg(format!("-Dtarget={target}"))
            .arg("--system")
            .arg(&deps)
            .arg("--prefix")
            .arg(&prefix)
            .env("ZIG_GLOBAL_CACHE_DIR", src.join(".zig-global-cache"))
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
        // libghostty-vt's build.zig runs git to detect Ghostty's app version even under -Demit-lib-vt.
        // When unpacked under target/ghostty/ inside Appine's repository, git walks up to Appine's
        // .git and panics on Appine release tags (e.g. v1.1.0-3) that do not match Ghostty's vX.Y.Z.
        if let Some(ceiling) = fs::canonicalize(&src)
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            cmd.env("GIT_CEILING_DIRECTORIES", ceiling);
        }
        let status = cmd
            .status()
            .unwrap_or_else(|e| panic!("cannot run {}: {e}", zig.to_string_lossy()));
        assert!(
            status.success(),
            "zig build of libghostty-vt failed: {status}"
        );
        let _ = fs::write(&ghostty_stamp, expected_stamp);
    }

    cc::Build::new()
        .file("src/vt.c")
        .include(prefix.join("include"))
        .include(wuffs(&src, &deps))
        .std("c11")
        .warnings(true)
        .extra_warnings(true)
        .compile("appine_vt");
    // After vt.c, which uses it
    println!(
        "cargo:rustc-link-search=native={}",
        prefix.join("lib").display()
    );
    println!("cargo:rustc-link-lib=static=ghostty-vt");
}

fn mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok()?.modified().ok()
}

fn is_up_to_date(output: &Path, inputs: &[PathBuf]) -> bool {
    let Some(out_mtime) = mtime(output) else {
        return false;
    };
    inputs
        .iter()
        .all(|input| mtime(input).is_some_and(|t| t <= out_mtime))
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

/// The directory of Wuffs's single-file C library among the release's Zig packages. libghostty-vt
/// links Wuffs for Kitty graphics, and vt.c decodes PNG images with it, so it compiles against
/// those declarations; the package is the one the source's `pkg/wuffs/build.zig.zon` names by hash.
fn wuffs(src: &Path, deps: &Path) -> PathBuf {
    let zon = src.join("pkg/wuffs/build.zig.zon");
    let text =
        fs::read_to_string(&zon).unwrap_or_else(|e| panic!("cannot read {}: {e}", zon.display()));
    let hash = text
        .split_once(".wuffs = .{")
        .and_then(|(_, dependency)| dependency.split_once(".hash = \""))
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(hash, _)| hash)
        .unwrap_or_else(|| panic!("no Wuffs package hash in {}", zon.display()));
    let dir = deps.join(hash).join("release/c");
    assert!(
        dir.join("wuffs-v0.4.c").is_file(),
        "no Wuffs at {}: run scripts/fetch-ghostty",
        dir.display()
    );
    dir
}

fn build_venus(manifest: &Path) {
    let gpu_dir = manifest.join("gpu");
    println!("cargo:rerun-if-changed=gpu");
    let mut gpu_files = Vec::new();
    collect_files(&gpu_dir, &mut gpu_files);
    gpu_files.sort();
    for file in &gpu_files {
        println!("cargo:rerun-if-changed={}", file.display());
    }

    let ndk = PathBuf::from(env::var_os("ANDROID_NDK_HOME").expect("Android NDK directory"));
    let bin = ndk.join("../../cmake/3.22.1/bin");
    let build = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("venus");
    let cmake = bin.join("cmake");
    let build_ninja = build.join("build.ninja");
    let cmake_stamp = build.join(".appine-cmake-stamp");
    let expected_cmake_stamp = format!("{}\n", ndk.display());
    let mut configure_inputs: Vec<PathBuf> = gpu_files
        .iter()
        .filter(|p| {
            p.file_name().is_some_and(|n| n == "CMakeLists.txt")
                || p.extension().is_some_and(|e| e == "patch")
        })
        .cloned()
        .collect();
    configure_inputs.push(manifest.join("build.rs"));
    let virgl_marker =
        manifest.join("../../target/virglrenderer/virglrenderer-1.3.0/src/venus/vkr_renderer.c");
    if virgl_marker.is_file() {
        configure_inputs.push(virgl_marker);
    }

    let needs_configure = fs::read_to_string(&cmake_stamp).ok().as_deref()
        != Some(expected_cmake_stamp.as_str())
        || !is_up_to_date(&build_ninja, &configure_inputs);
    if needs_configure {
        let status = Command::new(&cmake)
            .arg("-S")
            .arg(&gpu_dir)
            .arg("-B")
            .arg(&build)
            .args([
                "-G",
                "Ninja",
                "-DANDROID_ABI=arm64-v8a",
                "-DANDROID_PLATFORM=30",
                "-DCMAKE_BUILD_TYPE=Release",
            ])
            .arg(format!(
                "-DCMAKE_TOOLCHAIN_FILE={}",
                ndk.join("build/cmake/android.toolchain.cmake").display()
            ))
            .arg(format!(
                "-DCMAKE_MAKE_PROGRAM={}",
                bin.join("ninja").display()
            ))
            .status()
            .expect("install the Android SDK cmake;3.22.1 package");
        assert!(status.success(), "configuring the Venus decoder failed");
        let _ = fs::write(&cmake_stamp, expected_cmake_stamp);
    }

    let venus_lib = build.join("libappine_venus.a");
    let mut build_inputs = gpu_files;
    build_inputs.push(build_ninja);
    if needs_configure || !is_up_to_date(&venus_lib, &build_inputs) {
        assert!(
            Command::new(&cmake)
                .arg("--build")
                .arg(&build)
                .arg("--parallel")
                .arg(env::var("NUM_JOBS").unwrap_or_else(|_| "4".into()))
                .status()
                .unwrap()
                .success(),
            "building the Venus decoder failed"
        );
    }
    println!("cargo:rustc-link-search=native={}", build.display());
    for lib in [
        "static=appine_venus",
        "vulkan",
        "EGL",
        "GLESv3",
        "android",
        "aaudio",
        "log",
        "dl",
        "m",
    ] {
        println!("cargo:rustc-link-lib={lib}");
    }
}
