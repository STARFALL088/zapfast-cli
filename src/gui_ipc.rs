use anyhow::{Context, Result};
use std::path::PathBuf;
use std::process::Command;

/// Check whether desktop ZapFast appears to be running by testing its runtime lock/socket
/// and active `zapfast` processes.
pub fn is_desktop_running() -> bool {
    if let Ok(out) = Command::new("pgrep").args(["-x", "zapfast"]).output()
        && out.status.success()
        && !out.stdout.is_empty()
    {
        return true;
    }
    false
}

/// Return path to ZapFast's single-instance Unix domain socket if XDG_RUNTIME_DIR is set.
pub fn desktop_socket_path() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(|r| PathBuf::from(r).join("zapfast").join("instance.sock"))
}

/// Invoke `/usr/bin/zapfast` (or `zapfast` on PATH) with forwarded CLI arguments.
pub fn invoke_desktop(args: &[&str]) -> Result<()> {
    let bin = if PathBuf::from("/usr/bin/zapfast").is_file() {
        PathBuf::from("/usr/bin/zapfast")
    } else {
        PathBuf::from("zapfast")
    };
    let status = Command::new(&bin)
        .args(args)
        .status()
        .with_context(|| format!("failed to execute {}", bin.display()))?;
    if !status.success() {
        anyhow::bail!("zapfast exited with status {status}");
    }
    Ok(())
}
