//! The main Antimony executable.

use {
    antimony::{
        cli::{self, Command, run::arg_parse},
        shared, timer,
    },
    anyhow::Result,
    clap::Parser,
    nix::sys::prctl::set_dumpable,
    std::env,
    user::Mode,
};

fn main() -> Result<()> {
    set_dumpable(false)?;

    // Unfortunately, there is only a finite about of things that need
    // Effective Access (The Configuration Store, SOF), and only a handful
    // actual need write-permission.
    //
    // In contrast, there are countably infinite things that the Real user
    // needs access for. Their home, their runtime directory, temp, whatever
    // mounts they may have installed, and whatever else they may have setup.
    // We cannot account for it, and up until now the solution has been simply
    // to choke hot-loops with our thread-safe `as_real` macros. Performance
    // considerations require us to change how Antimony operates.
    if user::user().real.is_root() {
        // No thread pool has been installed, nor any ENVs tracking state.
        // We don't want root access.
        unsafe {
            user::drop(Mode::Effective)?;
            env::set_var("HOME", "/tmp");
        }
    } else {
        user::set(user::Mode::Real)?;
    }

    notify::init()?;
    notify::set_notifier(Box::new(shared::logger))?;

    let ret = match arg_parse() {
        Ok(()) => Ok(()),
        Err((_, true)) => match timer!("::cli", cli::Cli::parse()).command {
            Command::Run(args) => args.run(),
            Command::Edit(args) => args.run(),
            Command::Refresh(args) => args.run(),
            Command::Integrate(args) => args.run(),
            Command::Remove(args) => args.run(),
            Command::Export(args) => args.run(),
            Command::Import(args) => args.run(),
            Command::Info(args) => args.run(),
        },
        Err((e, false)) => Err(e),
    };

    #[cfg(debug_assertions)]
    #[allow(clippy::absolute_paths)]
    {
        let mut total = std::num::Saturating(0u128);
        let mut sorted = shared::TIME_MAP
            .iter()
            .map(|r| {
                total += *r.value();
                (r.key().to_owned(), *r.value())
            })
            .collect::<Vec<_>>();
        sorted.sort_by_key(|a| a.1);
        sorted.reverse();
        for (k, v) in sorted {
            use std::ops::Div;

            let weight = (v * std::num::Saturating(100)).div(total.max(std::num::Saturating(1)));
            log::info!("{k} => {v} ({weight}%)");
        }

        log::info!("TOTAL => {total}");
    }

    ret
}
