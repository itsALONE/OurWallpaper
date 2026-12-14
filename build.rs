fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/icon_32.png");
    println!("cargo:rerun-if-changed=assets/icon_128.png");

    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "OurWallpaper");
        res.set(
            "FileDescription",
            "OurWallpaper — Lightweight 4K & 3D Live Wallpaper Engine",
        );
        res.set("OriginalFilename", "ourwallpaper.exe");
        res.set("InternalName", "ourwallpaper");
        res.set("CompanyName", "OurWallpaper Open Source");
        res.set("LegalCopyright", "MIT License");
        if let Err(err) = res.compile() {
            panic!("Failed to embed Windows PE icon/version resources: {err}");
        }
    }
}
