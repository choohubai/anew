pub mod agent_config;
mod claude;
mod client_files;
mod codex;
mod harness;
pub mod panel;

use agent_config::{EditError, EditResult, Store};
use std::{env, process::ExitCode};

const PANEL_USAGE: &str = "用法：anew panel [端口]";

pub fn cli() -> ExitCode {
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
        Some("panel") => match (args.next().as_deref(), args.next()) {
            (port, None) => match port.unwrap_or("0").parse::<u16>() {
                Ok(port) => Store::local()
                    .and_then(|store| panel::serve(store, port))
                    .map_err(EditError::from),
                Err(_) => Err(PANEL_USAGE.into()),
            },
            _ => Err(PANEL_USAGE.into()),
        },
        _ => Err("用法：anew [panel | launch | restore | undo-import]".into()),
    };
    if let Err(message) = result {
        eprintln!("{message}");
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
