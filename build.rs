//! Links what OttoSQL uses of DuckDB beside its own library, which libduckdb-sys links: its everyday
//! functions, JSON and time zones, each registered as the app starts to use DuckDB
//! (src/db/duckdb_driver/engine.rs).

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-env-changed=DUCKDB_LIB_DIR");
    let dir = std::env::var("DUCKDB_LIB_DIR").unwrap_or_default();
    let windows = std::env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|env| env == "msvc");
    let library = if windows { "duckdb_static.lib" } else { "libduckdb_static.a" };
    println!("cargo:rerun-if-changed={dir}/version");
    if !Path::new(&dir).join(library).is_file() {
        println!(
            "cargo::error=DuckDB's library isn't in {dir:?}. Run scripts/duckdb.sh once, then build again."
        );
        std::process::exit(1);
    }
    for piece in ["core_functions_extension", "json_extension", "icu_extension", "duckdb_loadable_extensions"]
    {
        println!("cargo:rustc-link-lib=static={piece}");
    }
    match std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default().as_str() {
        "macos" => println!("cargo:rustc-link-lib=dylib=c++"),
        // Last on the line: the release container's newer C++ parts are a static library beside the
        // system's, searched only for what's been asked for by then.
        "linux" => println!("cargo:rustc-link-arg=-lstdc++"),
        "windows" => {
            for system in ["ws2_32", "rstrtmgr", "bcrypt"] {
                println!("cargo:rustc-link-lib=dylib={system}");
            }
        }
        _ => {}
    }
}
