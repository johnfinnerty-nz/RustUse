use std::env;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let uiaccess = env::var_os("CARGO_FEATURE_UIACCESS").is_some();
    let manifest_file = if uiaccess {
        manifest_dir.join("manifest").join("win-agentd.uiaccess.manifest")
    } else {
        manifest_dir.join("manifest").join("win-agentd.default.manifest")
    };

    println!("cargo:rerun-if-changed={}", manifest_file.display());
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", manifest_file.display());
        println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:NO");
    }
}
