fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        // The CLI and MCP share this executable. Unoptimized command dispatch
        // can exhaust MSVC's default main-thread stack before either writes a
        // response. Match the desktop app's 8 MiB reserve.
        println!("cargo:rustc-link-arg-bin=broscribe=/STACK:8388608");
    }
}
