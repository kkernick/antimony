//! Enforces policies; reaps children.
#![allow(unused_crate_dependencies)]

use antimony::shared::{ landlock::LandlockPolicy, seccomp as at_seccomp, sortvec::SortVec};
use anyhow::{Result, bail};
use clap::{Parser, ValueHint};
use nix::{
    errno::Errno,
    libc::EPERM,
    sys::signal::{Signal, kill},
    sys::wait::{WaitPidFlag, WaitStatus, waitpid},
    unistd::Pid,
};
use seccomp::{action::Action, filter::Filter};
use signal_hook::{consts::signal, iterator::Signals};
use spawn::Spawner;
use std::{
    fs,
    process::{self, exit},
};

#[derive(Parser, Default)]
#[command(name = "Reaper")]
#[command(version)]
#[command(about = "Enforces policies; reaps children")]
#[allow(clippy::struct_excessive_bools)]
pub struct Cli {
    /// The command to run.
    #[arg(value_hint = ValueHint::CommandName)]
    pub command: String,

    /// The path to the policy document.
    #[arg(short, long, value_hint = ValueHint::FilePath, env = "LANDLOCK_POLICY")]
    pub policy: Option<String>,

    /// The path to the filter rules.
    #[arg(short, long, value_hint = ValueHint::FilePath, env = "SECCOMP_FILTER")]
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
    let handle = Spawner::new(cli.command)?;

    if let Some(policy) = cli.policy.take() {
        let policy: LandlockPolicy = bitcode::deserialize(&fs::read(policy)?)?;
        handle.landlock_i(policy.construct_ruleset()?);
    }
    if let Some(filter) = cli.filter.take() {
        let set: SortVec<String> = bitcode::decode(&fs::read(filter)?)?;
        let mut filter = Filter::new(Action::Allow)?;
        for blocked in set {
            if let Err(e) = at_seccomp::from_string(&blocked, &mut filter, Action::Errno(EPERM)) {
                eprintln!("Malformed SECCOMP rule {blocked}: {e}. Ignoring");
            }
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
                    // Reap everything that has exited; we only care about
                    // the exit status of the command we spawned.
                    done = reap(child, &mut code)?;
                    if done {
                        break;
                    }
                }
                sig => {
                    // Forward termination signals to the command so it can
                    // shut down cleanly; the reap loop will observe its exit.
                    if let Some(pid) = child {
                        let _ = kill(pid, Signal::try_from(sig)?);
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
