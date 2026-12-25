//! Lets the drivers of graphics cards see two numbers in `open-vmm`. See `main.rs`.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|kind| kind == "msvc") {
        for name in ["NvOptimusEnablement", "AmdPowerXpressRequestHighPerformance"] {
            println!("cargo::rustc-link-arg-bins=/EXPORT:{name},DATA");
        }
    }
}
