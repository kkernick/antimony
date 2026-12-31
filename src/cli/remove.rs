//! Reset a user profile back to the system default.
#![allow(clippy::missing_errors_doc)]

use {
    crate::{
        confirm,
        shared::{
            Set,
            feature::Feature,
            privileged,
            profile::Profile,
            store::{Object, SYSTEM_STORE, USER_STORE},
        },
    },
    anyhow::Result,
    clap::ValueHint,
};

#[derive(clap::Args)]
pub struct Args {
    /// The name of the profile. If absent, resets profiles that are identical to the system.
    #[arg(value_hint = ValueHint::CommandName)]
    pub name: Option<String>,

    /// Target a feature, rather than a profile.
    #[arg(short, long)]
    pub feature: bool,

    /// Remove the SECCOMP policy for a profile. Conflicts with --feature
    #[arg(long, conflicts_with = "feature")]
    pub seccomp: bool,
}
impl Args {
    pub fn run(self) -> Result<()> {
        let (table, kind) = if self.feature {
            (Object::Feature, "feature")
        } else if self.seccomp {
            (Object::Seccomp, "policy")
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
                if confirm!(
                    "{name} is a user-created {kind}. There is no system default to reset to. Are you sure you want to remove it"
                )? {
                    println!("Goodbye, {name}!");
                    USER_STORE.borrow().remove(&name, table)?;
                }
            } else if system && name != "default" {
                if privileged() {
                    if confirm!("{name} is a system {kind}. Are you sure you want to remove it")? {
                        println!("Deleting system {kind}");
                        SYSTEM_STORE.borrow().remove(&name, table)?;
                    }
                } else {
                    println!("Removing a system {kind} is a privileged operation");
                }
            } else {
                return Err(anyhow::anyhow!("No such {kind}"));
            }
        } else if self.seccomp {
            if confirm!("Are you sure you want to delete all SECCOMP policies")? {
                USER_STORE.borrow().purge(Object::Seccomp)?;
            }
        } else {
            let user: Set<_> = USER_STORE.borrow().get(table)?.into_iter().collect();
            let system: Set<_> = SYSTEM_STORE.borrow().get(table)?.into_iter().collect();

            for thing in user.intersection(&system) {
                let result = (|| -> Result<()> {
                    let user = USER_STORE.borrow().fetch(thing, table)?;
                    let system = SYSTEM_STORE.borrow().fetch(thing, table)?;

                    let identical = if self.feature {
                        toml::from_str::<Feature>(&user)? == toml::from_str::<Feature>(&system)?
                    } else {
                        toml::from_str::<Profile>(&user)? == toml::from_str::<Profile>(&system)?
                    };

                    if identical {
                        println!("Removing redundant {kind}: {thing}");
                        USER_STORE.borrow().remove(thing, table)?;
                    }
                    Ok(())
                })();
                if let Err(e) = result {
                    log::warn!("Skipping {thing}: {e}");
                }
            }
        }
        Ok(())
    }
}
