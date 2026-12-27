mod agent_config;
mod claude;
mod client_files;
mod codex;
mod harness;
mod panel;

use std::{env, process::ExitCode};

use agent_config::{EditError, EditResult};

/// Starts the panel or an explicitly selected desktop client.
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
    let result: EditResult<()> = match command.as_deref() {
        None => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(claude::CREDENTIAL_COMMAND) => match (args.next(), args.next(), args.next()) {
            (Some(directory), Some(key), None) => {
                claude::credential(directory.into(), &key).map_err(EditError::from)
            }
            _ => Err("Claude Desktop 凭据助手参数无效".into()),
        },
        Some(codex::CREDENTIAL_COMMAND) => match (args.next(), args.next(), args.next()) {
            (Some(directory), Some(key), None) => {
                codex::credential(directory.into(), &key).map_err(EditError::from)
            }
            _ => Err("Codex 凭据助手参数无效".into()),
        },
        Some("launch") => harness::launch(args),
        Some("restore") => harness::restore(args),
        Some("undo-import") => harness::undo_import(args),
        Some("panel") => {
            let port = args.next();
            match (port.as_deref().unwrap_or("0").parse::<u16>(), args.next()) {
                (Ok(port), None) => agent_config::Store::local()
                    .and_then(|store| panel::serve(store, port))
                    .map_err(EditError::from),
                _ => Err("用法：anew panel [端口]".into()),
            }
        }
        _ => Err("用法：anew [panel | launch | restore | undo-import]".into()),
    };
    if let Err(message) = result {
        eprintln!("{message}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
