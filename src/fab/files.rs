#![allow(clippy::missing_errors_doc)]

use crate::{
    fab::{localize_home, localize_path, resolve},
    shared::{
        env::HOME,
        landlock::{LandlockPolicy, RO, RW, RX, WX, update_policy},
        profile::files::{FILE_MODES, FileMode},
    },
};
use anyhow::Result;
use landlock::ruleset::Filesystem;
use spawn::Spawner;
use std::{borrow::Cow, path::Path};

/// Localize and bind
#[inline]
pub fn localize(
    mode: FileMode,
    file: &str,
    home: bool,
    handle: &Spawner,
    can_try: bool,
    policy: &mut Option<LandlockPolicy>,
) -> Result<()> {
    let (src, dest) = localize_path(file, home)?;
    if let Some(source) = src {
        handle.args_i([
            Cow::Borrowed(mode.bind(can_try)),
            source,
            Cow::Borrowed(&dest),
        ]);
    } else {
        let resolved = if home && !file.starts_with("/home") {
            Cow::Owned(format!("{}/{file}", HOME.as_str()))
        } else {
            Cow::Borrowed(file)
        };
        handle.args_i([
            Cow::Borrowed(mode.bind(true)),
            resolved,
            Cow::Borrowed(&dest),
        ]);
    }

    if let Some(policy) = policy
        && let Some(parent) = Path::new(&dest).parent()
    {
        match mode {
            FileMode::ReadOnly => update_policy(parent, policy, *RO),
            FileMode::ReadWrite => update_policy(parent, policy, *RW),
            FileMode::Executable => {
                update_policy(parent, policy, Filesystem::ReadFile | Filesystem::Execute);
            }
            FileMode::ExecWrite => update_policy(parent, policy, *WX),
        }
    }

    Ok(())
}

pub fn fabricate(info: &mut super::FabInfo) -> Result<()> {
    if let Some(files) = &info.profile.files {
        if let Some(temp) = &files.temp {
            for temp in temp {
                let (_, dest) = localize_path(temp, false)?;
                info.handle.args_i(["--tmpfs", &dest]);
                if let Some(policy) = info.policy {
                    update_policy(dest, policy, *RW);
                }
            }
        }

        if let Some(links) = &files.links {
            for (src, dst) in links {
                let src = &resolve(src.into());
                let dst = &resolve(dst.into());
                info.handle.args_i(["--symlink", src, dst]);
                if let Some(policy) = info.policy
                    && let Some(parent) = Path::new(dst.as_ref()).parent()
                {
                    update_policy(parent, policy, *RO);
                }
            }
        }

        if !info.profile.lockdown.unwrap_or(false)
            && let Some(user_files) = &files.user
        {
            for mode in FILE_MODES {
                if let Some(files) = user_files.get(&mode) {
                    for file in files {
                        localize(
                            mode,
                            &file.replacen('~', HOME.as_str(), 1),
                            true,
                            info.handle,
                            true,
                            info.policy,
                        )?;
                    }
                }
            }
        }

        if let Some(policy) = info.policy
            && let Some(permissions) = &files.permissions
        {
            for (path, mode) in permissions {
                let (_, dest) = localize_path(path, false)?;
                match mode {
                    FileMode::ReadOnly => update_policy(dest, policy, *RO),
                    FileMode::ReadWrite => update_policy(dest, policy, *RW),
                    FileMode::Executable => update_policy(dest, policy, *RX),
                    FileMode::ExecWrite => update_policy(dest, policy, *WX),
                }
            }
        }

        if let Some(system) = &files.platform {
            for mode in FILE_MODES {
                if let Some(files) = system.get(&mode) {
                    for file in files {
                        localize(mode, file, false, info.handle, true, info.policy)?;
                    }
                }
            }
        }

        if let Some(system) = &files.resources {
            for mode in FILE_MODES {
                if let Some(files) = system.get(&mode) {
                    for file in files {
                        localize(mode, file, false, info.handle, false, info.policy)?;
                    }
                }
            }
        }

        if let Some(overlays) = &files.overlays {
            for overlay in overlays {
                let path = resolve(Cow::Borrowed(overlay.as_str()));
                info.handle.args_i([
                    "--overlay-src",
                    &path,
                    "--tmp-overlay",
                    &localize_home(&path),
                ]);
            }
        }
    }
    Ok(())
}
