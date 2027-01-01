//! This application is an implementation of flatpak-spawn for Antimony.
//! Some of its arguments are no-ops, and only exist for a compatible interface,
//! but it's largely feature complete. There are two important distinctions:
//!
//! The dichotomy between --sandbox and --host are vastly different. When
//! running in --sandbox, the requested command is run in a new Antimony
//! sandbox, constructed from the command line arguments. Because the
//! environment antimony-spawn runs in (Antimony itself) does not have
//! an Antimony installation, we have no features or profiles. Therefore,
//! we pass the sandbox's lib folder directly--which has already been
//! reduced to only needing what the main application and its dependencies
//! require.
//!
//! --host does not run a command on the host. It just runs the command
//! directly in the sandbox. Allowing execution on the host, even
//! mediated, is a tremendous vulnerability, and trying to implement it
//! would require significant effort.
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
