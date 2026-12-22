//! Edit profiles/features, Create New Ones, and Modify the Default.
#![allow(clippy::missing_errors_doc)]

use crate::{
    fab::bin::ParseReturn,
    shared::{
        Set,
        find::DirMap,
        landlock::{RO, RW, RX, WX},
        store::{CACHE_STORE, Object, SYSTEM_STORE, USER_STORE},
        syscalls,
    },
};
use anyhow::Result;
use clap::ValueHint;
use console::style;
use landlock::ruleset::{Filesystem, Flag, NamespaceType, Network, Scope};
use seccomp::syscall::Syscall;
use similar::{Algorithm, TextDiff};

#[derive(clap::Args, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct Args {
    /// The object to display information on. Default to everything.
    #[arg(value_hint = ValueHint::CommandName)]
    name: Option<String>,

    /// Target the feature set rather than the profile set.
    #[arg(short, long)]
    pub object: Option<Object>,

    /// Display the difference between system and user profiles.
    #[arg(short, long)]
    pub diff: bool,

    /// Target the system set rather than the user set.
    #[arg(short, long)]
    pub system: bool,

    /// Display Landlock compatibility. Overrides all other options
    #[arg(long)]
    pub landlock: bool,
}

impl Args {
    #[allow(clippy::too_many_lines)]
    pub fn run(self) -> Result<()> {
        let object = self.object.unwrap_or(Object::Profile);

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
                [Filesystem::MakeSock, Filesystem::Unix]
                    .iter()
                    .all(|p| p.supported()),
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
                [Scope::NoSignals, Scope::NoSockets]
                    .iter()
                    .all(|p| p.supported()),
                "Scopes",
                "Landlock can prevent communication to non-confined processes.",
                "Landlock may be only able to partially deny communication to non-confined processes.",
            );
            msg(
                [Network::BindTCP, Network::BindUDP]
                    .iter()
                    .all(|p| p.supported()),
                "Port Binding",
                "Landlock can enforce local port bindings.",
                "Landlock may be only able to partially deny local port binding, either not at all, or only TCP",
            );
            msg(
                [Network::ConnectTCP, Network::SendUDP]
                    .iter()
                    .all(|p| p.supported()),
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
                let policy = syscalls::SeccompPolicy::load(&name);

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
                println!(
                    "URLS: {}",
                    policy.allow_urls.into_iter().collect::<Vec<_>>().join(" ")
                );
            } else {
                // Get information on everything in the store.
                // Profile info.
                println!("{}", style("\n=== Profiles ===").bold());
                if let Ok(profiles) = USER_STORE.borrow().get(Object::Seccomp) {
                    for profile in profiles {
                        let policy = syscalls::SeccompPolicy::load(&profile);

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
                    }
                }

                // Binary information.
                println!("{}", style("\n=== Binaries ===").bold());
                if let Ok(profiles) = USER_STORE.borrow().get(Object::Seccomp) {
                    for profile in profiles {
                        let policy = syscalls::SeccompPolicy::load(&profile);
                        for (path, calls) in policy.binaries {
                            let mut syscalls: Vec<_> = calls
                                .into_iter()
                                .filter_map(|e| Syscall::get_name(e).ok())
                                .collect();
                            syscalls.sort();
                            println!(
                                "{} => {}",
                                style(path).italic().magenta(),
                                style(syscalls.join(" ")).bold()
                            );
                            println!();
                        }
                    }
                }
            }
        } else {
            let info_dump = |name: &str| -> Option<String> {
                let user = USER_STORE.borrow().bytes(name, object);
                let system = SYSTEM_STORE.borrow().bytes(name, object);
                let cache = CACHE_STORE.borrow().bytes(name, object);

                if let Ok(user) = user
                    && !self.system
                {
                    if self.diff {
                        if name != "default"
                            && let Ok(system) = system
                            && user != system
                        {
                            Some(
                                TextDiff::configure()
                                    .algorithm(Algorithm::Patience)
                                    .diff_lines(
                                        String::from_utf8_lossy(&system),
                                        String::from_utf8_lossy(&user),
                                    )
                                    .unified_diff()
                                    .to_string(),
                            )
                        } else {
                            None
                        }
                    } else if system.is_err() {
                        Some(format!("USER\n{}", String::from_utf8_lossy(&user)))
                    } else {
                        Some(String::from_utf8_lossy_owned(user))
                    }
                } else if let Ok(system) = system {
                    if self.diff {
                        None
                    } else {
                        Some(String::from_utf8_lossy_owned(system))
                    }
                } else if let Ok(cache) = cache
                    && matches!(
                        object,
                        Object::Binary | Object::Directory | Object::Search | Object::Library
                    )
                {
                    match object {
                        Object::Directory | Object::Library
                            if let Ok(d) = bitcode::decode::<Set<String>>(cache.as_slice()) =>
                        {
                            Some(format!("{d:?}"))
                        }
                        Object::Binary
                            if let Ok(d) = bitcode::decode::<ParseReturn>(cache.as_slice()) =>
                        {
                            Some(format!("{d:?}"))
                        }

                        Object::Search
                            if let Ok(d) = bitcode::decode::<DirMap>(cache.as_slice()) =>
                        {
                            Some(format!("{d:?}"))
                        }
                        _ => Some(format!("Invalid object: {name}")),
                    }
                } else {
                    Some(format!("No such {}: name", object.name()))
                }
            };

            let print = |name: &str, out: String| {
                if out.starts_with("USER") {
                    println!(
                        "\n{}",
                        style(format!("=== {name} (User) ===")).bold().italic()
                    );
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

            if let Some(name) = self.name
                && let Some(info) = info_dump(&name)
            {
                print(&name, info);
            } else if let Ok(user) = USER_STORE.borrow().get(object) {
                SYSTEM_STORE
                    .borrow()
                    .get(object)?
                    .union(&user)
                    .for_each(|name| {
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
