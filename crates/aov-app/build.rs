fn main() {
    #[cfg(target_os = "windows")]
    {
        let mut res = winresource::WindowsResource::new();
        let icon = std::path::Path::new("../../assets/icons/icon.ico");
        if icon.is_file() {
            res.set_icon(icon.to_str().unwrap());
        }
        res.compile().expect("Windows resource compilation failed");
    }
    slint_build::compile("ui/app.slint").expect("Slint build failed");
}
