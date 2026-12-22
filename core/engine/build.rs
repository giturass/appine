//! Compiles the C engine (design doc §13.1: the engine is C17 + aarch64 assembly).

fn main() {
    let sources = [
        "src/c/atomic.c",
        "src/c/cpu.c",
        "src/c/dbt.c",
        "src/c/dbt_cache.c",
        "src/c/dbt_disk.c",
        "src/c/dbt_group.c",
        "src/c/dbt_loop.c",
        "src/c/dbt_routines.c",
        "src/c/dbt_trace.c",
        "src/c/dbt_translate.c",
        "src/c/features.c",
        "src/c/guard.c",
        "src/c/interp.c",
        "src/c/mmu.c",
        "src/c/native.c",
        "src/c/simd.c",
    ];
    let fp = build_fingerprint(&sources);

    cc::Build::new()
        .define(
            "APPINE_DBT_BUILD_FP_LO",
            format!("{:#x}ULL", fp as u64).as_str(),
        )
        .define(
            "APPINE_DBT_BUILD_FP_HI",
            format!("{:#x}ULL", fp >> 64).as_str(),
        )
        .files(sources)
        .include("include")
        .std("c17")
        .warnings(true)
        .extra_warnings(true)
        .warnings_into_errors(true)
        .compile("appine_engine");

    // Lets dependents' C code include the headers: the environment variable
    // DEP_APPINE_ENGINE_INCLUDE
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let include = std::path::Path::new(&manifest_dir).join("include");
    println!("cargo::metadata=include={}", include.display());
}

/// FNV-1a over length-prefixed paths and contents, in build order.
fn build_fingerprint(sources: &[&str]) -> u128 {
    let mut fp = 0x6c62272e07bb014262b821756295c58du128;
    for path in sources.iter().chain(&[
        "src/c/dbt_internal.h",
        "src/c/emit.h",
        "src/c/internal.h",
        "include/appine/engine.h",
    ]) {
        println!("cargo::rerun-if-changed={path}");
        let contents = std::fs::read(path)
            .unwrap_or_else(|error| panic!("cannot fingerprint {path}: {error}"));
        for field in [path.as_bytes(), &contents] {
            for byte in (field.len() as u64).to_le_bytes().iter().chain(field) {
                fp = (fp ^ u128::from(*byte)).wrapping_mul(0x1000000000000000000013b);
            }
        }
    }
    fp
}
