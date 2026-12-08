fn main() {
    println!("cargo:rerun-if-changed=assets/camera.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/camera.ico");
        resource.compile().expect("application icon should compile");
    }
}
