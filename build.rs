fn main() {
    println!("cargo:rerun-if-env-changed=RIFF_UPDATE_REPO");
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("ui/app.slint", config).expect("compile Riff UI");
    // souvlaki's own build script checks the host OS. Cross builds need to
    // select the framework from the target OS instead.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") && !cfg!(target_os = "macos")
    {
        println!("cargo:rustc-link-lib=framework=MediaPlayer");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=packaging/windows/riff.ico");
        winresource::WindowsResource::new()
            .set_icon("packaging/windows/riff.ico")
            .set("ProductName", "Riff")
            .set("FileDescription", "Riff for Deezer")
            .compile()
            .expect("Windows application resources");
    }
}
