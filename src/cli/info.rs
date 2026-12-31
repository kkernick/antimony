//! Edit profiles/features, Create New Ones, and Modify the Default.
#![allow(clippy::missing_errors_doc)]

use {
    crate::{
        fab::bin::ParseReturn,
        shared::{
            Set,
            feature::Feature,
            find::DirMap,
            landlock::{RO, RW, RX, WX},
            profile::Profile,
            seccomp::SeccompPolicy,
            store::{CACHE_STORE, Object, SYSTEM_STORE, StoreType, USER_STORE},
        },
    },
    anyhow::Result,
    clap::ValueHint,
    console::style,
    landlock::ruleset::{Filesystem, Flag, NamespaceType, Network, Scope},
    log::error,
    seccomp::syscall::Syscall,
    similar::{Algorithm, TextDiff},
};

#[derive(clap::Args)]
#[allow(clippy::struct_excessive_bools)]
pub struct Args {
    /// The object to display information on. Default to everything.
    #[arg(value_hint = ValueHint::CommandName)]
    name: Option<String>,

    /// Target the feature set rather than the profile set.
    #[arg(short, long, default_value = "profile")]
    pub object: Object,

    /// Display the difference between system and user profiles/features.
    /// Does nothing for other object types
    #[arg(short, long)]
    pub diff: bool,

    /// Target a specific store. By default, the store is chosen based on the object type.
    ///
    /// Profile/Feature => User Store, Falling back to System Store
    /// Else => Cache Store
    ///
    /// Note that not all objects are stored in each store.
    #[arg(short, long)]
    pub store: Option<StoreType>,

    /// Display Landlock compatibility. Overrides all other options
    #[arg(long)]
    pub landlock: bool,
}

impl Args {
    #[allow(clippy::too_many_lines)]
    pub fn run(self) -> Result<()> {
        let object = self.object;

        if self.landlock {
            let msg = |supported: bool, name: &str, at: &str, dt: &str| {
                if supported {
                    println!("{}: {at}", style(name).green());
                } else {
                    println!("{}: {dt}", style(name).red());
                }
            };

            println!("{}", style("=== Path Restrictions ===").bold());
            for (name, set) in [("RO", *RO), ("RW", *RW), ("RX", *RX), ("WX", *WX)] {
                msg(
                    set.iter().all(Filesystem::supported),
                    name,
                    "All properties are supported on this kernel.",
                    "One or more properties are unsupported on this kernel. Landlock may only be able to partially enforce this scheme!",
                );
            }
            msg(
                [Filesystem::MakeSock, Filesystem::Unix].iter().all(|p| p.supported()),
                "Sockets",
                "Landlock can enforce which socket paths the sandbox can connect to.",
                "Landlock may be only able to partially enforce socket connection/creation.",
            );
            msg(
                Filesystem::Ioctl.supported(),
                "Ioctl",
                "Landlock can enforce device paths that can be issued ioctl commands",
                "Landlock cannot restrict ioctl commands.",
            );

            println!("{}", style("\n=== IPC Restrictions ===").bold());
            msg(
                [Scope::NoSignals, Scope::NoSockets].iter().all(|p| p.supported()),
                "Scopes",
                "Landlock can prevent communication to non-confined processes.",
                "Landlock may be only able to partially deny communication to non-confined processes.",
            );
            msg(
                [Network::BindTCP, Network::BindUDP].iter().all(|p| p.supported()),
                "Port Binding",
                "Landlock can enforce local port bindings.",
                "Landlock may be only able to partially deny local port binding, either not at all, or only TCP",
            );
            msg(
                [Network::ConnectTCP, Network::SendUDP].iter().all(|p| p.supported()),
                "Port Connection",
                "Landlock can enforce remote port connections.",
                "Landlock may only be able to partially deny remote port connections, either not at all, or only TCP",
            );

            println!("{}", style("\n=== Flags ===").bold());
            msg(
                Flag::TSync.supported(),
                "TSync",
                "Landlock can enforce thread synchronization.",
                "Landlock cannot enforce thread synchronization. This is unlikely to be a security issue, as the policy is enforced before the application is launched.",
            );
            println!("{}", style("\n=== Namespaces ===").bold());
            msg(
                NamespaceType::all().supported(),
                "Namespace",
                "Landlock can enforce namespace creation.",
                "Landlock cannot enforce namespace creation.",
            );
        } else if matches!(object, Object::Seccomp) {
            if let Some(name) = self.name {
                let policy = SeccompPolicy::load(&name);

                println!("{}", style("\n=== Binaries ===").bold());
                for (binary, syscalls) in policy.binaries {
                    let mut syscalls: Vec<_> = syscalls
                        .into_iter()
                        .map(Syscall::get_name)
                        .filter_map(Result::ok)
                        .collect();
                    syscalls.sort();
                    println!(
                        "{} => {}",
                        style(binary).italic().magenta(),
                        style(syscalls.join(" ")).bold()
                    );
                }

                println!("{}", style("\n=== Network ===").bold());
                println!("URLS: {}", policy.allow_urls.into_iter().collect::<Vec<_>>().join(" "));
            } else {
                // Get information on everything in the store.
                // Profile info.
                println!("{}", style("\n=== Profiles ===").bold());
                // Collected here so each policy is only loaded once.
                let mut binaries: Vec<(String, Vec<String>)> = Vec::new();
                if let Ok(profiles) = USER_STORE.borrow().get(Object::Seccomp) {
                    for profile in profiles {
                        let policy = SeccompPolicy::load(&profile);

                        println!("{}:", style(profile).italic().magenta());
                        println!("\tBinaries:");
                        for binary in policy.binaries.keys() {
                            println!("\t\t - {}", style(binary).italic());
                        }
                        println!("\tPermitted URLs:");
                        for url in policy.allow_urls {
                            println!("\t\t - {}", style(url).underlined().green());
                        }
                        println!("\tBlocked URLs:");
                        for url in policy.deny_urls {
                            println!("\t\t - {}", style(url).underlined().red());
                        }
                        for (path, calls) in policy.binaries {
                            let mut syscalls: Vec<_> =
                                calls.into_iter().filter_map(|e| Syscall::get_name(e).ok()).collect();
                            syscalls.sort();
                            binaries.push((path, syscalls));
                        }
                    }
                }

                // Binary information.
                println!("{}", style("\n=== Binaries ===").bold());
                for (path, syscalls) in binaries {
                    println!(
                        "{} => {}",
                        style(path).italic().magenta(),
                        style(syscalls.join(" ")).bold()
                    );
                    println!();
                }
            }
        } else {
            // Decode an object into a string
            let decode_object = |bytes: Vec<u8>, store: StoreType| -> Result<String> {
                Ok(match self.object {
                    // Profiles and feature are TOML in the User/System, but Bitcode in the Cache
                    Object::Profile => match store {
                        StoreType::User | StoreType::System => String::from_utf8(bytes)?,
                        StoreType::Cache => {
                            format!("{:?}", bitcode::decode::<Profile>(&bytes)?)
                        }
                    },
                    Object::Feature => match store {
                        StoreType::User | StoreType::System => String::from_utf8(bytes)?,
                        StoreType::Cache => {
                            format!("{:?}", bitcode::decode::<Feature>(&bytes)?)
                        }
                    },

                    // Everything else is bitcode based on its struct
                    Object::Directory | Object::Library => {
                        format!("{:?}", bitcode::decode::<Set<String>>(&bytes)?)
                    }
                    Object::Binary => {
                        format!("{:?}", bitcode::decode::<ParseReturn>(&bytes)?)
                    }
                    Object::Search => format!("{:?}", bitcode::decode::<DirMap>(&bytes)?),
                    Object::Seccomp => {
                        format!("{:?}", bitcode::decode::<SeccompPolicy>(&bytes)?)
                    }
                })
            };

            let info_dump = |name: &str| -> Option<String> {
                let user = USER_STORE.borrow().bytes(name, object);
                let system = SYSTEM_STORE.borrow().bytes(name, object);
                let cache = CACHE_STORE.borrow().bytes(name, object);

                if self.diff {
                    if !matches!(self.object, Object::Profile | Object::Feature) {
                        error!("Can only diff Profiles and Features!");
                        None
                    } else if let Ok(user) = user
                        && let Ok(user) = decode_object(user, StoreType::User)
                    {
                        if let Ok(system) = system
                            && let Ok(system) = decode_object(system, StoreType::System)
                        {
                            if user == system {
                                Some(format!("REDUNDANT USER\n{user}"))

                            // If we have a valid user and system profile, diff them.
                            } else {
                                Some(
                                    TextDiff::configure()
                                        .algorithm(Algorithm::Patience)
                                        .diff_lines(&system, &user)
                                        .unified_diff()
                                        .to_string(),
                                )
                            }

                        // If the system profile errors, there is none and this is a user-only profile
                        } else {
                            Some(format!("USER\n{user}"))
                        }

                    // If we have a user profile error, then the diff makes no sense, error
                    } else {
                        None
                    }

                // Otherwise, with an explicit store, use that and return the result unconditionally.
                } else if let Some(store) = self.store {
                    match store {
                        StoreType::System if let Ok(system) = system => decode_object(system, store).ok(),
                        StoreType::User if let Ok(user) = user => decode_object(user, store).ok(),
                        StoreType::Cache if let Ok(cache) = cache => decode_object(cache, store).ok(),
                        _ => None,
                    }

                // Otherwise, try from user, to system, to cache for a valid profile.
                // This catches most usages.
                } else if let Ok(user) = user
                    && let Ok(user) = decode_object(user, StoreType::User)
                {
                    Some(user)
                } else if let Ok(system) = system
                    && let Ok(system) = decode_object(system, StoreType::System)
                {
                    Some(system)
                } else if let Ok(cache) = cache
                    && let Ok(cache) = decode_object(cache, StoreType::Cache)
                {
                    Some(cache)
                } else {
                    Some(format!("No such {}: {name}", object.name()))
                }
            };

            let print = |name: &str, out: String| {
                if out.starts_with("USER") {
                    println!("\n{}", style(format!("=== {name} (User) ===")).bold().italic());
                } else {
                    println!("\n{}", style(format!("=== {name} ===")).bold());
                }

                out.lines().for_each(|line| {
                    if line.starts_with('+') {
                        println!("{}", style(line).green());
                    } else if line.starts_with('-') {
                        println!("{}", style(line).red());
                    } else if !line.starts_with('@') && line != "USER" {
                        println!("{line}");
                    }
                });
            };

            if let Some(name) = self.name {
                if let Some(info) = info_dump(&name) {
                    print(&name, info);
                }
            } else if let Some(store) = self.store {
                match store {
                    StoreType::User => USER_STORE.borrow().get(object)?.iter().for_each(|name| {
                        if let Some(info) = info_dump(name) {
                            print(name, info);
                        }
                    }),
                    StoreType::System => {
                        SYSTEM_STORE.borrow().get(object)?.iter().for_each(|name| {
                            if let Some(info) = info_dump(name) {
                                print(name, info);
                            }
                        });
                    }
                    StoreType::Cache => CACHE_STORE.borrow().get(object)?.iter().for_each(|name| {
                        if let Some(info) = info_dump(name) {
                            print(name, info);
                        }
                    }),
                }
            } else if let Ok(user) = USER_STORE.borrow().get(object) {
                SYSTEM_STORE.borrow().get(object)?.union(&user).for_each(|name| {
                    if let Some(info) = info_dump(name) {
                        print(name, info);
                    }
                });
            } else if let Ok(system) = SYSTEM_STORE.borrow().get(object) {
                for name in &system {
                    if let Some(info) = info_dump(name) {
                        print(name, info);
                    }
                }
            } else {
                CACHE_STORE.borrow().get(object)?.iter().for_each(|name| {
                    if let Some(info) = info_dump(name) {
                        print(name, info);
                    }
                });
            }
        }
        Ok(())
    }
}
