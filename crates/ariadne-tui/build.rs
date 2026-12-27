fn main() {
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set("ProductName", "Ariadne");
        res.set("FileDescription", "Ariadne Engineering Agent (Rust)");
        let ico = std::path::Path::new("../../assets/ariadne.ico");
        if ico.exists() {
            println!("cargo:rerun-if-changed={}", ico.display());
            res.set_icon(ico.to_str().unwrap());
        }
        if let Err(err) = res.compile() {
            println!("cargo:warning=could not embed Windows resource metadata: {err}");
        }
    }
}
