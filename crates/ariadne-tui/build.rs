fn main() {
    #[cfg(windows)]
    {
        let ico = std::path::Path::new("../../assets/ariadne.ico");
        if ico.exists() {
            println!("cargo:rerun-if-changed={}", ico.display());
            let mut res = winresource::WindowsResource::new();
            res.set_icon(ico.to_str().unwrap());
            if let Err(err) = res.compile() {
                println!("cargo:warning=could not embed Windows app icon: {err}");
            }
        }
    }
}
