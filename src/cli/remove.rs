//! Reset a user profile back to the system default.
#![allow(clippy::missing_errors_doc)]

use crate::{
    confirm,
    shared::{
        privileged,
        store::{Object, SYSTEM_STORE, USER_STORE},
    },
};
use anyhow::Result;
use clap::ValueHint;

#[derive(clap::Args)]
pub struct Args {
    /// The name of the profile. If absent, resets profiles that are identical to the system.
    #[arg(value_hint = ValueHint::CommandName)]
    pub name: Option<String>,

    /// Target a feature, rather than a profile.
    #[arg(short, long)]
    pub feature: bool,

    /// Do not ask for confirmation.
    #[arg(short, long)]
    pub yes: bool,

    /// Remove the SECCOMP policy for a profile. Overrides --feature
    #[arg(long)]
    pub seccomp: bool,
}
impl Args {
    pub fn run(self) -> Result<()> {
        let (table, kind) = if self.feature {
            (Object::Feature, "feature")
        } else if self.seccomp {
            (Object::Seccomp, "seccomp")
        } else {
            (Object::Profile, "profile")
        };

        if let Some(name) = self.name {
            let user = USER_STORE.borrow().exists(&name, table);
            let system = !self.seccomp && SYSTEM_STORE.borrow().exists(&name, table);

            if user && system {
                println!("Resetting to system {kind}");
                USER_STORE.borrow().remove(&name, table)?;
            } else if user {
                if self.yes
                    || confirm!(
                        "{name} is a user-created {kind}. There is no system default to reset to. Are you sure you want to remove it"
                    )?
                {
                    println!("Goodbye, {name}!");
                    USER_STORE.borrow().remove(&name, table)?;
                }
            } else if system && name != "default" {
                if privileged()
                    && (self.yes
                        || confirm!(
                            "{name} is a system {kind}. Are you sure you want to remove it"
                        )?)
                {
                    println!("Deleting system {kind}");
                    SYSTEM_STORE.borrow().remove(&name, table)?;
                }
            } else {
                return Err(anyhow::anyhow!("No such {kind}"));
            }
        }
        Ok(())
    }
}
