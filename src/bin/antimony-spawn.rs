//! This application is an implementation of flatpak-spawn for Antimony.
//! Some of its arguments are no-ops, and only exist for a compatible interface,
//! but it's largely feature complete. There are two important distinctions:
//!
//! --sandbox and --host do not construct nested sandboxes, nor do they run a
//! command on the host. Instead, the requested command is run directly within
//! the calling sandbox.
//!
//! --watch-bus is a no-op: antimony-spawn will either exit if the child
//! it runs does, or if it is hit with SIGTERM or SIGINT.
#![allow(unused_crate_dependencies)]

use {
    antimony::shared::{Set, which::AntimonyWhich},
    anyhow::Result,
    clap::{Parser, ValueHint},
    nix::unistd::chdir,
    spawn::Spawner,
    std::{
        env,
        os::fd::{FromRawFd, OwnedFd},
        path::Path,
    },
};

#[derive(Parser)]
#[command(
    name = "spawn",
    version,
    about = "An implementation of flatpak-spawn for Antimony",
    infer_long_args = true
)]
#[allow(clippy::struct_excessive_bools)]
pub struct Cli {
    /// The command to run.
    #[arg(value_name = "COMMAND", value_hint = ValueHint::CommandName)]
    pub command: String,

    /// No-op
    #[arg(short, long, default_value_t = false)]
    pub verbose: bool,

    /// FD's to forward to the child
    #[arg(long, value_name = "FD")]
    pub forward_fd: Option<Vec<i32>>,

    /// Clear the environment of the child
    #[arg(long, default_value_t = false)]
    pub clear_env: bool,

    /// No-op
    #[arg(long, default_value_t = false)]
    pub watch_bus: bool,

    /// Environment variables to pass to the child.
    #[arg(long, value_name = "VAR=VALUE")]
    pub env: Option<Vec<String>>,

    /// No-op. The children never have network access.
    #[arg(long, default_value_t = false)]
    pub no_network: bool,

    /// No-op
    #[arg(long, default_value_t = false)]
    pub sandbox: bool,

    /// Files to pass `ReadWrite`
    #[arg(long, value_name = "PATH", value_hint = ValueHint::AnyPath)]
    pub sandbox_expose: Option<Vec<String>>,

    /// Files to pass `ReadOnly`
    #[arg(long, value_name = "PATH", value_hint = ValueHint::AnyPath)]
    pub sandbox_expose_ro: Option<Vec<String>>,

    /// No-op.
    #[arg(long, default_value_t = false)]
    pub host: bool,

    /// Directory to start the spawned command in.
    #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
    pub directory: Option<String>,

    /// Passthrough arguments.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub passthrough: Option<Vec<String>>,
}

fn main() -> Result<()> {
    let _ = notify::init();
    let cli = Cli::parse();

    // If we're running within Antimony itself
    if env::var("USER").is_err() {
        unsafe { env::set_var("USER", "antimony") };
    }

    if let Some(directory) = cli.directory {
        chdir(Path::new(&directory))?;
    }

    let handle = Spawner::which::<AntimonyWhich>(cli.command)?;
    if let Some(passthrough) = cli.passthrough {
        handle.args_i(passthrough);
    }
    if let Some(fds) = cli.forward_fd {
        let fds: Set<_> = fds.into_iter().collect();
        for fd in fds {
            handle.fd_i(unsafe { OwnedFd::from_raw_fd(fd) });
        }
    }
    if !cli.clear_env {
        handle.preserve_env_i(true);
    }
    handle.spawn()?.wait()?;

    Ok(())
}
