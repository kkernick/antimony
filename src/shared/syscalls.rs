//! The bulk of the SECCOMP Logic.
#![allow(clippy::absolute_paths)]

use crate::shared::{
    Set, ThreadMap, create_parent,
    env::{AT_HOME, CACHE_DIR, DATA_HOME},
    find::{DirType, recursive_crawl},
    profile::seccomp::SeccompPolicy,
    store::{Object, SYSTEM_STORE, USER_STORE},
    which::which,
};
use inotify::{Inotify, WatchMask};
use log::{debug, error, info, warn};
use nix::{
    errno,
    libc::EPERM,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::socket::{self, ControlMessage, MsgFlags},
    unistd::{read, write},
};
use parking_lot::{Mutex, ReentrantMutex};
use rayon::prelude::*;
use rusqlite::{Connection, Transaction, params};
use seccomp::{self, action::Action, attribute::Attribute, filter::Filter, syscall::Syscall};
use std::{
    borrow::Cow,
    fs::{self, File},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, IoSlice},
    os::{
        fd::{AsFd, AsRawFd, IntoRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    thread::sleep,
    time::Duration,
};
use temp::Temp;
use thiserror::Error;
use user::{Mode, USER, as_effective};

/// Errors relating to SECCOMP policy generation.
#[derive(Debug, Error)]
pub enum Error {
    /// Errors from the `seccomp` crate.
    #[error("SECCOMP Error: {0}")]
    Syscall(#[from] seccomp::syscall::Error),

    /// Errors from the `seccomp` crate.
    #[error("Filter Error: {0}")]
    #[allow(clippy::absolute_paths)]
    Filter(#[from] seccomp::filter::Error),

    /// Errors interfacing with the database
    #[error("Database Error: {0}")]
    Database(#[from] rusqlite::Error),

    /// Errors for IO.
    #[error("I/O Error: {0}")]
    Io(#[from] io::Error),

    /// Misc Errnos.
    #[error("System Error: {0}")]
    Errno(#[from] errno::Errno),
}

/// The database schema.
const SCHEMA: &str = r"
    PRAGMA foreign_keys = ON;
    CREATE TABLE IF NOT EXISTS binaries (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        path TEXT NOT NULL UNIQUE
    );

    CREATE TABLE IF NOT EXISTS syscalls (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name INTEGER NOT NULL UNIQUE
    );

    CREATE TABLE IF NOT EXISTS binary_syscalls (
        binary_id INTEGER NOT NULL,
        syscall_id INTEGER NOT NULL,
        PRIMARY KEY (binary_id, syscall_id),
        FOREIGN KEY (binary_id) REFERENCES binaries(id) ON DELETE CASCADE,
        FOREIGN KEY (syscall_id) REFERENCES syscalls(id) ON DELETE CASCADE
    );

    CREATE TABLE IF NOT EXISTS profiles (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT UNIQUE NOT NULL
    );

    CREATE TABLE IF NOT EXISTS profile_binaries (
        profile_id INTEGER NOT NULL,
        binary_id INTEGER NOT NULL,
        PRIMARY KEY (profile_id, binary_id),
        FOREIGN KEY (profile_id) REFERENCES profiles(id) ON DELETE CASCADE,
        FOREIGN KEY (binary_id) REFERENCES binaries(id) ON DELETE CASCADE
    );

    CREATE TABLE IF NOT EXISTS urls (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL UNIQUE
    );

    CREATE TABLE IF NOT EXISTS profile_urls (
        profile_id INTEGER NOT NULL,
        url_id INTEGER NOT NULL,
        PRIMARY KEY (profile_id, url_id),
        FOREIGN KEY (profile_id) REFERENCES profiles(id) ON DELETE CASCADE,
        FOREIGN KEY (url_id) REFERENCES urls(id) ON DELETE CASCADE
    );

    CREATE TABLE IF NOT EXISTS profile_denied_urls (
        profile_id INTEGER NOT NULL,
        url_id INTEGER NOT NULL,
        PRIMARY KEY (profile_id, url_id),
        FOREIGN KEY (profile_id) REFERENCES profiles(id) ON DELETE CASCADE,
        FOREIGN KEY (url_id) REFERENCES urls(id) ON DELETE CASCADE
    );
";

/// Get a new connection to the database
fn new_connection() -> Result<Connection, Error> {
    as_effective!({
        let db = AT_HOME
            .join("seccomp")
            .join(USER.real.to_string())
            .join("syscalls.db");
        create_parent(db.as_path())?;

        let conn = Connection::open(&db)?;
        conn.execute_batch(SCHEMA)?;

        Ok(conn)
    })
}

/// The database connection
static CONNECTION: LazyLock<Mutex<Connection>> =
    LazyLock::new(|| Mutex::new(new_connection().expect("Failed to access User Database")));

/// Borrow the shared connection for a short operation.
pub fn with_conn<T>(f: impl FnOnce(&mut Connection) -> T) -> T {
    let mut conn = CONNECTION.lock();
    f(&mut conn)
}
/// Cache syscall names.
static CACHE: LazyLock<ThreadMap<String, i32>> = LazyLock::new(ThreadMap::default);

/// Get the number for a given name.
pub fn get_num(name: &str) -> Result<i32, seccomp::syscall::Error> {
    // Insert if missing
    CACHE.get(name).map_or_else(
        || {
            Syscall::from_name(name).map(|syscall| {
                *CACHE
                    .entry(name.to_owned())
                    .or_insert(syscall.get_number())
                    .value()
            })
        },
        |pair| Ok(*pair.value()),
    )
}

/// A packet of information sent to the main antimony process to commit to the Database.
#[derive(bitcode::Encode, bitcode::Decode, Debug)]
pub struct Packet {
    /// The profile name
    pub profile: String,

    /// The syscall, or None if this is a URL
    pub call: Option<i32>,

    /// The binary path or URL
    pub path: String,

    /// Whether to whitelist or blacklist the path
    pub allow: bool,
}

/// Poll from the Monitor and update the syscall database with new rules.
#[allow(clippy::needless_pass_by_value)]
pub fn packet_reader(r: OwnedFd) {
    const HEADER_LEN: usize = 4;
    const MAX_PACKET: usize = 64 * 1024;

    let mut pollfd = [PollFd::new(r.as_fd(), PollFlags::POLLIN)];
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    loop {
        match poll(&mut pollfd, PollTimeout::NONE) {
            Ok(0) | Err(nix::errno::Errno::EINTR) => continue,
            Ok(_) => {}
            Err(e) => {
                error!("Failed to poll monitor: {e}");
                return;
            }
        }

        match read(r.as_fd(), &mut chunk) {
            Ok(0) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(nix::errno::Errno::EINTR | nix::errno::Errno::EAGAIN) => continue,
            Err(e) => {
                error!("Failed to read monitor: {e}");
                return;
            }
        }

        let mut offset = 0usize;
        #[allow(
            clippy::arithmetic_side_effects,
            reason = "We guard against the buffer being less than the offset, and ensure the buffer is at least HEADER_LEN bytes long"
        )]
        loop {
            if buf.len() < offset.saturating_add(HEADER_LEN) || buf.len() - offset < HEADER_LEN {
                break;
            }

            let len = u32::from_le_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
            ]) as usize;

            if len > MAX_PACKET {
                error!("Oversized frame ({len} bytes)");
                return;
            }
            if buf.len() - offset - HEADER_LEN < len {
                break;
            }

            let body = &buf[offset + HEADER_LEN..offset + HEADER_LEN + len];
            offset += HEADER_LEN + len;

            match bitcode::decode::<Packet>(body) {
                Ok(pkt) => loop {
                    match pkt.call {
                        None => {
                            if let Err(e) = as_effective!({
                                if pkt.allow {
                                    add_url(&pkt.profile, &pkt.path)
                                } else {
                                    deny_url(&pkt.profile, &pkt.path)
                                }
                            }) {
                                warn!("Failed to add URL to database: {e}");
                            } else {
                                break;
                            }
                        }
                        Some(call) => {
                            if let Err(e) =
                                as_effective!({ add_call(&pkt.profile, &pkt.path, call) })
                            {
                                warn!("Failed to add syscall to database: {e}");
                            } else {
                                break;
                            }
                        }
                    }
                    sleep(Duration::from_millis(20));
                },
                Err(e) => {
                    error!("Failed to decode monitor packet: {e}");
                    return;
                }
            }
        }
        // Drop consumed bytes, keep partial tail
        buf.drain(..offset);
    }
}

pub fn send_packet(
    profile: String,
    path: String,
    call: Option<i32>,
    allow: bool,
    fd: &Arc<ReentrantMutex<OwnedFd>>,
) -> anyhow::Result<()> {
    let packet = Packet {
        profile,
        call,
        path,
        allow,
    };

    let body = bitcode::encode(&packet);
    if let Ok(len) = u32::try_from(body.len())
        && let Some(res) = len.checked_add(4)
    {
        let mut buf = Vec::with_capacity(res as usize);
        buf.extend_from_slice(&(len).to_le_bytes());
        buf.extend_from_slice(&body);
        write(fd.lock().as_fd(), &buf)?;
    } else {
        warn!("Packet too large to transmit");
    }
    Ok(())
}

/// The Antimony Monitor Notifier Implementation.
pub struct Notifier {
    /// The path to the socket.
    path: PathBuf,

    /// The name of the profile to pass to the monitor
    name: String,

    /// The stream to the monitor, established in `prepare()`
    stream: Option<UnixStream>,

    /// An optional inotify instance to use instead of busy-waiting for the monitor.
    notify: Option<Inotify>,
}
impl Notifier {
    /// Construct a new Notifier from the path the monitor should listen,
    /// and the name of the process.
    #[must_use]
    pub fn new(path: PathBuf, name: String) -> Self {
        let notify = if let Ok(notify) = Inotify::init()
            && let Some(parent) = path.parent()
            && notify.watches().add(parent, WatchMask::ALL_EVENTS).is_ok()
        {
            Some(notify)
        } else {
            None
        };

        Self {
            path,
            name,
            stream: None,
            notify,
        }
    }
}
impl seccomp::notify::Notifier for Notifier {
    /// The Notifier needs sendmsg.
    fn exempt(&self) -> Vec<(Action, Syscall)> {
        vec![(
            Action::Log,
            Syscall::from_name("sendmsg").expect("Failed to get syscall"),
        )]
    }

    /// Setup the `UnixStream`. We wait for the Monitor to setup the socket.
    fn prepare(&mut self) -> Result<(), String> {
        let res = {
            let mut notify = self.notify.take();
            let mut buffer = [0; 1024];
            while !self.path.exists() {
                debug!("Waiting for {}", self.path.display());
                if let Some(notify) = &mut notify {
                    let _ = notify.read_events_blocking(&mut buffer);
                } else {
                    sleep(Duration::from_millis(10));
                }
            }
            match UnixStream::connect(&self.path) {
                Ok(stream) => {
                    self.stream = Some(stream);
                    Ok(())
                }
                Err(e) => Err(format!("Failed to connect to stream: {e}")),
            }
        };
        match res {
            Ok(()) => Ok(()),
            Err(e) => Err(format!("Failed to switch user: {e}")),
        }
    }

    /// Send the FD to the Monitor.
    fn handle(&mut self, fd: OwnedFd) {
        let stream = self.stream.take().expect("Failed to get stream");
        let raw_fd = stream.as_raw_fd();
        let name_bytes = self.name.as_bytes();
        let io = [IoSlice::new(name_bytes)];
        let fds = [fd.into_raw_fd()];
        let msgs = [ControlMessage::ScmRights(&fds)];

        socket::sendmsg::<()>(raw_fd, &io, &msgs, MsgFlags::empty(), None)
            .expect("Failed to send the FD");
    }
}

/// Get the internal ID of a profile
#[inline]
pub fn profile_id(conn: &Connection, name: &str) -> Result<i64, Error> {
    let id: i64 = conn.query_row("SELECT id FROM profiles WHERE name = ?1", [name], |row| {
        row.get(0)
    })?;
    Ok(id)
}

/// Add a profile to the database.
#[inline]
pub fn insert_profile(tx: &Transaction, name: &str) -> Result<i64, Error> {
    if let Ok(id) = profile_id(tx, name) {
        Ok(id)
    } else {
        tx.execute("INSERT INTO profiles (name) VALUES (?1)", [name])?;
        profile_id(tx, name)
    }
}

/// Get the internal ID of a binary.
#[inline]
pub fn binary_id(conn: &Connection, path: &str) -> Result<i64, Error> {
    let id = conn.query_row("SELECT id FROM binaries WHERE path = ?1", [path], |row| {
        row.get(0)
    })?;
    Ok(id)
}

/// Add a binary to the database.
#[inline]
pub fn insert_binary(tx: &Transaction, path: &str) -> Result<i64, Error> {
    if let Ok(id) = binary_id(tx, path) {
        Ok(id)
    } else {
        tx.execute("INSERT INTO binaries (path) VALUES (?1)", [path])?;
        binary_id(tx, path)
    }
}

/// Get the internal ID of a URL/host.
#[inline]
pub fn url_id(tx: &Transaction, url: &str) -> Result<i64, Error> {
    let id = tx.query_row("SELECT id FROM urls WHERE name = ?1", [url], |row| {
        row.get(0)
    })?;
    Ok(id)
}

/// Add a URL/host to the database.
#[inline]
pub fn insert_url(tx: &Transaction, url: &str) -> Result<i64, Error> {
    if let Ok(id) = url_id(tx, url) {
        Ok(id)
    } else {
        tx.execute("INSERT INTO urls (name) VALUES (?1)", [url])?;
        url_id(tx, url)
    }
}

/// Allow a profile to use a URL/host.
#[inline]
pub fn insert_profile_url(tx: &Transaction, profile: &str, url: &str) -> Result<(), Error> {
    let profile_id = insert_profile(tx, profile)?;
    let url_id = insert_url(tx, url)?;
    tx.execute(
        "INSERT OR IGNORE INTO profile_urls (profile_id, url_id) VALUES (?1, ?2)",
        (profile_id, url_id),
    )?;
    Ok(())
}

/// Deny a profile to use a URL/host.
#[inline]
pub fn insert_denied_url(tx: &Transaction, profile: &str, url: &str) -> Result<(), Error> {
    let profile_id = insert_profile(tx, profile)?;
    let url_id = insert_url(tx, url)?;
    tx.execute(
        "INSERT OR IGNORE INTO profile_denied_urls (profile_id, url_id) VALUES (?1, ?2)",
        (profile_id, url_id),
    )?;
    Ok(())
}

/// Allow a profile to use multiple URLs/hosts.
#[inline]
pub fn insert_profile_urls<'a, T: Iterator<Item = &'a str>>(
    tx: &Transaction,
    profile: &str,
    urls: T,
) -> Result<(), Error> {
    for url in urls {
        insert_profile_url(tx, profile, url)?;
    }
    Ok(())
}

/// Get the URLs/hosts allowed for a profile.
#[must_use]
pub fn get_urls(conn: &Connection, profile: &str) -> Set<String> {
    let Ok(profile_id) = profile_id_tx_helper(conn, profile) else {
        return Set::default();
    };

    let Ok(mut stmt) = conn.prepare(
        "SELECT u.name
        FROM urls u
        JOIN profile_urls pu ON u.id = pu.url_id
        WHERE pu.profile_id = ?1",
    ) else {
        return Set::default();
    };

    stmt.query_map([profile_id], |row| row.get::<_, String>(0))
        .map_or_else(|_| Set::default(), |rows| rows.flatten().collect())
}

/// Get the URLs/hosts allowed for a profile.
#[must_use]
pub fn denied_urls(conn: &Connection, profile: &str) -> Set<String> {
    let Ok(profile_id) = profile_id_tx_helper(conn, profile) else {
        return Set::default();
    };

    let Ok(mut stmt) = conn.prepare(
        "SELECT u.name
        FROM urls u
        JOIN profile_denied_urls pu ON u.id = pu.url_id
        WHERE pu.profile_id = ?1",
    ) else {
        return Set::default();
    };

    stmt.query_map([profile_id], |row| row.get::<_, String>(0))
        .map_or_else(|_| Set::default(), |rows| rows.flatten().collect())
}

/// Helper to look up a profile ID outside a transaction.
fn profile_id_tx_helper(conn: &Connection, name: &str) -> Result<i64, Error> {
    let id: i64 = conn.query_row("SELECT id FROM profiles WHERE name = ?1", [name], |row| {
        row.get(0)
    })?;
    Ok(id)
}

/// Map syscall names.
#[inline]
#[must_use]
pub fn get_names(syscalls: Set<i32>) -> Vec<String> {
    syscalls
        .into_par_iter()
        .filter_map(|i| Syscall::get_name(i).ok())
        .collect()
}

/// Get the syscalls from a binary id.
#[inline]
pub fn id_syscalls(conn: &Connection, id: i64, syscalls: &mut Set<i32>) -> Result<(), Error> {
    let mut stmt = conn
    .prepare("SELECT s.name FROM syscalls s JOIN binary_syscalls bs ON s.id = bs.syscall_id WHERE bs.binary_id = ?1")?;
    let rows = stmt.query_map([id], |row| row.get::<_, i32>(0))?;
    for row in rows.flatten() {
        syscalls.insert(row);
    }
    Ok(())
}

/// Get the syscalls used by a binary.
#[inline]
pub fn get_binary_syscalls(conn: &Connection, binary: &str) -> Result<Set<i32>, Error> {
    let mut syscalls = Set::default();
    if let Ok(id) = binary_id(conn, binary) {
        id_syscalls(conn, id, &mut syscalls)?;
    } else if let Ok(link) = fs::read_link(PathBuf::from(binary)) {
        if let Ok(id) = binary_id(conn, &link.to_string_lossy()) {
            id_syscalls(conn, id, &mut syscalls)?;
        }
    } else {
        warn!("{binary} not found in binaries table");
    }
    Ok(syscalls)
}

/// Add the syscalls from a binary to the working set.
#[inline]
fn extend(tx: &Transaction, binary: &str, syscalls: &mut Set<i32>) -> Result<(), Error> {
    let binary = match binary.split_once('=') {
        Some((_, dest)) => dest,
        None => binary,
    };

    let resolved = which(binary).map_or(Cow::Borrowed(binary), Cow::Borrowed);

    for syscall in get_binary_syscalls(tx, &resolved)? {
        syscalls.insert(syscall);
    }
    Ok(())
}

/// The system + bubblewrap definitions.
type PolicyPair = (Set<i32>, Set<i32>);

/// Calls that need to be notifying when we're monitoring networking
const NETWORK_CALLS: [&str; 6] = [
    "connect", "sendto", "sendmmsg", "recvfrom", "recvmsg", "recvmmsg",
];

/// Get all syscalls for the profile.
#[must_use]
pub fn get_calls(
    name: &str,
    p_binaries: &Set<String>,
    network: Option<SeccompPolicy>,
) -> PolicyPair {
    let mut syscalls = Set::default();
    let mut bwrap = Set::default();

    let query_result: Result<(), Error> = with_conn(|conn| {
        let tx = conn.transaction()?;
        let profile_id = insert_profile(&tx, name)?;

        let mut stmt = tx.prepare(
            "SELECT b.path
            FROM binaries b
            JOIN profile_binaries pb ON b.id = pb.binary_id
            WHERE pb.profile_id = ?1",
        )?;

        let mut binaries = Set::default();
        if let Ok(binaries_iter) = stmt.query_map([profile_id], |row| row.get::<_, String>(0)) {
            for bin_res in binaries_iter {
                binaries.insert(bin_res?);
            }
        }

        // Add extra binaries if passed
        for b in p_binaries {
            binaries.insert(b.clone());
        }
        for bin in &binaries {
            if let Err(e) = extend(
                &tx,
                bin,
                if bin.ends_with("bwrap") {
                    &mut bwrap
                } else {
                    &mut syscalls
                },
            ) {
                warn!("Failed to extend syscalls for binary {bin}: {e}");
            }
        }
        Ok(())
    });

    if let Err(e) = query_result {
        warn!("Could not query the SECCOMP Database: {e}. Filter is incomplete");
    }

    // Strip connect and sendto from our filters, since we notify on them.
    if network.is_some() {
        for call in NETWORK_CALLS {
            if let Ok(i) = get_num(call) {
                syscalls.remove(&i);
                bwrap.remove(&i);
            }
        }
    }

    bwrap = bwrap.difference(&syscalls).copied().collect();

    (syscalls, bwrap)
}

/// Return a new Policy
#[allow(
    clippy::unwrap_used,
    clippy::missing_panics_doc,
    reason = "If your kernel does not have the sendmsg syscall then you need to update your computer."
)]
pub fn new(
    name: &str,
    instance: &Temp,
    policy: Option<SeccompPolicy>,
    binaries: &Set<String>,
    lockdown: bool,
    network: Option<SeccompPolicy>,
) -> Result<Option<(Filter, Option<OwnedFd>, bool)>, Error> {
    if let Some(policy) = policy {
        let (mut syscalls, bwrap) = get_calls(name, binaries, network);
        let notify = policy == SeccompPolicy::Permissive || policy == SeccompPolicy::Notifying;
        let mut filter = if notify {
            Filter::new(Action::Notify)?
        } else {
            Filter::new(Action::Errno(EPERM))?
        };

        if notify || network.is_some() {
            filter.set_notifier(Notifier::new(
                instance.full().join("monitor"),
                name.to_owned(),
            ));
        }

        filter.set_attribute(Attribute::ThreadSync(true))?;

        // Bubblewrap already sets NoNewPrivileges anyways, so this is mostly redundant.
        // Lockdown runs SetUID, so it necessarily needs new privileges.
        if lockdown {
            filter.set_attribute(Attribute::NoNewPrivileges(false))?;
        }

        for required in ["execve", "wait4", "exit"] {
            syscalls.insert(Syscall::from_name(required)?.get_number());
        }
        let audit = !syscalls.contains(&get_num("sendmsg").unwrap());
        let syscalls = syscalls.into_iter().collect::<Vec<_>>();
        for syscall in &syscalls {
            filter.add_rule(Action::Allow, Syscall::from_number(*syscall))?;
        }

        // If we are already default notifying, then stripping it from the syscall list
        // is sufficient already; otherwise, add a notify rule.
        if network.is_some() && !notify {
            for syscall in NETWORK_CALLS {
                filter.add_rule(Action::Notify, Syscall::from_name(syscall)?)?;
            }
        }

        let fd = if policy == SeccompPolicy::Enforcing && network.is_none() {
            let mut s = DefaultHasher::new();
            syscalls.hash(&mut s);
            let hash = format!("{}", s.finish());

            let bpf = CACHE_DIR.join(".seccomp").join(format!("{hash}.bpf"));
            as_effective!(Result<_, Error>, {
                create_parent(bpf.as_path())?;
                Ok(Some(if let Ok(file) = File::open(&bpf) {
                    file.into()
                } else {
                    filter.write(&bpf)?
                }))
            })?
        } else {
            None
        };

        for syscall in bwrap {
            filter.add_rule(Action::Allow, Syscall::from_number(syscall))?;
        }
        Ok(Some((filter, fd, audit)))

    // We need to always setup notify, since "Enforcing" and "Permitting"
    // network calls still requires us to grab data in the notifier.
    } else if network.is_some() {
        let mut filter = Filter::new(Action::Allow)?;
        filter.set_notifier(Notifier::new(
            instance.full().join("monitor"),
            name.to_owned(),
        ));
        filter.set_attribute(Attribute::ThreadSync(true))?;
        for syscall in NETWORK_CALLS {
            filter.add_rule(Action::Notify, Syscall::from_name(syscall)?)?;
        }
        Ok(Some((filter, None, false)))
    } else {
        Ok(None)
    }
}

/// Garbage-collect the databases: remove profiles/binaries/urls which no
/// longer exist, along with any orphaned link rows.
///
/// ## Errors
/// If the database cannot be queried or modified.
pub fn clean_database() -> anyhow::Result<()> {
    with_conn(|conn| {
        let tx = conn.transaction()?;

        || -> anyhow::Result<()> {
            let mut stmt = tx.prepare("SELECT id, name FROM profiles")?;
            let profiles = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;

            for profile in profiles {
                let (id, name) = profile?;
                if name == "xdg-dbus-proxy" {
                    continue;
                }

                if !SYSTEM_STORE.borrow().exists(&name, Object::Profile)
                    && !USER_STORE.borrow().exists(&name, Object::Profile)
                {
                    println!("Removing missing profile: {name}");
                    tx.execute("DELETE FROM profiles WHERE id = ?", params![id])?;
                }
            }
            Ok(())
        }()?;

        || -> anyhow::Result<()> {
            tx.execute(
                "DELETE FROM profile_binaries WHERE profile_id NOT IN (SELECT id FROM profiles);",
                [],
            )?;
            Ok(())
        }()?;

        // Remove missing binaries
        || -> anyhow::Result<()> {
            let mut stmt = tx.prepare("SELECT id, path FROM binaries")?;
            let binaries = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;

            for binary in binaries {
                let (id, path) = binary?;
                let remove = if path.starts_with("/home/antimony") {
                    let name = if let Some(i) = path.rfind('/')
                        && let Some(i) = i.checked_add(1)
                    {
                        &path[i..]
                    } else {
                        &path
                    };

                    let mut crawled =
                        recursive_crawl(&DATA_HOME.join("antimony").to_string_lossy(), None)?;
                    crawled
                        .remove(&DirType::File)
                        .is_some_and(|files| files.contains(name))
                } else if path.ends_with("flatpak-spawn") {
                    false
                } else {
                    !Path::new(&path).exists()
                };

                if remove {
                    println!("Removing missing binary: {path}");
                    tx.execute("DELETE FROM binaries WHERE id = ?", params![id])?;
                }
            }
            Ok(())
        }()?;

        // Remove Orphaned Binaries
        || -> anyhow::Result<()> {
            tx.execute("DELETE FROM binaries WHERE id NOT IN (SELECT DISTINCT binary_id FROM profile_binaries);", [])?;
            Ok(())
        }()?;

        // Remove Orphaned URLs (nothing references them anymore)
        || -> anyhow::Result<()> {
            tx.execute(
                "DELETE FROM urls WHERE id NOT IN (SELECT DISTINCT url_id FROM profile_urls);",
                [],
            )?;
            Ok(())
        }()?;

        tx.commit()?;
        Ok(())
    })
}

/// Update the syscalls used by a binary.
pub fn update_binary<'a, T: Iterator<Item = &'a i32>>(
    tx: &Transaction,
    binary: &str,
    syscalls_iter: T,
) -> anyhow::Result<()> {
    let binary_id = insert_binary(tx, binary)?;

    let mut insert_syscall = tx.prepare("INSERT OR IGNORE INTO syscalls (name) VALUES (?1)")?;
    let mut get_syscall_id = tx.prepare("SELECT id FROM syscalls WHERE name = ?1")?;
    let mut insert_link = tx
        .prepare("INSERT OR IGNORE INTO binary_syscalls (binary_id, syscall_id) VALUES (?1, ?2)")?;

    for syscall in syscalls_iter {
        insert_syscall.execute([syscall])?;
        let syscall_id: i64 = get_syscall_id.query_row([syscall], |row| row.get(0))?;
        insert_link.execute([&binary_id, &syscall_id])?;
    }

    Ok(())
}

/// Update the binaries used by a profile.
pub fn update_profile<'a, T: Iterator<Item = &'a str>>(
    tx: &Transaction,
    profile: &str,
    binaries: T,
) -> anyhow::Result<()> {
    let profile_id = insert_profile(tx, profile)?;
    for binary_name in binaries {
        let binary_id = binary_id(tx, binary_name)?;
        tx.execute(
            "INSERT OR IGNORE INTO profile_binaries (profile_id, binary_id) VALUES (?1, ?2)",
            (profile_id, binary_id),
        )?;
    }
    Ok(())
}

/// Add a syscall to the database.
fn add_call(profile: &str, path: &str, call: i32) -> anyhow::Result<()> {
    with_conn(|conn| {
        let tx = conn.transaction()?;
        update_binary(&tx, path, [call].iter())?;
        update_profile(&tx, profile, [path].into_iter())?;
        tx.commit()?;
        info!(
            "{path} => {}",
            Syscall::get_name(call).unwrap_or_else(|_| format!("{call}"))
        );
        Ok(())
    })
}

/// Add a URL to the database.
fn add_url(profile: &str, url: &str) -> anyhow::Result<()> {
    with_conn(|conn| {
        let tx = conn.transaction()?;
        insert_profile_url(&tx, profile, url)?;
        tx.commit()?;
        info!("{profile} => {url}");
        Ok(())
    })
}

/// Add a URL to the database.
fn deny_url(profile: &str, url: &str) -> anyhow::Result<()> {
    with_conn(|conn| {
        let tx = conn.transaction()?;
        insert_denied_url(&tx, profile, url)?;
        tx.commit()?;
        info!("{profile} X=> {url}");
        Ok(())
    })
}

pub fn merge_database(db: &Path) -> anyhow::Result<()> {
    as_effective!({
        let temp = temp::Builder::new()
            .within(AT_HOME.join("seccomp"))
            .owner(Mode::Effective)
            .create::<temp::File>()?;
        fs::copy(db, temp.full())?;

        with_conn(|conn| {
            let tx = conn.transaction()?;
            tx.execute(
                &format!("ATTACH DATABASE '{}' AS other", temp.full().display()),
                [],
            )?;
            tx.execute_batch(
                "
        INSERT OR IGNORE INTO binaries (path)
        SELECT path FROM other.binaries;

        INSERT OR IGNORE INTO syscalls (name)
        SELECT name FROM other.syscalls;

        INSERT OR IGNORE INTO profiles (name)
        SELECT name FROM other.profiles;

        INSERT OR IGNORE INTO urls (name)
        SELECT name FROM other.urls;

        INSERT OR IGNORE INTO binary_syscalls (binary_id, syscall_id)
        SELECT b1.id, s1.id
        FROM other.binary_syscalls bs
        JOIN other.binaries b2 ON bs.binary_id = b2.id
        JOIN binaries b1 ON b1.path = b2.path
        JOIN other.syscalls s2 ON bs.syscall_id = s2.id
        JOIN syscalls s1 ON s1.name = s2.name;

        INSERT OR IGNORE INTO profile_binaries (profile_id, binary_id)
        SELECT p1.id, b1.id
        FROM other.profile_binaries pb
        JOIN other.profiles p2 ON pb.profile_id = p2.id
        JOIN profiles p1 ON p1.name = p2.name
        JOIN other.binaries b2 ON pb.binary_id = b2.id
        JOIN binaries b1 ON b1.path = b2.path;

        INSERT OR IGNORE INTO profile_urls (profile_id, url_id)
        SELECT p1.id, u1.id
        FROM other.profile_urls pu
        JOIN other.profiles p2 ON pu.profile_id = p2.id
        JOIN profiles p1 ON p1.name = p2.name
        JOIN other.urls u2 ON pu.url_id = u2.id
        JOIN urls u1 ON u1.name = u2.name;
        ",
            )?;
            tx.commit()?;
            Ok(())
        })
    })
}
