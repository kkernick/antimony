//! Enforces policies; reaps children.
#![allow(unused_crate_dependencies)]

use std::{fs, process::exit};

use antimony::shared::{Set, landlock::LandlockPolicy, seccomp as at_seccomp};
use anyhow::Result;
use clap::{Parser, ValueHint};
use nix::libc::EPERM;
use seccomp::{action::Action, filter::Filter};
use spawn::Spawner;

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
    let mut cli = Cli::parse();
    let handle = Spawner::new(cli.command)?;

    if let Some(policy) = cli.policy.take() {
        let policy: LandlockPolicy = bitcode::deserialize(&fs::read(policy)?)?;
        handle.landlock_i(policy.construct_ruleset()?);
    }
    if let Some(filter) = cli.filter.take() {
        let set: Set<String> = bitcode::decode(&fs::read(filter)?)?;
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
    let code = handle.preserve_env(true).spawn()?.wait()?;
    exit(code);
}
