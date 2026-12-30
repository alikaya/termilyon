mod ipc;
mod platform;

#[cfg(not(target_os = "macos"))]
mod linux_gtk;
#[cfg(not(target_os = "macos"))]
mod session;
#[cfg(not(target_os = "macos"))]
mod ui_redesign;

#[cfg(not(target_os = "macos"))]
pub(crate) use linux_gtk::*;

#[cfg(target_os = "macos")]
mod term_engine;
#[cfg(target_os = "macos")]
mod macos_app;

fn main() {
    if let Some(code) = ipc::try_handle_cli_command() {
        std::process::exit(code);
    }
    platform::configure_low_ram_env();
    #[cfg(target_os = "macos")]
    macos_app::run();
    #[cfg(not(target_os = "macos"))]
    linux_gtk::run();
}
