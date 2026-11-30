fn main() {
    // 只有带 gui 特性时才需要 tauri-build 生成权限 schema 和上下文。
    // 用环境变量而不是 #[cfg(feature)]，因为构建脚本不保证拿到特性的 cfg。
    if std::env::var_os("CARGO_FEATURE_GUI").is_some() {
        tauri_build::build()
    }
}
