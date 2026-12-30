//! This application serves as a setuid hand-off when Antimony is running in
//! lock-down mode. In Lockdown, we run underneath a dedicated, isolated user,
//! so Antimony needs to transition from $USER/antimony to lockdown/antimony.
//! This is achieved by having a setuid owned by the lockdown that does nothing
//! but ingest a bubblewrap command and execute.

use antimony::shared::{Set, confined_join, create_path, which::AntimonyWhich};
use anyhow::{Result, anyhow};
use nix::sys::prctl::set_dumpable;
use spawn::Spawner;
use std::{
    env,
    fs::{self, metadata},
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
};
use user::{USER, as_effective};

fn main() -> Result<()> {
    set_dumpable(false)?;

    let self_path = PathBuf::from("/usr/share/antimony/utilities/antimony-lockdown");
    let real = USER.real.as_raw();
    let effective = USER.effective.as_raw();

    let antimony = metadata("/usr/bin/antimony")?.uid();
    let lockdown = self_path.metadata()?.uid();

    // We don't want other users running as Lockdown, since they can access the Lockdown
    // Home store.
    if real != antimony {
        return Err(anyhow!(
            "Only antimony is allowed to run this utility! {real} vs {antimony}"
        ));
    }

    // We only want to be running from the system installation to avoid misconfiguration.
    if fs::read_link("/proc/self/exe")? != self_path {
        return Err(anyhow!(
            "Lockdown must be run from the system installation!"
        ));
    }

    // We want to ensure we are actually running as the lockdown-user, otherwise
    // this doesn't confer any security benefit.
    if effective != lockdown {
        return Err(anyhow!(
            "Lockdown user is not configured correctly! {effective} vs {lockdown}"
        ));
    }

    // The Lockdown user has to make the HOME itself.
    if let Ok(home) = env::var("LOCKDOWN_HOME") {
        let path = confined_join(Path::new("/usr/share/antimony/lockdown"), &home)?;
        as_effective!({ create_path(path.as_path()) })?;
    }

    // Digest the arguments and pass them to bubblewrap.
    let arguments: Vec<_> = env::args().collect();
    let handle = Spawner::which::<AntimonyWhich>("bwrap")?
        .mode(user::Mode::Effective)
        .args(&arguments[1..]);

    // Pass all FDs Antimony tells us to. Invalid or duplicate descriptors are
    // skipped
    let mut seen = Set::<i32>::default();
    let fds: Vec<OwnedFd> = env::var("FDS")
        .unwrap_or_default()
        .split(',')
        .filter_map(|fd: &str| -> Option<i32> { fd.parse::<i32>().ok() })
        .filter(|fd| *fd > 0 && seen.insert(*fd))
        .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
        .collect();

    handle.fds(fds).spawn()?.wait()?;
    Ok(())
}
