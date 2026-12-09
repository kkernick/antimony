#![allow(clippy::missing_docs_in_private_items)]

use crate::{
    fab::{files::localize, localize_home},
    shared::{env::HOME, profile::files::FILE_MODES},
};
use anyhow::Result;
use std::env;

#[inline]
pub fn setup(args: &mut super::Args) -> Result<()> {
    if let Some(env) = &args.profile.environment {
        for (key, val) in env {
            let mut val = val.replacen(HOME.as_str(), "/home/antimony", 1);
            if let Some(env) = val.strip_prefix('$') {
                val = env::var(env).unwrap_or(val);
            }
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
