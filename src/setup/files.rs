#![allow(clippy::missing_docs_in_private_items)]

use crate::{
    fab::{localize_path, resolve},
    shared::{
        Set, create_parent, direct_path,
        landlock::{LandlockPolicy, update_policy},
        profile::{
            files::{FILE_MODES, FileMode},
            home::HomePolicy,
        },
    },
};
use anyhow::Result;
use landlock::ruleset::Filesystem;
use log::warn;
use spawn::Spawner;
use std::{
    borrow::Cow,
    fs::File,
    io::Write,
    os::fd::{AsRawFd, OwnedFd},
    path::Path,
};
use user::{USER, as_effective};

/// Open a file and pass it as executable to the sandbox.
#[inline]
fn get_x(
    src: Option<Cow<'_, str>>,
    dst: &str,
    handle: &Spawner,
    policy: &mut Option<LandlockPolicy>,
) -> Result<()> {
    let src = src.unwrap_or(Cow::Borrowed(dst));
    let fd = OwnedFd::from(File::open(src.as_ref())?);
    handle.args_i(["--file", &format!("{}", fd.as_raw_fd()), dst]);
    handle.fd_i(fd);
    handle.args_i(["--chmod", "555", dst]);
    if let Some(policy) = policy
        && let Some(parent) = Path::new(dst).parent()
    {
        update_policy(
            parent,
            policy,
            [
                Filesystem::Execute,
                Filesystem::ReadFile,
                Filesystem::ReadDir,
            ],
        );
    }
    Ok(())
}

#[inline]
fn lockdown_file(
    src: Option<Cow<'_, str>>,
    dst: &str,
    handle: &Spawner,
    ro: bool,
    policy: &mut Option<LandlockPolicy>,
) {
    let src = src.unwrap_or(Cow::Borrowed(dst));
    let path = Path::new(src.as_ref());
    if !path.exists() {
        return;
    }

    if !path.is_file() {
        warn!("Lockdown can only pass user files. {src} is being ignored");
        return;
    }

    let fd = match File::open(src.as_ref()) {
        Ok(file) => OwnedFd::from(file),
        Err(e) => {
            warn!("Could not open file {src}: {e}.");
            return;
        }
    };

    handle.args_i(["--file", &format!("{}", fd.as_raw_fd()), dst]);
    handle.fd_i(fd);
    handle.args_i(["--chmod", if ro { "444" } else { "666" }, dst]);
    if let Some(policy) = policy
        && let Some(parent) = Path::new(dst).parent()
    {
        let mut allowed = Set::default();
        allowed.insert(Filesystem::ReadFile);
        if !ro {
            allowed.extend([Filesystem::WriteFile, Filesystem::Truncate]);
        }
        policy
            .paths
            .get_or_insert_default()
            .entry(parent.to_string_lossy().into_owned())
            .or_default()
            .extend(allowed);
    }
}

/// Add a file to the sandbox.
pub fn add_file(
    handle: &Spawner,
    file: &str,
    contents: &str,
    op: FileMode,
    policy: &mut Option<LandlockPolicy>,
    sys_dir: &Path,
) -> Result<()> {
    let path = direct_path(file, sys_dir);
    create_parent(path.as_path())?;
    if let Ok(mut file) = File::create_new(&path) {
        let contents = resolve(Cow::Borrowed(contents));
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
    }
    let fd = OwnedFd::from(File::open(path)?);
    handle.args_i(["--file", &format!("{}", fd.as_raw_fd()), file]);
    handle.fd_i(fd);
    handle.args_i(["--chmod", op.chmod(), file]);
    if let Some(policy) = policy
        && let Some(parent) = Path::new(file).parent()
    {
        let mut allowed = Set::default();
        allowed.insert(Filesystem::ReadFile);
        if op == FileMode::ReadWrite {
            allowed.extend([Filesystem::WriteFile, Filesystem::Truncate]);
        }
        if op == FileMode::Executable {
            allowed.extend([Filesystem::ReadDir, Filesystem::Execute]);
        }
        policy
            .paths
            .get_or_insert_default()
            .entry(parent.to_string_lossy().into_owned())
            .or_default()
            .extend(allowed);
    }
    Ok(())
}

pub fn setup(args: &mut super::Args) -> Result<()> {
    // Add direct files.

    // Grab the lockdown value
    let lockdown = args.profile.lockdown.unwrap_or(false);

    if lockdown
        && let Some(home) = &args.profile.home
        && let Some(policy) = home.policy
        && policy == HomePolicy::Enabled
    {
        let suffix = format!("{}/{}", USER.real.as_raw(), args.name);
        let path = format!("/usr/share/antimony/lockdown/{suffix}");
        args.handle.env_i("LOCKDOWN_HOME", suffix);
        args.handle.args_i(["--bind", &path, "/home/antimony"]);
    }

    if let Some(files) = &mut args.profile.files {
        if let Some(user) = &mut files.user {
            if let Some(exe) = user.remove(&FileMode::Executable) {
                exe.into_iter().try_for_each(|file| {
                    let (src, dest) = localize_path(&file, true)?;
                    get_x(src, &dest, &args.handle, &mut args.policy)
                })?;
            }

            // Lockdown takes all user files and passes them as FDs. Folders are not supported.
            if lockdown {
                if let Some(ro) = user.remove(&FileMode::ReadOnly) {
                    for file in ro {
                        let (src, dest) = localize_path(&file, true)?;
                        lockdown_file(src, &dest, &args.handle, true, &mut args.policy);
                    }
                }
                if let Some(rw) = user.remove(&FileMode::ReadWrite) {
                    for file in rw {
                        let (src, dest) = localize_path(&file, true)?;
                        lockdown_file(src, &dest, &args.handle, false, &mut args.policy);
                    }
                }
            }
        }

        if let Some(system) = &mut files.platform
            && let Some(exe) = system.remove(&FileMode::Executable)
        {
            exe.into_iter()
                .try_for_each(|file| get_x(None, &file, &args.handle, &mut args.policy))?;
        }

        if let Some(system) = &mut files.resources
            && let Some(exe) = system.remove(&FileMode::Executable)
        {
            exe.into_iter()
                .try_for_each(|file| get_x(None, &file, &args.handle, &mut args.policy))?;
        }

        if let Some(direct) = &mut files.direct {
            as_effective!(Result<()>, {
                for mode in FILE_MODES {
                    if let Some(files) = direct.get(&mode) {
                        files.iter().try_for_each(|(file, contents)| {
                            add_file(
                                &args.handle,
                                file,
                                contents,
                                mode,
                                &mut args.policy,
                                &args.sys_dir,
                            )
                        })?;
                    }
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}
