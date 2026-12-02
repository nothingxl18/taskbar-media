// Embeds icon.ico as the .exe icon (shown in Explorer / Task Manager).
fn main() {
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("icon.ico");
        let _ = res.compile();
    }
}
