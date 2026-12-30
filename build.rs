fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let mut resource = winres::WindowsResource::new();
        resource.set_icon("assets/feiwu.ico");
        resource
            .compile()
            .expect("failed to embed the Feiwu Windows application icon");
    }
}
