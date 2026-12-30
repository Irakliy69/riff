fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=../../packaging/windows/riff.ico");
        winresource::WindowsResource::new()
            .set_icon("../../packaging/windows/riff.ico")
            .set("ProductName", "Riff")
            .set("FileDescription", "Riff Web Player")
            .compile()
            .expect("Windows player resources");
    }
}
