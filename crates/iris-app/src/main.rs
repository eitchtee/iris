#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> std::io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let store = iris_app::Store::open_default()?;
    let integrations = iris_app::backends::all(&store, runtime.handle());
    iris_app::run(store, runtime.handle().clone(), integrations);
    Ok(())
}
