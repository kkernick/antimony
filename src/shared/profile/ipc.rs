use crate::{
    cli,
    shared::{SortVec, extend_sortvec, profile::seccomp::Policy},
};
use bitcode::{Decode, Encode};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::fmt;

/// Networking IPC
#[derive(Default, Deserialize, Serialize, PartialEq, Eq, Clone, Debug, Decode, Encode)]
#[serde(deny_unknown_fields, default)]
pub struct Network {
    /// Monitor network traffic and notify via SECCOMP
    pub monitor: Option<Policy>,

    /// Permitted Domains
    pub allowed: Option<SortVec<String>>,

    /// Disallowed Domains, blocked with EPERM.
    pub denied: Option<SortVec<String>>,

    /// Ports the sandbox should be allowed bind to.
    pub bind: Option<SortVec<u16>>,

    /// Ports the sandbox should be allowed to connect to.
    pub connect: Option<SortVec<u16>>,
}
impl Network {
    pub fn merge(&mut self, network: Self) {
        if let Some(monitor) = network.monitor
            && self.monitor.is_none()
        {
            self.monitor = Some(monitor);
        }

        extend_sortvec(&mut self.bind, network.bind);
        extend_sortvec(&mut self.connect, network.connect);
        extend_sortvec(&mut self.allowed, network.allowed);
        extend_sortvec(&mut self.denied, network.denied);
    }
}

/// D-Bus IPC
#[derive(Default, Deserialize, Serialize, PartialEq, Eq, Clone, Debug, Decode, Encode)]
#[serde(deny_unknown_fields, default)]
pub struct DBus {
    /// Freedesktop portals.
    pub portals: Option<SortVec<Portal>>,

    /// Busses that the sandbox can see, but not interact with.
    pub sees: Option<SortVec<String>>,

    /// Busses the sandbox can talk over.
    pub talks: Option<SortVec<String>>,

    /// Busses the sandbox owns.
    pub owns: Option<SortVec<String>>,

    /// Call semantics.
    pub calls: Option<SortVec<String>>,
}
impl DBus {
    pub fn merge(&mut self, dbus: Self) {
        extend_sortvec(&mut self.portals, dbus.portals);
        extend_sortvec(&mut self.sees, dbus.sees);
        extend_sortvec(&mut self.talks, dbus.talks);
        extend_sortvec(&mut self.owns, dbus.owns);
        extend_sortvec(&mut self.calls, dbus.calls);
    }
}

/// IPC mediated via xdg-dbus-proxy.
#[derive(Default, Deserialize, Serialize, PartialEq, Eq, Clone, Debug, Decode, Encode)]
#[serde(deny_unknown_fields, default)]
pub struct Ipc {
    /// Disable all IPC, regardless of what has been set.
    pub disable: Option<bool>,

    /// Disable Flatpak compat in the sandbox; most programs require this to
    /// use Portals.
    pub no_flatpak: Option<bool>,

    /// Provide the system bus. Defaults to false
    pub system_bus: Option<bool>,

    /// Provide the user bus directly. xdg-dbus-proxy is not run. Defaults to false.
    pub user_bus: Option<bool>,

    /// Sockets paths the sandbox should be allowed to connect to (Besides user/system/proxy)
    pub sockets: Option<SortVec<String>>,

    /// xdg-dbus-proxy mediated D-Bus,
    pub dbus: Option<DBus>,

    /// Landlock mediated ports.
    pub network: Option<Network>,

    /// Provide a security-context-mediated wayland socket.
    /// This does *not* provide wayland libraries, use the
    /// wayland feature instead.
    pub wayland: Option<bool>,
}
impl Ipc {
    /// Merge two IPC sets together.
    pub fn merge(&mut self, mut ipc: Self) {
        if self.disable.is_none() {
            self.disable = ipc.disable;
        }
        if self.no_flatpak.is_none() {
            self.no_flatpak = ipc.no_flatpak;
        }
        if self.wayland.is_none() {
            self.wayland = ipc.wayland;
        }
        if self.system_bus.is_none() {
            self.system_bus = ipc.system_bus;
        }
        if self.user_bus.is_none() {
            self.user_bus = ipc.user_bus;
        }

        extend_sortvec(&mut self.sockets, ipc.sockets);

        if let Some(network) = ipc.network.take() {
            self.network.get_or_insert_default().merge(network);
        }
        if let Some(dbus) = ipc.dbus.take() {
            self.dbus.get_or_insert_default().merge(dbus);
        }
    }

    /// Construct an IPC set from the command line.
    pub fn from_args(args: &mut cli::run::Args) -> Option<Self> {
        let mut ipc: Option<Self> = None;

        if let Some(portals) = args.portals.take() {
            ipc.get_or_insert_default()
                .dbus
                .get_or_insert_default()
                .portals = Some(portals.into_iter().collect());
        }
        if let Some(see) = args.sees.take() {
            ipc.get_or_insert_default()
                .dbus
                .get_or_insert_default()
                .sees = Some(see.into_iter().collect());
        }
        if let Some(talk) = args.talks.take() {
            ipc.get_or_insert_default()
                .dbus
                .get_or_insert_default()
                .talks = Some(talk.into_iter().collect());
        }
        if let Some(own) = args.owns.take() {
            ipc.get_or_insert_default()
                .dbus
                .get_or_insert_default()
                .owns = Some(own.into_iter().collect());
        }
        if let Some(call) = args.calls.take() {
            ipc.get_or_insert_default()
                .dbus
                .get_or_insert_default()
                .calls = Some(call.into_iter().collect());
        }

        if let Some(network) = args.network {
            ipc.get_or_insert_default()
                .network
                .get_or_insert_default()
                .monitor = Some(network);
        }
        if let Some(bind) = args.binds.take() {
            ipc.get_or_insert_default()
                .network
                .get_or_insert_default()
                .bind = Some(bind.into_iter().collect());
        }
        if let Some(connect) = args.connects.take() {
            ipc.get_or_insert_default()
                .network
                .get_or_insert_default()
                .connect = Some(connect.into_iter().collect());
        }
        if let Some(allowed) = args.allowed_domains.take() {
            ipc.get_or_insert_default()
                .network
                .get_or_insert_default()
                .allowed = Some(allowed.into_iter().collect());
        }
        if let Some(denied) = args.denied_domains.take() {
            ipc.get_or_insert_default()
                .network
                .get_or_insert_default()
                .denied = Some(denied.into_iter().collect());
        }

        if let Some(v) = args.disable_ipc {
            ipc.get_or_insert_default().disable = Some(v);
        }
        if let Some(v) = args.no_flatpak {
            ipc.get_or_insert_default().no_flatpak = Some(v);
        }

        if let Some(v) = args.wayland {
            ipc.get_or_insert_default().wayland = Some(v);
        }
        if let Some(sockets) = args.sockets.take() {
            ipc.get_or_insert_default().sockets = Some(sockets.into_iter().collect());
        }
        if let Some(v) = args.user_bus {
            ipc.get_or_insert_default().user_bus = Some(v);
        }
        if let Some(v) = args.system_bus {
            ipc.get_or_insert_default().system_bus = Some(v);
        }

        ipc
    }
}

/// A non-exhaustive list of Portals. Some may not be
/// implemented for certain Desktop Environments.
/// Not all applications use portals, even if they
/// are provided to the sandbox.
#[derive(
    Eq,
    Hash,
    PartialEq,
    PartialOrd,
    Ord,
    Deserialize,
    Serialize,
    ValueEnum,
    Clone,
    Debug,
    Decode,
    Encode,
)]
#[serde(deny_unknown_fields)]
pub enum Portal {
    Background = 0,
    Camera = 1,
    Clipboard = 2,
    Documents = 3,
    FileChooser = 4,
    GlobalShortcuts = 5,
    Inhibit = 6,
    Location = 7,
    Notifications = 8,
    OpenURI = 9,
    ProxyResolver = 10,
    Realtime = 11,
    ScreenCast = 12,
    Screenshot = 13,
    Settings = 14,
    Secret = 15,
    NetworkMonitor = 16,
    RemoteDesktop = 17,
    InputCapture = 18,
}
impl fmt::Display for Portal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Background => write!(f, "Background"),
            Self::Camera => write!(f, "Camera"),
            Self::Clipboard => write!(f, "Clipboard"),
            Self::Documents => write!(f, "Documents"),
            Self::FileChooser => write!(f, "FileChooser"),
            Self::GlobalShortcuts => write!(f, "GlobalShortcuts"),
            Self::Inhibit => write!(f, "Inhibit"),
            Self::Location => write!(f, "Location"),
            Self::Notifications => write!(f, "Notifications"),
            Self::OpenURI => write!(f, "OpenURI"),
            Self::ProxyResolver => write!(f, "ProxyResolver"),
            Self::Realtime => write!(f, "Realtime"),
            Self::ScreenCast => write!(f, "ScreenCast"),
            Self::Screenshot => write!(f, "Screenshot"),
            Self::Settings => write!(f, "Settings"),
            Self::Secret => write!(f, "Secret"),
            Self::NetworkMonitor => write!(f, "NetworkMonitor"),
            Self::RemoteDesktop => write!(f, "RemoteDesktop"),
            Self::InputCapture => write!(f, "InputCapture"),
        }
    }
}
