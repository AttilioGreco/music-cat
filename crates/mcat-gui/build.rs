use std::path::Path;

fn main() {
    #[cfg(windows)]
    winresource::WindowsResource::new()
        .set_icon("icons/icon.ico")
        .compile()
        .expect("embedding the program icon");
    println!("cargo::rustc-check-cfg=cfg(inter_fonts)");
    let files = ["Inter-Regular.ttf", "Inter-SemiBold.ttf", "Inter-Bold.ttf"]
        .map(|name| Path::new("assets/fonts").join(name));
    println!("cargo::rerun-if-changed=assets/fonts");
    if files.iter().all(|path| path.is_file()) {
        println!("cargo::rustc-cfg=inter_fonts");
    }
}
