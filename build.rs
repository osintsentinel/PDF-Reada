// Embeds the application icon and version info into the Windows executable.
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "PDF-Reada");
        res.set("FileDescription", "PDF-Reada - open source PDF viewer");
        res.compile().expect("failed to embed the Windows icon");
    }
}
