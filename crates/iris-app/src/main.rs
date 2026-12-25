#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> std::io::Result<()> {
    iris_app::run(
        iris_app::Store::open_default()?,
        iris_app::Integrations::default(),
    )
}
