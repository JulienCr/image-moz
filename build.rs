fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "Image Moz");
        res.set("FileDescription", "Image Moz");
        res.compile().expect("failed to compile Windows resources");
    }
    // `winresource` is a host dependency: another host cannot embed the icon.
    #[cfg(not(windows))]
    println!("cargo:warning=host is not Windows, the icon and version resources are not embedded");
}
