// Release builds are a GUI application: without this the Windows binary keeps
// the console subsystem and every launch opens a console window. Debug builds
// keep the console so `println!` diagnostics stay visible.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    match cowiki_desktop_lib::run_mcp_if_requested() {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    }
    cowiki_desktop_lib::run();
}
