//! Import user-profiles
#![allow(clippy::missing_errors_doc)]

use crate::shared::{
    feature::Feature,
    privileged,
    profile::Profile,
    seccomp::SeccompPolicy,
    store::{self, Object},
};
use anyhow::{anyhow, bail};
use clap::ValueHint;
use log::warn;
use std::{fs, path::Path};

#[derive(clap::Args)]
pub struct Args {
    /// The path of the object. Can also be a directory, which will import all files within.
    #[arg(value_hint = ValueHint::FilePath)]
    name: String,

    /// What kind of object to export. Defaults to Profile
    #[arg(short, long, default_value = "profile")]
    object: Object,

    /// Target the system set rather than the user set.
    #[arg(short, long)]
    pub system: bool,
}
impl Args {
    pub fn run(self) -> anyhow::Result<()> {
        let import = |src: &Path| -> anyhow::Result<()> {
            let object = self.object;
            let content = match object {
                Object::Profile => {
                    let profile: Profile = toml::from_str(&fs::read_to_string(src)?)?;
                    toml::to_string(&profile)?.into_bytes()
                }
                Object::Feature => {
                    let feature: Feature = toml::from_str(&fs::read_to_string(src)?)?;
                    toml::to_string(&feature)?.into_bytes()
                }
                Object::Seccomp => bitcode::encode(&bitcode::decode::<SeccompPolicy>(
                    fs::read(src)?.as_slice(),
                )?),
                _ => bail!("Unsupported object type"),
            };

            if let Some(name) = src.file_stem()
                && let Some(str) = name.to_str()
            {
                if self.system {
                    if privileged() {
                        store::SYSTEM_STORE.borrow().dump(str, object, &content)?;
                    } else {
                        return Err(anyhow::anyhow!("Not allowed to modify system store"));
                    }
                } else {
                    store::USER_STORE.borrow().dump(str, object, &content)?;
                }
            } else {
                warn!("Invalid {object}: {}", src.display());
            }
            Ok(())
        };

        let profile = Path::new(&self.name);
        if profile.is_dir() {
            for profile in profile.read_dir()?.filter_map(Result::ok) {
                if let Err(e) = import(&profile.path()) {
                    warn!("Failed to import {}: {e}", profile.path().display());
                }
            }
            Ok(())
        } else if profile.is_file() {
            import(profile)
        } else {
            Err(anyhow!("No such profile!"))
        }
    }
}
