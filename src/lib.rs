//! meshvpn as a library: the program (`cli::main`) and what extensions build on (`ext`).

// Servers (desktop, SSH sessions) are Unix-only; on Windows parts of their shared code stay unused.
#![cfg_attr(windows, allow(dead_code))]

mod agent;
mod completion;
mod config;
#[cfg(unix)]
mod console;
#[cfg(windows)]
mod console {
    pub fn run(_dir: &std::path::Path, _user: Option<String>) -> anyhow::Result<()> {
        anyhow::bail!(
            "the terminal console isn't available on Windows yet - use `meshvpn status`, `ssh <user>@<node>.mesh` \
             or `meshvpn desktop <node>`"
        )
    }
}
mod control;
mod desktop;
mod doctor;
mod gpu;
mod guide;
mod hosts;
mod inventory;
mod keys;
mod launch;
mod link;
mod mcp;
pub mod mobile;
mod net;
mod netcheck;
mod networks;
mod node;
mod portmap;
mod proto;
mod share;
mod ssh;
#[cfg(unix)]
mod sshd;
#[cfg(target_os = "linux")]
mod volume;
/// Windows: no sshd integration (logins go to the Linux and macOS nodes).
#[cfg(windows)]
mod sshd {
    pub const DROPIN: &str = "";

    pub fn enable_if_installed() -> anyhow::Result<bool> {
        Ok(false)
    }

    pub fn disable() {}
}
mod sshserver;
mod sys;
mod tui;
mod update;
mod userspace;
#[cfg(target_os = "linux")]
mod wsl_proxy;

pub mod cli;
pub mod ext;
