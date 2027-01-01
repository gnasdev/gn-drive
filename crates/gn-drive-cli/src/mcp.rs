//! `gn-drive mcp` — the engine as a Model Context Protocol server on stdio.

use std::sync::Arc;

use gn_drive_core::keychain::KeychainStore;
use gn_drive_core::mcp::{McpOptions, McpServer};
use gn_drive_core::rpc::stdio::RpcService;

use crate::{CliResult, McpArgs, VERSION};

pub fn mcp(a: McpArgs) -> CliResult {
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
    ])?;
    let server = McpServer::new(McpOptions {
        config_dir: a.config_dir,
        rclone_binary: a.rclone,
        // No flag: a password in the argument list is visible to `ps`.
        unlock_password: std::env::var("GN_DRIVE_PASSWORD").unwrap_or_default(),
        version: VERSION.to_string(),
        key_store: Some(Arc::new(KeychainStore::new("gn-drive"))),
        app_running: Some(RpcService::is_app_running),
        ..McpOptions::default()
    });
    {
        let server = server.clone();
        std::thread::Builder::new()
            .name("gn-drive.mcp.signal".into())
            .spawn(move || {
                if signals.forever().next().is_some() {
                    server.shutdown();
                    std::process::exit(0);
                }
            })?;
    }
    server.serve(std::io::stdin().lock(), std::io::stdout())?;
    Ok(())
}
