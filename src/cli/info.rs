//! Edit profiles/features, Create New Ones, and Modify the Default.
#![allow(clippy::missing_errors_doc, dead_code)]

use crate::shared::{
    Set,
    landlock::{RO, RW, RX, WX},
    store::{Object, SYSTEM_STORE, USER_STORE},
    syscalls,
};
use anyhow::Result;
use clap::ValueHint;
use console::style;
use landlock::ruleset::{Filesystem, Flag, Network, Scope};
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
    pub feature: bool,

    /// Display the difference between system and user profiles.
    #[arg(short, long)]
    pub diff: bool,

    /// Target the system set rather than the user set.
    #[arg(short, long)]
    pub system: bool,

    /// Display SECCOMP data. Overrides all other options
    #[arg(long)]
    pub seccomp: bool,

    /// Display Landlock compatibility. Overrides all other options
    #[arg(long)]
    pub landlock: bool,
}

impl Args {
    #[allow(clippy::too_many_lines)]
    pub fn run(self) -> Result<()> {
        if self.landlock {
            let msg = |supported: bool, name: &str, at: &str, dt: &str| {
                if supported {
                    println!("{}: {at}", style(name).green());
                } else {
                    println!("{}: {dt}", style(name).red());
                }
            };

            println!("{}", style("=== Path Restrictions ===").bold());
            for (name, set) in [
                ("RO", RO.as_slice()),
                ("RW", RW.as_slice()),
                ("RX", RX.as_slice()),
                ("WX", WX.as_slice()),
            ] {
                msg(
                    set.iter().all(|p| p.supported()),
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
        } else if self.seccomp {
            match self.name {
                // Get Profile/Binary information depending on a path.
                Some(name) => {
                    let urls = syscalls::with_conn(|conn| -> Result<_> {
                        let tx = conn.transaction()?;
                        let urls = syscalls::get_urls(&tx, &name);
                        tx.commit()?;
                        Ok(urls)
                    })?;

                    let calls: Set<i32> = if name.contains('/') {
                        syscalls::with_conn(|conn| -> Result<_> {
                            let tx = conn.transaction()?;
                            let calls = syscalls::get_binary_syscalls(&tx, &name)?;
                            tx.commit()?;
                            Ok(calls)
                        })?
                    } else {
                        let (syscalls, _) = syscalls::get_calls(&name, &Set::default(), None);
                        syscalls.into_iter().collect()
                    };
                    let mut syscalls = calls
                        .into_iter()
                        .filter_map(|e| Syscall::get_name(e).ok())
                        .collect::<Vec<_>>();

                    syscalls.sort();
                    println!(
                        "{} =>\n\tCALLS: {}\n\tURLS: {}",
                        style(name).italic().magenta(),
                        style(syscalls.join(" ")).bold(),
                        urls.into_iter().collect::<Vec<_>>().join(" ")
                    );
                }

                // Get information on everything in the database.
                None => {
                    syscalls::with_conn(|conn| -> Result<()> {
                        let tx = conn.transaction()?;

                        // Profile info.
                        println!("{}", style("\n=== Profiles ===").bold());
                        let mut stmt = tx.prepare("SELECT name FROM profiles")?;
                        for profile in stmt.query_map([], |row| row.get::<_, String>(0))?.flatten()
                        {
                            let mut stmt = tx.prepare(
                                "SELECT b.path
                              FROM profiles p
                              JOIN profile_binaries pb ON pb.profile_id = p.id
                              JOIN binaries b ON b.id = pb.binary_id
                              WHERE p.name = ?1",
                            )?;

                            let binaries: Vec<String> = stmt
                                .query_map([&profile], |row| row.get::<_, String>(0))?
                                .flatten()
                                .collect();

                            let urls: Vec<_> =
                                syscalls::get_urls(&tx, &profile).into_iter().collect();
                            let blocked: Vec<_> =
                                syscalls::denied_urls(&tx, &profile).into_iter().collect();

                            println!("{}:", style(profile).italic().magenta());
                            println!("\tBinaries:");
                            for binary in binaries {
                                println!("\t\t - {}", style(binary).italic());
                            }
                            println!("\tPermitted URLs:");
                            for url in urls {
                                println!("\t\t - {}", style(url).underlined().green());
                            }
                            println!("\tBlocked URLs:");
                            for url in blocked {
                                println!("\t\t - {}", style(url).underlined().red());
                            }
                        }

                        // Binary information.
                        println!("{}", style("\n=== Binaries ===").bold());
                        let mut stmt = tx.prepare("SELECT path FROM binaries")?;
                        for path in stmt.query_map([], |row| row.get::<_, String>(0))?.flatten() {
                            if let Ok(syscalls) = syscalls::get_binary_syscalls(&tx, &path) {
                                let mut syscalls: Vec<_> =
                                    syscalls::get_names(syscalls).into_iter().collect();
                                syscalls.sort();
                                println!(
                                    "{} => {}",
                                    style(path).italic().magenta(),
                                    style(syscalls.join(" ")).bold()
                                );
                                println!();
                            }
                        }
                        Ok(())
                    })?;
                }
            }
        } else {
            let (table, kind) = if self.feature {
                (Object::Feature, "feature")
            } else {
                (Object::Profile, "profile")
            };

            let info_dump = |name: &str| -> Option<String> {
                let user = USER_STORE.borrow().fetch(name, table);
                let system = SYSTEM_STORE.borrow().fetch(name, table);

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
                                    .diff_lines(&system, &user)
                                    .unified_diff()
                                    .to_string(),
                            )
                        } else {
                            None
                        }
                    } else if system.is_err() {
                        Some(format!("USER\n{user}"))
                    } else {
                        Some(user)
                    }
                } else if let Ok(system) = system {
                    if self.diff { None } else { Some(system) }
                } else {
                    Some(format!("No such {kind}: name"))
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
            } else if let Ok(user) = USER_STORE.borrow().get(table) {
                SYSTEM_STORE
                    .borrow()
                    .get(table)?
                    .union(&user)
                    .for_each(|name| {
                        if let Some(info) = info_dump(name) {
                            print(name, info);
                        }
                    });
            } else {
                SYSTEM_STORE.borrow().get(table)?.iter().for_each(|name| {
                    if let Some(info) = info_dump(name) {
                        print(name, info);
                    }
                });
            }
        }
        Ok(())
    }
}
