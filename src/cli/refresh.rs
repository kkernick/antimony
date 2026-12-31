//! Refresh installed profiles.
#![allow(clippy::missing_errors_doc)]

use {
    crate::{
        cli::run,
        setup::setup_with,
        shared::{
            Set,
            env::{CACHE_DIR, HOME_PATH, RUNTIME_DIR},
            profile::Profile,
            remove_directory,
            store::{self, CACHE_STORE, Object, mem},
        },
    },
    anyhow::Result,
    clap::ValueHint,
    console::{Term, style},
    std::{fs, io},
    user::as_effective,
};

#[derive(clap::Args)]
pub struct Args {
    /// Run a profile, but refresh its contents.
    /// If not defined, all profiles are refreshed, but nothing is run.
    #[arg(value_hint = ValueHint::CommandName)]
    pub profile: Option<String>,

    /// Just delete the cache, don't repopulate.
    #[arg(short, long)]
    pub dry: bool,

    /// Delete the entire Cache directory. Will break any instance currently running!
    #[arg(long)]
    pub hard: bool,

    /// Refresh from the Cache Store, rather than integrated profiles.
    /// Useful for package manager hooks.
    #[arg(long, conflicts_with = "profile")]
    pub system: bool,

    /// Run arguments
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub passthrough: Option<Vec<String>>,
}
impl Args {
    /// Refresh a profile and all it's configurations
    #[allow(clippy::needless_pass_by_value)]
    fn refresh(name: &str, config: Option<String>, terminal: &Term) -> Result<()> {
        let args = run::Args {
            name: name.to_owned(),
            dry: true,
            refresh: true,
            config: config.clone(),
            ..Default::default()
        };
        let result = args.refresh();
        terminal.clear_last_lines(1)?;
        if let Err(e) = result {
            eprintln!("{}", style(format!("Failed to refresh {name}: {e}")).red());
        }
        if config.is_none()
            && let Ok(profile) = store::load::<Profile>(name, Object::Profile)
            && let Some(configuration) = profile.configuration
        {
            for (conf, _) in configuration {
                println!("Refreshing {} ({conf})", style(&name).bold());
                Self::refresh(name, Some(conf), terminal)?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    pub fn run(self) -> Result<()> {
        if self.hard {
            as_effective!({
                for cache in fs::read_dir(CACHE_DIR.as_path())? {
                    let cache = cache?.path();
                    if cache.is_dir() {
                        fs::remove_dir_all(cache)?;
                    } else {
                        fs::remove_file(cache)?;
                    }
                }
                anyhow::Ok(())
            })?;
            let runtime = RUNTIME_DIR.join("antimony");
            if runtime.exists() {
                fs::remove_dir_all(runtime)?;
            }
        } else if self.profile.is_none()
            && let Ok(iter) = fs::read_dir(CACHE_DIR.join("run"))
        {
            let runtime = RUNTIME_DIR.join("antimony");
            match fs::read_dir(runtime.as_path()) {
                Ok(dir) => {
                    let session: Set<String> = dir
                        .filter_map(Result::ok)
                        .filter_map(|f| f.file_name().into_string().ok())
                        .collect();

                    for hash in iter.filter_map(Result::ok) {
                        let Ok(dir) = fs::read_dir(hash.path()) else {
                            log::warn!("Skipping unreadable cache directory {}", hash.path().display());
                            continue;
                        };
                        let saved: Set<String> = dir
                            .filter_map(Result::ok)
                            .filter_map(|f| f.file_name().into_string().ok())
                            .collect();

                        if let Err(e) = as_effective!(Result<(), io::Error>, {
                            for stale in saved.difference(&session) {
                                let cache = CACHE_DIR.join("run").join(stale);
                                remove_directory(cache.as_path())?;
                            }
                            Ok(())
                        }) {
                            log::warn!("Failed to remove stale cache entries: {e}");
                        }
                    }
                }
                Err(e) => {
                    log::warn!("Failed to read runtime directory {}: {e}", runtime.display());
                }
            }
        }

        // If a single profile exist, refresh it and it alone.
        if let Some(profile) = self.profile {
            store::CACHE.lock().replace(false);

            let mut args = self.passthrough.map_or_else(run::Args::default, |passthrough| {
                run::Args::from_vec(&profile, passthrough)
            });

            args.refresh = true;
            args.dry = self.dry;
            args.name = profile;
            args.run()?;

        // If not dry, repopulate the cache.
        } else if !self.dry {
            let terminal = Term::stdout();
            if self.system {
                if let Ok(profiles) = CACHE_STORE.borrow().get(Object::Profile) {
                    store::CACHE.lock().replace(false);
                    for hash in profiles {
                        let bytes = CACHE_STORE.borrow().bytes(&hash, Object::Profile)?;
                        let p: Profile = match bitcode::decode(&bytes) {
                            Ok(p) => p,
                            Err(e) => {
                                log::warn!("Skipping unreadable cache store profile {hash}: {e}");
                                continue;
                            }
                        };

                        // Entries without a name are stale (they predate the name
                        // field, or were dumped while it was being dropped).
                        // Refreshing them would resolve the profile as unnamed,
                        // so skip them rather than crawling with an empty name.
                        if p.name.is_empty() {
                            log::warn!(
                                "Skipping unnamed cache store profile {hash}; run `antimony refresh` to repopulate it"
                            );
                            continue;
                        }

                        println!("Refreshing {} ({})", style(&hash).bold(), p.name);
                        setup_with(
                            p,
                            &hash,
                            &mut run::Args {
                                dry: true,
                                refresh: true,
                                ..Default::default()
                            },
                            true,
                        )?;
                    }
                }
            } else {
                store::CACHE.lock().replace(false);
                let bin = HOME_PATH.join(".local").join("bin");
                let profiles: Vec<String> = fs::read_dir(bin)?
                    .filter_map(|file| {
                        if let Ok(file) = file {
                            let file = file.path();
                            if let Ok(dest) = fs::read_link(&file)
                                && dest.ends_with("antimony")
                                && let Some(name) = file.file_name()
                            {
                                let name = name.to_string_lossy();
                                return Some(name.into_owned());
                            }
                        }
                        None
                    })
                    .collect();

                profiles.into_iter().try_for_each(|name| -> Result<()> {
                    println!("Refreshing {}", style(&name).bold());
                    Self::refresh(&name, None, &terminal)?;
                    Ok(())
                })?;
            }

            println!("Flushing to disk");
            mem::flush();
            terminal.clear_last_lines(1)?;
        }
        Ok(())
    }
}
