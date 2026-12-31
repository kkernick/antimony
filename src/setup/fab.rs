//! Set up the fabricators.

use {
    crate::{
        fab::{self, FabInfo},
        shared::{
            create_parent,
            env::{AT_UID, USER_NAME},
        },
        timer,
    },
    anyhow::Result,
    user::as_effective,
};

pub fn setup(args: &mut super::Args) -> Result<()> {
    let cmd_cache = if user::user().real == *AT_UID {
        None
    } else {
        // The fabricators are cached, but on disk.
        let cmd_cache = args.sys_dir.join(USER_NAME.as_str()).join("cmd.cache");
        if cmd_cache.exists() && args.handle.cache_read(&cmd_cache).is_ok() {
            return Ok(());
        }
        as_effective!(create_parent(cmd_cache.as_path()))?;
        Some(cmd_cache)
    };

    let mut info = FabInfo {
        profile: &mut args.profile,
        handle: &args.handle,
        instance: args.instance,
        sys_dir: &args.sys_dir,
        policy: &mut args.policy,
    };

    // Start caching.
    args.handle.cache_start()?;

    // These can't be readily done in parallel, since
    // the heaviest ones (bin and lib) rely on each other.
    fab::POOL.install(|| -> Result<()> {
        timer!("::fab::files", fab::files::fabricate(&mut info))?;
        timer!("::fab::bin", fab::bin::fabricate(&mut info))?;
        timer!("::fab::lib", fab::lib::fabricate(&mut info))?;
        timer!("::fab::ns", fab::ns::fabricate(&mut info))?;
        timer!("::fab::dev", fab::dev::fabricate(&mut info)?);
        Ok(())
    })?;

    // If we're running entirely as antimony, don't write the cache
    if let Some(cmd_cache) = cmd_cache {
        as_effective!(args.handle.cache_write(&cmd_cache))?;
    }

    Ok(())
}
