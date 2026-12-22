//! Sets `cfg(uring)` where the `io-uring` dependency is built, the targets its table in
//! Cargo.toml names. Its bindings cover these Linux arches, others need its opt-in cfg.

const RING_ARCHES: [&str; 5] = ["x86_64", "aarch64", "riscv64", "loongarch64", "powerpc64"];

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(uring)");
    println!("cargo::rustc-check-cfg=cfg(kani)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let opted_in = std::env::var_os("CARGO_CFG_IO_URING_SKIP_ARCH_CHECK").is_some();
    if os == "linux" && (opted_in || RING_ARCHES.contains(&arch.as_str())) {
        println!("cargo::rustc-cfg=uring");
    }
}
