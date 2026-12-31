//! Prettify Antimony's config profiles and features.

use {
    antimony::shared::{atomic_write, feature::Feature, profile::Profile},
    nix::unistd::chdir,
    spawn::{S, StreamMode::Pipe},
    std::{env, fs},
};

fn main() -> anyhow::Result<()> {
    let root: String = S::n("git")?.ags(["rev-parse", "--show-toplevel"]).o(Pipe).sot()?;
    chdir(root.as_str())?;

    for profile in fs::read_dir(env::current_dir()?.join("config/profiles"))?.filter_map(Result::ok) {
        let path = profile.path();
        if !profile.file_type()?.is_file() {
            continue;
        }
        let p: Profile = toml::from_str(&fs::read_to_string(&path)?)?;
        let encoded = toml::to_string(&p)?;
        atomic_write(&path, encoded.as_bytes())?;
    }
    for feature in fs::read_dir(env::current_dir()?.join("config/features"))?.filter_map(Result::ok) {
        let path = feature.path();
        if !feature.file_type()?.is_file() {
            continue;
        }
        let p: Feature = toml::from_str(&fs::read_to_string(&path)?)?;
        let encoded = toml::to_string(&p)?;
        atomic_write(&path, encoded.as_bytes())?;
    }

    Ok(())
}
