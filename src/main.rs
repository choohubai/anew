mod agent_config;
mod panel;

use std::{env, process::ExitCode};

/// Reports the build version or starts the local Agent configuration panel.
fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let result = match args.next().as_deref() {
        None => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("panel") => {
            let port = args.next();
            match (port.as_deref().unwrap_or("0").parse::<u16>(), args.next()) {
                (Ok(port), None) => agent_config::profile_directory().and_then(|directory| {
                    panel::serve(agent_config::Store::new(directory, "anew.agents"), port)
                }),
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
