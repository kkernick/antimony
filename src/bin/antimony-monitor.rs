//! A SECCOMP Notify application that stores syscall information in a `SQLite`
//! database, to be used for profile generation.
//!
//! It also captures networking information and stores that.
//!
//! The monitor accepts seccomp-notify FDs over a Unix socket (sent by the
//! sandboxed launcher), mediates the flagged syscalls, and persists any
//! newly observed syscall/binary pairs — and, in network mode, any
//! user-approved hosts — into the profile database.
//!
//! The monitor does not run with effective privileges; you must pass a FD
//! in the --fd argument and capture the `Packet`s, and store them as needed.
#![allow(unused_crate_dependencies)]

use antimony::shared::{
    self, Map, Set, create_parent,
    network::{self, NetworkCall},
    profile::seccomp::SeccompPolicy as Policy,
    stream::receive_fd,
    syscalls,
};
use anyhow::{Result, anyhow, bail};
use clap::{Parser, ValueHint};
use heck::ToTitleCase;
use log::{error, warn};
use nix::{
    errno::Errno,
    libc::{EPERM, PR_SET_SECCOMP},
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::{
        signal::{
            Signal::{SIGKILL, SIGTERM},
            kill,
        },
        socket::{
            AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType, bind, recv,
            socket,
        },
    },
    unistd::Pid,
};
use parking_lot::ReentrantMutex;
use seccomp::{notify::Pair, syscall::Syscall};
use signal_hook::{consts, flag};
use std::{
    fs, io,
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixListener,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

/// The `prctl` syscall number
#[allow(clippy::unwrap_used, reason = "We need the PRCTL syscall.")]
static PRCTL: LazyLock<i32> = LazyLock::new(|| syscalls::get_num("prctl").unwrap());

/// The `seccomp` syscall number
#[allow(
    clippy::unwrap_used,
    reason = "If you don't have SECCOMP you can't use the monitor."
)]
static SECCOMP: LazyLock<i32> = LazyLock::new(|| syscalls::get_num("seccomp").unwrap());

/// The `fchmod` syscall number
#[allow(clippy::unwrap_used, reason = "We need the FCHMOD syscall.")]
static FCHMOD: LazyLock<i32> = LazyLock::new(|| syscalls::get_num("fchmod").unwrap());

#[derive(Parser, Default)]
#[command(name = "Antimony-Monitor")]
#[command(version)]
#[command(about = "A SECCOMP-Notify application")]
pub struct Cli {
    /// The instance path of the Antimony Profile
    #[arg(short, long, value_hint = ValueHint::DirPath)]
    pub instance: String,

    /// The profile name
    #[arg(short, long, value_hint = ValueHint::CommandName)]
    pub profile: String,

    /// What policy we're working under.
    /// In Permissive Mode, all syscalls are saved immediately.
    /// In Notify Mode, the `notify` crate is used to prompt the user.
    #[arg(short, long)]
    pub mode: Option<Policy>,

    /// Whether to spawn an auditor thread.
    #[arg(short, long, default_value_t = false)]
    pub audit: bool,

    /// Monitor and notify for network requests.
    #[arg(short, long)]
    pub network: Option<Policy>,

    #[arg(long, alias = "allow-url", value_delimiter = ' ', num_args = 1..)]
    pub allow_urls: Option<Vec<String>>,

    #[arg(long, alias = "deny-url", value_delimiter = ' ', num_args = 1..)]
    pub deny_urls: Option<Vec<String>>,

    /// A FD to communicate with a privileged process capable of writing packets to the database.
    #[arg(short, long)]
    pub fd: i32,
}

/// Poll with a 100 milliseconds time out.
///
/// ## Errors
/// If the poll call fails.
pub fn poll_timeout(poll_fd: &mut [PollFd<'_>; 1], term: &Arc<AtomicBool>) -> Result<Option<()>> {
    match poll(poll_fd, PollTimeout::from(100u8)) {
        Ok(_) => {
            if let Some(revents) = poll_fd[0].revents()
                && (revents.contains(PollFlags::POLLHUP) || revents.contains(PollFlags::POLLERR))
            {
                term.store(true, Ordering::Relaxed);
                Err(anyhow!("Peer closed"))
            } else {
                Ok(Some(()))
            }
        }
        Err(Errno::EINTR | Errno::EAGAIN) => Ok(None),
        Err(e) => {
            term.store(true, Ordering::Relaxed);
            Err(anyhow!("Poll failed: {e}. Aborting!"))
        }
    }
}

/// Read from the Audit log
///
/// This function requires `CAP_AUDIT_READ`.
///
/// Because we cannot Notify for the syscalls used to send the SECCOMP FD to
/// the monitor, we LOG them instead.
///
/// ## Errors
/// If binding to the audit socket fails or reading from it does.
#[allow(clippy::needless_pass_by_value)]
pub fn audit_reader(
    profile: String,
    term: Arc<AtomicBool>,
    db_fd: Arc<ReentrantMutex<OwnedFd>>,
) -> Result<()> {
    const BUFFER_SIZE: usize = 4096;

    // Open Netlink socket for audit
    let sock_fd = socket(
        AddressFamily::Netlink,
        SockType::Datagram,
        SockFlag::empty(),
        SockProtocol::NetlinkAudit,
    )?;

    let addr = NetlinkAddr::new(0, 1);
    bind(sock_fd.as_raw_fd(), &addr)?;

    println!("Listening to Audit.");
    let mut buf = vec![0u8; BUFFER_SIZE];

    let mut allow = Map::<String, Set<i32>>::default();
    let mut poll_fd = [PollFd::new(sock_fd.as_fd(), PollFlags::POLLIN)];

    while !term.load(Ordering::Relaxed) {
        match poll_timeout(&mut poll_fd, &term) {
            Ok(option) => {
                if option.is_none() {
                    continue;
                }
            }
            Err(e) => {
                println!("{e}");
                break;
            }
        }

        match recv(sock_fd.as_raw_fd(), &mut buf, MsgFlags::MSG_DONTWAIT) {
            Ok(size) => {
                if size == 0 {
                    continue;
                }
                let msg = String::from_utf8_lossy(&buf[..size]);
                if msg.contains("syscall=") {
                    // Grab the executable name
                    let exe = if let Some(exe_match) =
                        msg.split_whitespace().find(|s| s.starts_with("exe="))
                    {
                        exe_match
                            .trim_start_matches("exe=")
                            .trim_matches('"')
                            .to_owned()
                    } else {
                        continue;
                    };

                    // Grab the syscall name.
                    let syscall = if let Some(syscall_match) =
                        msg.split_whitespace().find(|s| s.starts_with("syscall="))
                    {
                        syscall_match
                            .trim_start_matches("syscall=")
                            .to_owned()
                            .parse::<i32>()
                    } else {
                        continue;
                    };

                    // If everything is valid, log it.
                    if let Ok(syscall) = syscall {
                        if let Some(entry) = allow.get(&exe)
                            && entry.contains(&syscall)
                        {
                            continue;
                        }

                        syscalls::send_packet(
                            profile.clone(),
                            exe.clone(),
                            Some(syscall),
                            true,
                            &db_fd,
                        )?;
                        allow.entry(exe).or_default().insert(syscall);
                    }
                }
            }
            Err(Errno::EAGAIN) => thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                println!("Audit error: {e}");
                break;
            }
        }
    }
    Ok(())
}

/// The verdict we send back on the notify fd for a network syscall.
pub enum Verdict {
    Save,

    /// Execute the syscall
    Allow,

    /// Return -EPERM to the child.
    Deny,
}

/// Notify the user when a new syscall is used.
///
/// ## Errors
/// If the process cannot be spawned.
pub fn notify(
    profile: &str,
    call: i32,
    path: &Path,
    pid: u32,
    mode: &mut Policy,
) -> Result<Verdict> {
    let name = Syscall::get_name(call)?;
    let out = notify::action(
        format!(
            "Syscall Request: {} => {}",
            profile.to_title_case(),
            name.to_title_case()
        ),
        format!(
            "The program <i>{}</i> attempted to use the syscall <b>{name}</b> within profile {profile}, which is not registered in its policy. What would you like to do?",
            path.to_string_lossy()
        ),
        Some(Duration::from_secs(30)),
        None,
        vec![
            ("All", "Save All"),
            ("Allow", "Allow"),
            ("Deny", "Deny"),
            ("Kill", "Kill"),
            ("Save", "Save"),
        ],
    )?;

    Ok(match out.as_str() {
        "All" => {
            *mode = Policy::Permissive;
            Verdict::Save
        }
        "Save" => Verdict::Save,
        "Allow" => Verdict::Allow,
        "Kill" => {
            // Kill the offending process without recourse.
            #[allow(clippy::cast_possible_wrap)]
            let _ = kill(Pid::from_raw(pid as i32), SIGKILL);

            // Let the others clean up.
            if let Err(e) = kill(Pid::from_raw(0), SIGTERM) {
                bail!("Failed to kill child: {e}");
            }
            Verdict::Deny
        }
        _ => Verdict::Deny,
    })
}

/// Prompt the user for an unapproved host and act on the answer.
///
/// ## Errors
///
/// If we fail to notify the user, or send the packet.
pub fn network_notify(
    profile: &str,
    name: &str,
    hosts: &mut Set<String>,
    blocked: &mut Set<String>,
    db_fd: &Arc<ReentrantMutex<OwnedFd>>,
) -> Result<Verdict> {
    #[rustfmt::skip]
    let out = notify::action(
        format!("Network Request: {} => {}", profile.to_title_case(), name),
        format!("The profile <i>{profile}</i> attempted to connect to <b>{name}</b>, which is not registered in its policy. What would you like to do?"),
        Some(Duration::from_secs(30)),
        None,
        vec![("Save", "Save"), ("Allow", "Allow"), ("Deny", "Deny"), ("Never", "Never")]
    )?;

    Ok(match out.as_str() {
        "Save" => Verdict::Save,
        "Allow" | "Once" => Verdict::Allow,
        "Deny" => {
            blocked.insert(name.to_owned());
            Verdict::Deny
        }
        "Never" => {
            blocked.insert(name.to_owned());
            syscalls::send_packet(profile.to_owned(), name.to_owned(), None, false, db_fd)?;
            Verdict::Deny
        }
        wildcard if wildcard.starts_with('*') => {
            hosts.insert(wildcard.to_owned());
            syscalls::send_packet(profile.to_owned(), wildcard.to_owned(), None, true, db_fd)?;
            Verdict::Allow
        }
        _ => Verdict::Deny,
    })
}

/// A thread worker for listening on the Kernel FD, and storing data on used
/// syscalls and binaries.
///
/// Any hosts already saved for the profile are pre-loaded into the session
/// allow-list, so previously approved hosts are permitted without prompting.
///
/// ## Errors
/// If a notify pair cannot be created.
#[allow(
    clippy::needless_pass_by_value,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::invalid_upcast_comparisons,
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "Shut up, clippy."
)]
pub fn notify_reader(
    term: Arc<AtomicBool>,
    fd: OwnedFd,
    name: String,
    mut mode: Option<Policy>,
    network: Option<Policy>,
    mut allowed: Set<String>,
    mut denied: Set<String>,
    db_fd: Arc<ReentrantMutex<OwnedFd>>,
) -> Result<()> {
    // Allowed syscalls
    let mut allow_calls = Map::<_, Set<_>>::default();

    // Denied syscalls
    let mut deny_calls = Map::<_, Set<_>>::default();

    // Connection FDs for tracking network calls.
    let mut fds = Map::<_, Set<_>>::default();

    // Saved syscalls that don't need to be notified for again.
    let mut saved = Map::<String, Set<i32>>::default();

    let mut poll_fd = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];

    while !term.load(Ordering::Relaxed) {
        match poll_timeout(&mut poll_fd, &term) {
            Ok(option) => {
                if option.is_none() {
                    continue;
                }
            }
            Err(e) => {
                println!("{e}");
                break;
            }
        }

        // New pair for each loop, since we don't want to mediate access.
        let pair = Pair::new()?;

        match pair.recv(fd.as_raw_fd()) {
            Ok(Some(())) => {
                let result = pair.reply_mut(fd.as_raw_fd(), |req, resp| {
                    // Get the binary name
                    let pid = req.pid;
                    let exe_path = match fs::read_link(format!("/proc/{pid}/exe")) {
                        Ok(path) => Some(path),
                        Err(e) => {
                            println!("Invalid exe at PID {pid}: {e}");
                            None
                        }
                    };

                    resp.val = 0;
                    resp.error = 0;
                    resp.flags = 1;

                    let call = req.data.nr;
                    let args = req.data.args;

                    if let Some(network) = network
                        && let Some(net_call) = NetworkCall::new(call)
                    {
                        if let Err(e) = network::sweep_pending_recv(pid) {
                            warn!("Failed to sweep previous connections: {e}");
                        }

                        if let Some(i) = net_call.index() {
                            #[allow(clippy::wildcard_imports)]
                            let mut res = || -> Result<()> {
                                use antimony::shared::network::*;

                                let net_fd = args[0];
                                let destinations = net_call.destinations(pid, &args, i)?;
                                let has_dns_destination =
                                    destinations.iter().flatten().any(|dest| dest.port() == 53);
                                if has_dns_destination {
                                    fds.entry(pid).or_default().insert(net_fd);
                                }

                                let on_dns_fd =
                                    fds.get(&pid).is_some_and(|fds| fds.contains(&net_fd));
                                let should_inspect_dns = on_dns_fd || has_dns_destination;

                                if should_inspect_dns
                                    && let Some(names) = net_call.names(pid, &args)
                                {
                                    for qname in names {
                                        let qname = qname.trim_end_matches('.').to_lowercase();
                                        let verdict = if let Some(allowed) =
                                            host_allowed(&allowed, &denied, &qname, &destinations)
                                        {
                                            if allowed {
                                                continue;
                                            }
                                            Verdict::Deny
                                        } else {
                                            match network {
                                                Policy::Enforcing => Ok(Verdict::Deny),
                                                Policy::Disabled => Ok(Verdict::Allow),
                                                Policy::Permissive => Ok(Verdict::Save),
                                                Policy::Notifying => network_notify(
                                                    &name,
                                                    &qname,
                                                    &mut allowed,
                                                    &mut denied,
                                                    &db_fd,
                                                ),
                                            }?
                                        };

                                        match verdict {
                                            Verdict::Allow => {
                                                allowed.insert(qname);
                                            }
                                            Verdict::Save => {
                                                allowed.insert(qname.clone());
                                                if let Err(e) = syscalls::send_packet(
                                                    name.clone(),
                                                    qname,
                                                    None,
                                                    true,
                                                    &db_fd,
                                                ) {
                                                    error!("Failed to save to DB: {e}");
                                                }
                                            }

                                            Verdict::Deny => {
                                                resp.error = -EPERM;
                                                resp.flags = 0;
                                                return Ok(());
                                            }
                                        }
                                    }
                                }

                                // No destination means there is no new IP address to evaluate.
                                // The DNS query, if present, has already been inspected above.
                                let Some(dest) = destinations.into_iter().flatten().next() else {
                                    return Ok(());
                                };

                                // Permission to query a hostname is not permission to talk to the
                                // resolver itself.
                                //
                                // An IP can have multiple associated hostnames due to CNAMEs,
                                // CDNs, and shared hosting.
                                let qnames = DNS.get(&dest.ip()).map_or_else(
                                    || {
                                        vec![
                                            rdns(dest)
                                                .unwrap_or_else(|| dest.to_string())
                                                .trim_end_matches('.')
                                                .to_ascii_lowercase(),
                                        ]
                                    },
                                    |cached| {
                                        cached
                                            .value()
                                            .iter()
                                            .map(|name| {
                                                name.trim_end_matches('.').to_ascii_lowercase()
                                            })
                                            .collect()
                                    },
                                );

                                // Pick one representative hostname for notifications and persistence.
                                let qname = qnames
                                    .iter()
                                    .min()
                                    .cloned()
                                    .unwrap_or_else(|| dest.to_string());

                                let mut verdict = None;
                                for candidate in &qnames {
                                    match host_allowed(&allowed, &denied, candidate, &[Some(dest)])
                                    {
                                        Some(false) => {
                                            verdict = Some(Verdict::Deny);
                                            break;
                                        }
                                        Some(true) => verdict = Some(Verdict::Allow),
                                        None => {}
                                    }
                                }

                                let verdict = match verdict {
                                    Some(verdict) => verdict,
                                    None => match network {
                                        Policy::Notifying => network_notify(
                                            &name,
                                            &qname,
                                            &mut allowed,
                                            &mut denied,
                                            &db_fd,
                                        )?,
                                        Policy::Enforcing => Verdict::Deny,
                                        Policy::Disabled => Verdict::Allow,
                                        Policy::Permissive => Verdict::Save,
                                    },
                                };

                                match verdict {
                                    Verdict::Allow => {
                                        allowed.insert(qname);
                                    }
                                    Verdict::Save => {
                                        allowed.insert(qname.clone());
                                        if let Err(e) = syscalls::send_packet(
                                            name.clone(),
                                            qname,
                                            None,
                                            true,
                                            &db_fd,
                                        ) {
                                            error!("Failed to save to DB: {e}");
                                        }
                                    }
                                    Verdict::Deny => {
                                        resp.error = -EPERM;
                                        resp.flags = 0;
                                    }
                                }
                                Ok(())
                            };

                            if let Err(e) = res() {
                                error!("Failed to parse network call: {e}");
                            }
                        } else {
                            network::record_pending_recv(pid, call, &args);
                            return;
                        }
                    }

                    // Get the name of the binary.
                    if let Some(mode) = &mut mode
                        && let Some(exe_path) = exe_path
                    {
                        let path = exe_path.to_string_lossy().into_owned();

                        // Perform saved actions if the user has already encountered
                        // it.
                        if let Some(value) = deny_calls.get(&path)
                            && value.contains(&call)
                        {
                            resp.error = -EPERM;
                            resp.flags = 0;
                            return;
                        }

                        if let Some(value) = allow_calls.get(&path)
                            && value.contains(&call)
                        {
                            return;
                        }

                        // Add new values.
                        if let entry = saved.entry(path.clone()).or_default()
                            && !entry.contains(&call)
                        {
                            if network.is_some()
                                && let Ok(calls) = syscalls::with_conn(|conn| {
                                    syscalls::get_binary_syscalls(conn, &path)
                                })
                                && calls.contains(&call)
                            {
                                allow_calls.entry(path).or_default().insert(call);
                                return;
                            }

                            let decision = match *mode {
                                Policy::Notifying => {
                                    match notify(&name, call, &exe_path, pid, mode) {
                                        Ok(verdict) => verdict,
                                        Err(e) => {
                                            println!("Failed to notify: {e}");
                                            Verdict::Allow
                                        }
                                    }
                                }
                                Policy::Enforcing => Verdict::Deny,
                                Policy::Permissive => Verdict::Save,
                                Policy::Disabled => Verdict::Allow,
                            };

                            match decision {
                                Verdict::Deny => {
                                    resp.error = -EPERM;
                                    resp.flags = 0;
                                    deny_calls.entry(path).or_default().insert(call);
                                }
                                Verdict::Save => {
                                    if let Err(e) = syscalls::send_packet(
                                        name.clone(),
                                        path.clone(),
                                        Some(call),
                                        true,
                                        &db_fd,
                                    ) {
                                        error!("Failed to send packet to update database: {e}");
                                    }
                                    allow_calls.entry(path).or_default().insert(call);
                                }
                                Verdict::Allow => {
                                    allow_calls.entry(path).or_default().insert(call);
                                }
                            }
                        }
                    }

                    // If a SECCOMP Policy is installed with a higher precedence than
                    // ours (NOTIFY is pretty low), it will replace the filter, and deny
                    // us access to the syscalls.
                    //
                    // So, we lie and pretend the filter was applied, without actually doing
                    // anything. Chromium/Electron, for some reason, do not use seccomp_api_get
                    // to determine features, but instead send null pointers to test capabilities.
                    // We handle both cases, and only ignore filters that would have actually worked.
                    if ((call == *PRCTL && args[0] == PR_SET_SECCOMP as u64) || call == *SECCOMP)
                        && args[2] != 0
                    {
                        println!("Ignoring SECCOMP request");
                        resp.flags = 0;

                    // Chromium/Electron use this to test that SECCOMP works.
                    } else if call == *FCHMOD && args[0] as i32 == -1 && args[1] == 0o7777 {
                        println!("Injected fchmod => EPERM");
                        resp.error = -EPERM;
                        resp.flags = 0;
                    }
                });

                if let Err(e) = result {
                    println!("Failed to reply: {e}");
                }
            }
            Ok(None) => continue,
            Err(e) => {
                println!("Fatal error: {e}");
                break;
            }
        }
    }
    Ok(())
}

/// Receive and Respond to Notify Requests.
#[allow(clippy::too_many_lines)]
fn main() -> Result<()> {
    let cli = Cli::parse();
    notify::init()?;
    notify::set_notifier(Box::new(shared::logger))?;

    // All binaries use the same monitor for a profile (i.e. proxy and sandbox)
    let monitor_path = PathBuf::from(cli.instance).join("monitor");

    create_parent(monitor_path.as_path())?;
    let listener = UnixListener::bind(&monitor_path)?;

    let db_fd = Arc::new(ReentrantMutex::new(unsafe { OwnedFd::from_raw_fd(cli.fd) }));
    let term = Arc::new(AtomicBool::new(false));
    flag::register(consts::SIGINT, Arc::clone(&term))?;

    // We don't care about cleaning up audit thread, but it needs to stick around
    let _audit = if cli.audit {
        println!("Spawning audit reader");
        let audit_term = Arc::clone(&term);
        let profile_clone = cli.profile.clone();
        let db_clone = Arc::clone(&db_fd);
        Some(thread::spawn(move || {
            audit_reader(profile_clone, audit_term, db_clone)
        }))
    } else {
        None
    };

    // Loop and accept new FDs.
    while !term.load(Ordering::Relaxed) {
        match receive_fd(&listener) {
            Ok(Some((fd, name))) => {
                println!("New connection established with {name}!");
                let term_clone = Arc::clone(&term);
                let db_clone = Arc::clone(&db_fd);
                let allowed = cli
                    .allow_urls
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                let denied = cli
                    .deny_urls
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .collect();
                thread::spawn(move || {
                    notify_reader(
                        term_clone,
                        fd,
                        name,
                        cli.mode,
                        cli.network,
                        allowed,
                        denied,
                        db_clone,
                    )
                });
            }
            Ok(None) => continue,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                println!("Failed to received fd: {e}");
                break;
            }
        }
    }

    // Notify the threads to quit
    term.store(true, Ordering::Relaxed);
    Ok(())
}
