//! Enforces policies; reaps children.

use {
    antimony::shared::{landlock::LandlockPolicy, seccomp as at_seccomp, sortvec::SortVec, which::AntimonyWhich},
    anyhow::{Result, bail},
    clap::{Parser, ValueHint},
    log::warn,
    nix::{
        errno::Errno,
        libc::EPERM,
        sys::{
            signal::{Signal, kill},
            wait::{WaitPidFlag, WaitStatus, waitpid},
        },
        unistd::Pid,
    },
    seccomp::{action::Action, filter::Filter},
    signal_hook::{consts::signal, iterator::Signals},
    spawn::Spawner,
    std::{
        fs,
        process::{self, exit},
    },
};

#[derive(Parser)]
#[command(
    name = "reaper",
    version,
    about = "Enforces policies; reaps children",
    infer_long_args = true
)]
pub struct Cli {
    /// The command to run.
    #[arg(value_name = "COMMAND", value_hint = ValueHint::CommandName)]
    pub command: String,

    /// The path to the policy document.
    #[arg(short, long, value_name = "POLICY", value_hint = ValueHint::FilePath, env = "LANDLOCK_POLICY")]
    pub policy: Option<String>,

    /// The path to the filter rules.
    #[arg(short, long, value_name = "FILTER", value_hint = ValueHint::FilePath, env = "SECCOMP_FILTER")]
    pub filter: Option<String>,

    /// Passthrough arguments.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub passthrough: Option<Vec<String>>,
}

fn main() -> Result<()> {
    if process::id() != 1 {
        bail!("Must be run as PID 1");
    }

    let mut cli = Cli::parse();
    let handle = Spawner::which::<AntimonyWhich>(cli.command)?;

    if let Some(policy) = cli.policy.take() {
        let policy: LandlockPolicy = bitcode::deserialize(&fs::read(policy)?)?;
        handle.landlock_i(policy.construct_ruleset()?);
    }
    if let Some(filter) = cli.filter.take() {
        let set: SortVec<String> = bitcode::decode(&fs::read(filter)?)?;
        let mut filter = Filter::new(Action::Allow)?;
        for blocked in set {
            at_seccomp::from_string(&blocked, &mut filter, Action::Errno(EPERM))?;
        }
        handle.seccomp_i(filter);
    }

    if let Some(args) = cli.passthrough {
        handle.args_i(args);
    }

    let handle = handle.preserve_env(true).spawn()?;

    // Take the handle ourselves
    let child = handle.detach();

    let mut signals = Signals::new([signal::SIGCHLD, signal::SIGTERM, signal::SIGINT])?;
    let mut code = 0;

    let mut done = reap(child, &mut code)?;
    while !done {
        for sig in signals.wait() {
            match sig {
                signal::SIGCHLD => {
                    done = reap(child, &mut code)?;
                    if done {
                        break;
                    }
                }
                sig => {
                    if let Some(pid) = child
                        && let Err(e) = kill(pid, Signal::try_from(sig)?)
                    {
                        warn!("Failed to forward signal to {pid}: {e}");
                    }
                }
            }
        }
    }

    exit(code);
}

/// Reap any terminated children, returning whether the direct child exited
fn reap(child: Option<Pid>, code: &mut i32) -> Result<bool> {
    loop {
        match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(pid, status)) if Some(pid) == child => {
                *code = status;
                return Ok(true);
            }
            Ok(WaitStatus::Signaled(pid, _, _)) if Some(pid) == child => {
                *code = -1;
                return Ok(true);
            }
            // Orphans
            Ok(WaitStatus::StillAlive) | Err(Errno::EAGAIN) => return Ok(false),
            Err(Errno::ECHILD) => return Ok(true),
            Err(e) => bail!("waitpid failed: {e}"),
            Ok(_) => {}
        }
    }
}
