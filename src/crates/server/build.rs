fn main() {
    #[cfg(windows)]
    {
        let icon = "../../../assets/branding/foldvia.ico";
        println!("cargo:rerun-if-changed={icon}");
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon(icon);
        resource.set("ProductName", "Foldvia 折距");
        resource.set("FileDescription", "Foldvia 折距 服务端");
        resource.set("OriginalFilename", "foldvia-server.exe");
        resource.set("LegalCopyright", "Foldvia 折距");
        let version = std::env::var("CARGO_PKG_VERSION").expect("Cargo package version");
        resource.set("ProductVersion", &version);
        resource.set("FileVersion", &version);
        resource.compile().expect("embed Foldvia server resources");
    }
}
