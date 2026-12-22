fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=BERTH_TARGET={target}");
    // Tests build a second version to update to.
    let version = std::env::var("BERTH_BUILD_VERSION")
        .unwrap_or_else(|_| std::env::var("CARGO_PKG_VERSION").unwrap_or_default());
    println!("cargo:rustc-env=BERTH_VERSION={version}");
    println!("cargo:rerun-if-env-changed=BERTH_BUILD_VERSION");
}
