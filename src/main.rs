mod agent_config;
mod panel;

use std::{env, process::ExitCode};

/// Reports the build version or starts the local Agent configuration panel.
fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let command = args.next();
    if command.as_deref() == Some("--panel-worker") && args.next().is_none() {
        return if panel::worker().is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    let result = match command.as_deref() {
        None => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("panel") => {
            let port = args.next();
            match (port.as_deref().unwrap_or("0").parse::<u16>(), args.next()) {
                (Ok(port), None) => {
                    agent_config::Store::local().and_then(|store| panel::serve(store, port))
                }
                _ => Err("用法：anew panel [端口]"),
            }
        }
        _ => Err("用法：anew [panel [端口]]"),
    };
    if let Err(message) = result {
        eprintln!("{message}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
