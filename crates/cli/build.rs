//! 带 `winfsp` 特性时，把 WinFsp 的 DLL 设成延迟加载：程序启动时不需要它，
//! 只有真正挂载、`filestore_winfsp::init()` 从 WinFsp 的安装目录加载之后才会用到。
//! 这样没装 WinFsp 的机器上，同一个程序照样能做除挂载以外的所有事。
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = std::env::var("TARGET").unwrap_or_default();
    if std::env::var_os("CARGO_FEATURE_WINFSP").is_none() || !target.ends_with("windows-msvc") {
        return;
    }
    let dll = if target.starts_with("x86_64") {
        "winfsp-x64.dll"
    } else if target.starts_with("aarch64") {
        "winfsp-a64.dll"
    } else {
        "winfsp-x86.dll"
    };
    println!("cargo:rustc-link-lib=delayimp");
    println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}");
}
