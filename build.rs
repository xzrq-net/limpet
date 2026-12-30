use std::{env, path::PathBuf};

fn main() {
    let vt = pkg_config::Config::new().atleast_version("1.0").probe("libghostty-vt").expect("find libghostty-vt 1.0");
    let bindings = bindgen::Builder::default()
        .header_contents("vt.h", "#include <ghostty/vt.h>")
        .clang_args(vt.include_paths.iter().map(|p| format!("-I{}", p.display())))
        .allowlist_function("ghostty_.*")
        .allowlist_type("Ghostty.*")
        .allowlist_var("GHOSTTY_.*")
        .prepend_enum_name(false)
        .derive_default(true)
        .layout_tests(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()
        .expect("generate libghostty-vt bindings");

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    bindings.write_to_file(out.join("vt.rs")).expect("write libghostty-vt bindings");
}
