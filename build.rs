fn main() {
    if std::env::var("CARGO_FEATURE_GPU").is_ok() {
        let target = std::env::var("TARGET").unwrap_or_default();
        if target.contains("windows") && target.contains("msvc") {
            let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
            println!("cargo:rustc-link-search=native={manifest_dir}/vendor");
            println!("cargo:rerun-if-changed=vendor/OpenCL.lib");
        }
    }
}
