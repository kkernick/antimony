use {
    crate::{
        fab::{files::localize, localize_home},
        shared::profile::files::FILE_MODES,
    },
    anyhow::Result,
    std::env,
};

#[inline]
pub fn setup(args: &mut super::Args) -> Result<()> {
    if let Some(env) = &args.profile.environment {
        for (key, val) in env {
            let val = val.strip_prefix('$').map_or_else(
                || val.to_owned(),
                |name| env::var(name).unwrap_or_else(|_| val.to_owned()),
            );
            args.handle.args_i(["--setenv", key, &localize_home(&val)]);
        }
    }

    if let Some(files) = &args.profile.files
        && let Some(runtime) = &files.runtime
    {
        for mode in FILE_MODES {
            if let Some(files) = runtime.get(&mode) {
                for file in files {
                    localize(mode, file, false, &args.handle, true, &mut args.policy)?;
                }
            }
        }
    }
    Ok(())
}
