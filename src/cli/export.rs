//! Export user-profiles
#![allow(clippy::missing_errors_doc)]

use crate::shared::{
    create_path,
    env::PWD,
    store::{Object, SYSTEM_STORE, USER_STORE},
};
use anyhow::Result;
use clap::ValueHint;
use std::{fs, path::PathBuf};

#[derive(clap::Args)]
pub struct Args {
    /// The name of the profile/feature to export. If absent, export all user-profiles/features.
    #[arg(short, long, value_hint = ValueHint::CommandName)]
    name: Option<String>,

    /// Where to export to. Defaults to current directory
    #[arg(short, long, value_hint = ValueHint::DirPath)]
    dest: Option<String>,

    /// What kind of object to export. Defaults to Profile
    #[arg(short, long, default_value = "profile")]
    object: Object,

    /// Target the system set rather than the user set.
    #[arg(short, long)]
    pub system: bool,
}
impl Args {
    pub fn run(self) -> Result<()> {
        let dest = self.dest.map_or_else(|| PWD.clone(), PathBuf::from);
        let object = self.object;
        let export = |name: &str| -> Result<()> {
            if name.contains("..") || name.starts_with('/') {
                return Err(anyhow::anyhow!("Invalid {object} name: {name}"));
            }
            let content = if !self.system
                && let Ok(user) = USER_STORE.borrow().bytes(name, object)
            {
                user
            } else if object != Object::Seccomp
                && let Ok(system) = SYSTEM_STORE.borrow().bytes(name, object)
            {
                system
            } else {
                return Err(anyhow::anyhow!("No such {}: {name}", object.name()));
            };

            fs::write(dest.join(name).with_extension(object.extension()), content)?;
            Ok(())
        };

        create_path(dest.as_path())?;
        if let Some(object) = self.name {
            export(&object)
        } else {
            for object in USER_STORE.borrow().get(object)? {
                export(&object)?;
            }
            Ok(())
        }
    }
}
