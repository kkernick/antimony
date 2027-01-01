//! A privilege helper for Antimony that can write hardlinks to the SOF with
//! Protected Hardlinks enforced by the system.

use {
    antimony::fab::lib::add_sof,
    anyhow::{Result, anyhow, bail},
    caps::{CapSet, Capability, has_cap},
    rayon::prelude::*,
    std::{
        collections::VecDeque,
        env,
        fs::metadata,
        os::unix::fs::MetadataExt,
        path::PathBuf,
        sync::atomic::{AtomicBool, Ordering},
    },
};

fn main() -> Result<()> {
    if !has_cap(None, CapSet::Effective, Capability::CAP_FOWNER)? {
        eprintln!("No CAP_FOWNER!");
    }

    let antimony = metadata("/usr/bin/antimony")?.uid();
    let user = user::user();
    let effective = user.effective.as_raw();
    let real = user.real.as_raw();

    if real != antimony {
        bail!("Must be called by Antimony!");
    }

    if effective != antimony {
        bail!("Writer not run as effective! {effective} vs {antimony}");
    }

    let mut args: VecDeque<String> = env::args().collect();
    if args.pop_front().is_some()
        && let Some(sof) = args.pop_front()
        && let Some(cache) = args.pop_front()
    {
        let sof = PathBuf::from(sof);
        let cache = PathBuf::from(cache);
        // Track failures so an incomplete SOF is surfaced to the caller
        // (`write_sof` checks the exit code) rather than silently yielding a
        // sandbox that is missing libraries.
        let failed = AtomicBool::new(false);
        args.par_iter().for_each(|lib| {
            if let Err(e) = add_sof(&sof, lib, &cache) {
                eprintln!("Failed to add {} to SOF: {e}", lib.as_str());
                failed.store(true, Ordering::Relaxed);
            }
        });
        if failed.load(Ordering::Relaxed) {
            bail!("Failed to populate the SOF");
        }
        Ok(())
    } else {
        Err(anyhow!("Usage: antimony-writer [SOF] [Cache] [libraries...]"))
    }
}
