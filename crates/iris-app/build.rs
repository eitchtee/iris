//! Gives the Windows program its icon and name.
//!
//! The icon, like `assets/tray.png`, is the tile that `app_icon` in `scripts/macos/build-dmg.py`
//! draws, without the empty border around it.

fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/iris.ico");
    #[cfg(windows)]
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        winresource::WindowsResource::new()
            .set_icon("assets/iris.ico")
            .set("ProductName", "Iris")
            .set("FileDescription", "Iris Remote Desktop")
            .compile()?;
    }
    Ok(())
}
