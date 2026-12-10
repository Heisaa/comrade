//! `comrade-gui`: comrade in a desktop window. It uses the same setup,
//! sign-in and cache as `comrade` in the terminal, and only one of them runs
//! at a time. Set it up with `comrade init` first; it signs in by itself.

use std::process::ExitCode;

fn main() -> ExitCode {
    if let Some(arg) = std::env::args().nth(1) {
        let help = "usage: comrade-gui\n\n\
                    comrade, Microsoft Teams chats in a desktop window. Set up with\n\
                    `comrade init` in a terminal first.";
        return match arg.as_str() {
            "-h" | "--help" => {
                println!("{help}");
                ExitCode::SUCCESS
            }
            "-V" | "--version" => {
                println!("comrade-gui {}", env!("CARGO_PKG_VERSION"));
                ExitCode::SUCCESS
            }
            other => {
                eprintln!("comrade-gui: unknown option {other}\n\n{help}");
                ExitCode::from(2)
            }
        };
    }
    comrade_gui::run(comrade_gui::Source::Account)
}
