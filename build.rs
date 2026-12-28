fn main() {
    let c = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("ui/app.slint", c).expect("ui/app.slint");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut r = winresource::WindowsResource::new();
        r.set_icon("assets/icon.ico");
        r.set("ProductName", "Patchcord").set("FileDescription", "Patchcord");
        // Never asks for administrator rights by itself; sharp text on scaled screens;
        // full-length paths and names in any language.
        r.set_manifest(include_str!("assets/app.manifest"));
        r.compile().expect("Windows resources");
    }
    println!("cargo:rerun-if-changed=ui");
    println!("cargo:rerun-if-changed=assets");
}
