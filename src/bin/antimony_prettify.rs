//! Generate shell completions for Antimony.
#![allow(unused_crate_dependencies)]

use std::{env, fs};

use antimony::shared::{feature::Feature, profile::Profile};
use nix::unistd::chdir;
use spawn::Spawner;

fn main() -> anyhow::Result<()> {
    let root = Spawner::new("git")?
        .args(["rev-parse", "--show-toplevel"])
        .output(spawn::StreamMode::Pipe)
        .spawn()?
        .output_all()?;
    let root = root.trim_suffix('\n');
    chdir(root)?;

    for profile in fs::read_dir(env::current_dir()?.join("config/profiles"))?.filter_map(Result::ok)
    {
        let path = profile.path();
        let p: Profile = toml::from_str(&fs::read_to_string(&path)?)?;
        let encoded = toml::to_string(&p)?;
        fs::write(path, encoded)?;
    }
    for feature in fs::read_dir(env::current_dir()?.join("config/features"))?.filter_map(Result::ok)
    {
        let path = feature.path();
        let p: Feature = toml::from_str(&fs::read_to_string(&path)?)?;
        let encoded = toml::to_string(&p)?;
        fs::write(path, encoded)?;
    }

    Ok(())
}
