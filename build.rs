const COMMANDS: &[&str] = &[
    "show",
    "hide",
    "toggle",
    "close",
    "open_settings",
    "set_monitor",
    "get_status",
    "get_settings",
    "set_settings",
];

fn main() {
    tauri_plugin::Builder::new(COMMANDS).build();
}
