// Gives the Windows exe its icon and name (Explorer, taskbar, Task Manager). The window
// reuses the same icon through its resource id (see gui.rs).
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/icon.ico");
        resource.set("FileDescription", "VLC Remote");
        resource.set("ProductName", "VLC Remote");
        resource.compile().expect("embed the Windows icon and file details");
    }
}
