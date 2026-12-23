#![allow(clippy::missing_errors_doc)]

use crate::{
    fab::{localize_home, localize_path, resolve},
    shared::{
        env::HOME,
        landlock::{LandlockPolicy, RO, RW, RX, WX},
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
            FileMode::ReadOnly => policy.update(parent, *RO),
            FileMode::ReadWrite => policy.update(parent, *RW),
            FileMode::Executable => {
                policy.update(parent, Filesystem::ReadFile | Filesystem::Execute);
            }
            FileMode::ExecWrite => policy.update(parent, *WX),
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
                    policy.update(dest, *RW);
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
                    policy.update(parent, *RO);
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
                    FileMode::ReadOnly => policy.update(dest, *RO),
                    FileMode::ReadWrite => policy.update(dest, *RW),
                    FileMode::Executable => policy.update(dest, *RX),
                    FileMode::ExecWrite => policy.update(dest, *WX),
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
