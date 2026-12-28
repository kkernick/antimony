//! Ping the document portal

use antimony::shared::{env::RUNTIME_DIR, mounted};
use anyhow::bail;
use clap::Parser;
use dbus::{
    Message,
    blocking::{BlockingSender, LocalConnection},
    strings::{BusName, Interface, Member},
};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, PollTimeout, poll},
};
use spawn::Spawner;
use std::{
    fs,
    os::fd::{AsFd, FromRawFd},
    path::PathBuf,
    time::Duration,
};

#[derive(Parser)]
#[command(
    name = "ping",
    version,
    about = "Ping the document bus",
    infer_long_args = true
)]
pub struct Cli {
    /// The instance path
    #[arg(short, long)]
    instance: String,

    /// The mountinfo FD
    #[arg(short, long)]
    mountinfo: Option<i32>,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    let connection = LocalConnection::new_session()?;
    let msg = Message::new_method_call(
        BusName::from("org.freedesktop.portal.Documents\0"),
        dbus::Path::from("/org/freedesktop/portal/documents\0"),
        Interface::from("org.freedesktop.DBus.Peer\0"),
        Member::from("Ping\0"),
    )
    .map_err(anyhow::Error::msg)?;
    if connection
        .send_with_reply_and_block(msg, Duration::from_secs(5))
        .is_err()
    {
        // Try and use systemd
        let status = Spawner::new("systemctl")?
            .args(["--user", "start", "xdg-document-portal.service"])
            .spawn()?
            .wait()?;

        if status != 0 {
            bail!("Failed to start the document portal!");
        }
    }

    let path = format!("{}/doc", RUNTIME_DIR.display());
    let mountinfo = if let Some(fd) = cli.mountinfo {
        unsafe { fs::File::from_raw_fd(fd) }
    } else {
        fs::File::open("/proc/self/mountinfo")?
    };

    let mut pollfds = [PollFd::new(mountinfo.as_fd(), PollFlags::POLLPRI)];

    loop {
        // Check before waiting: the mount may already exist (e.g. a stale
        // entry left by a dead portal, or one mounted before we started).
        if mounted(&mountinfo, &path)? {
            let doc = PathBuf::from(cli.instance).join("documents");
            fs::File::create_new(doc)?;
            return Ok(());
        }
        match poll(&mut pollfds, PollTimeout::NONE) {
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(errno) => {
                bail!("Failed to poll the mount table: {errno}");
            }
        }
    }
}
