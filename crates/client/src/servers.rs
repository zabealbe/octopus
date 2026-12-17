//! The servers this client knows, the only server data it persists, and pairing, which adds a remote one.

use std::fmt;
use std::path::PathBuf;

use anyhow::{Context, anyhow, bail};
use futures::future::join_all;
use octopus_proto::Error;
use octopus_proto::account::{Change, as_name};
use octopus_proto::device::DeviceId;
use octopus_proto::ops::{PairingIntroduce, PairingPair};
use octopus_proto::pairing::{Invite, Reach};
use octopus_proto::remote::{EndpointId, RelayUrl};
use octopus_proto::settings::Settings;
use serde::{Deserialize, Serialize};

use crate::account::{self, Book, KeyStore};
use crate::connection::{Connection, Identity};
use crate::knock::{Knock, PROMPT};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "path", rename_all = "snake_case", deny_unknown_fields)]
pub enum Address {
    /// A server on this machine, which admits this OS user with no pairing.
    Local { socket: PathBuf },
    /// A paired server on another machine, checked against its pinned `id` and dialled at its `endpoint`.
    Remote { id: DeviceId, endpoint: EndpointId, relay: RelayUrl },
}

impl From<Reach> for Address {
    fn from(Reach { server, endpoint, relay }: Reach) -> Self {
        Self::Remote { id: server, endpoint, relay }
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local { socket } => write!(f, "{}", socket.display()),
            Self::Remote { id, relay, .. } => write!(f, "{id} at {relay}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub name: String,
    pub address: Address,
}

impl Server {
    /// A client keys a server's tasks as `<name>/<task>`, and a relative socket would depend on where it started.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.name.is_empty() || self.name.contains('/') {
            bail!("a server name is non-empty and has no '/': {:?}", self.name);
        }
        match &self.address {
            Address::Local { socket } if !socket.is_absolute() => {
                bail!("the socket of {} must be an absolute path: {}", self.name, socket.display())
            }
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Servers {
    pub servers: Vec<Server>,
}

const SERVERS_FILE: &str = "servers.json";
const DEVICE_KEY_FILE: &str = "device-2.key";

/// The directory this client keeps its files in.
#[derive(Debug, Clone)]
pub struct Config(PathBuf);

impl Config {
    /// This OS user's octopus config directory, which every desktop client and the CLI share.
    pub fn user() -> anyhow::Result<Self> {
        Ok(Self(dirs::config_dir().ok_or_else(|| anyhow!("no config directory on this platform"))?.join("octopus")))
    }

    pub fn at(dir: PathBuf) -> Self {
        Self(dir)
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

/// The file's text, or none when there is no such file.
pub fn read_text(path: &std::path::Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

pub fn write_text(path: &std::path::Path, text: &str) -> anyhow::Result<()> {
    create_parent(path)?;
    std::fs::write(path, text).with_context(|| format!("write {}", path.display()))
}

pub fn create_parent(path: &std::path::Path) -> anyhow::Result<()> {
    let parent = path.parent().expect("a config file lives in a directory");
    private_dir(parent).with_context(|| format!("create {}", parent.display()))
}

/// Makes `dir` if it is missing, and leaves it to this OS user alone.
pub fn private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

impl Servers {
    /// The servers on this machine.
    pub fn load(config: &Config) -> anyhow::Result<Self> {
        let path = config.file(SERVERS_FILE);
        let Some(text) = read_text(&path)? else { return Ok(Self::default()) };
        let servers: Self = serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        servers.servers.iter().try_for_each(Server::validate).with_context(|| format!("check {}", path.display()))?;
        Ok(servers)
    }

    /// Every server this client reaches: the ones on this machine, then, while `me`'s account holds it, every one the
    /// account lists but those on this machine, each under a name no earlier one takes.
    pub fn reachable(&self, me: &Identity) -> Vec<Server> {
        let mut reachable = self.servers.clone();
        if !me.in_account() {
            return reachable;
        }
        let mine = me.key().id();
        for listed in me.account.state().servers.into_iter().filter(|listed| listed.host != Some(mine)) {
            let mut name = listed.name.replace('/', "-");
            if name.is_empty() || reachable.iter().any(|known| known.name == name) {
                name = format!("{name}-{}", &listed.id.hex()[..4]);
            }
            reachable.push(Server {
                name,
                address: Address::Remote { id: listed.id, endpoint: listed.endpoint, relay: listed.relay },
            });
        }
        reachable
    }

    /// The server this client reaches by `name`.
    pub fn reach(&self, me: &Identity, name: &str) -> anyhow::Result<Server> {
        self.reachable(me).into_iter().find(|known| known.name == name).ok_or_else(|| no_server(name))
    }

    pub fn save(&self, config: &Config) -> anyhow::Result<()> {
        write_text(&config.file(SERVERS_FILE), &serde_json::to_string_pretty(self)?)
    }

    /// Refuses a name already listed at another address.
    pub fn add(&mut self, server: Server) -> anyhow::Result<()> {
        server.validate()?;
        if let Some(known) = self.servers.iter().find(|known| known.name == server.name)
            && known.address != server.address
        {
            bail!("a server named {} is already listed at {}", server.name, known.address);
        }
        self.servers.retain(|known| known.name != server.name);
        self.servers.push(server);
        Ok(())
    }

    /// Lists `server` in the saved list.
    pub fn remember(config: &Config, server: Server) -> anyhow::Result<Self> {
        let mut servers = Self::load(config)?;
        servers.add(server)?;
        servers.save(config)?;
        Ok(servers)
    }
}

/// The device key kept in a file beside the server list, readable by this OS user alone.
struct KeyFile(PathBuf);

impl KeyStore for KeyFile {
    fn load(&self) -> anyhow::Result<Option<Vec<u8>>> {
        match std::fs::read(&self.0) {
            Ok(seeds) => Ok(Some(seeds)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("read {}", self.0.display())),
        }
    }

    fn keep(&self, seeds: &[u8]) -> anyhow::Result<()> {
        create_parent(&self.0)?;
        account::replace(&self.0, seeds)
    }
}

impl Identity {
    /// This machine's name, and the device whose key is kept beside the server list.
    pub fn load(config: &Config) -> anyhow::Result<Self> {
        Self::open(machine_name()?, Box::new(KeyFile(config.file(DEVICE_KEY_FILE))), config)
    }

    /// This device under `name`, its key kept in `keys` and its account in `config`.
    pub fn open(name: String, keys: Box<dyn KeyStore>, config: &Config) -> anyhow::Result<Self> {
        Self::new(name, Book::load(config, keys)?)
    }
}

/// The name the user gave this computer, which names both its server and its client. macOS's hostname follows the
/// network it joins, so it names neither there.
pub fn machine_name() -> anyhow::Result<String> {
    #[cfg(target_os = "macos")]
    {
        const UNNAMED: &str = "this Mac has no name; set one in System Settings > General > Sharing";
        let output = std::process::Command::new("/usr/sbin/scutil").args(["--get", "ComputerName"]).output();
        let output = output.context("run scutil")?;
        let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !output.status.success() || name.is_empty() {
            bail!(UNNAMED);
        }
        Ok(name)
    }
    #[cfg(not(target_os = "macos"))]
    Ok(gethostname::gethostname().to_string_lossy().into_owned())
}

/// Pairs with the server `invite` names: the account it is handed already lists it, and keeps that entry once the
/// server trusts the account.
pub async fn pair(invite: &Invite, me: &Identity) -> anyhow::Result<Server> {
    let key = me.key();
    let mut asking = Knock::dial(me, &key, &invite.reach, Error::CodeRefused).await?;
    let paired = asking.ask(1, PairingPair { code: invite.code }, PROMPT).await?;
    let name = as_name(&paired.server);
    let listed = Server { name: name.clone(), address: invite.reach.clone().into() };
    listed.validate()?;
    let Reach { server, endpoint, relay } = invite.reach.clone();
    let mut account = me.account.account();
    let entry = account
        .append(&key, Change::ListServer { server, endpoint, relay, name, host: None })
        .map_err(|error| anyhow!(error))?;
    asking.ask(2, PairingIntroduce { client: me.name(), account: account.clone() }, PROMPT).await?;
    asking.done();
    me.account.absorb(account.id(), &[entry], &Settings::new(account.id()))?;
    Ok(listed)
}

/// Renames a server this client reaches: in this machine's list for one on it, else in the account.
pub fn rename(config: &Config, me: &Identity, from: &str, to: &str) -> anyhow::Result<()> {
    let mut locals = Servers::load(config)?;
    if from != to && locals.reach(me, to).is_ok() {
        bail!("a server named {to} is already listed");
    }
    let server = locals.reach(me, from)?;
    Server { name: to.to_string(), address: server.address.clone() }.validate()?;
    match server.address {
        Address::Local { .. } => {
            let known = locals.servers.iter_mut().find(|known| known.name == from).expect("reach found it here");
            known.name = to.to_string();
            locals.save(config)
        }
        Address::Remote { id, .. } => {
            let listed =
                me.account.state().servers.into_iter().find(|listed| listed.id == id).ok_or_else(|| no_server(from))?;
            me.account.append(account::relisting(&listed, to)).map(drop)
        }
    }
}

/// Removes a server this client reaches from the account, so every device stops using it, and tells the server to
/// stop trusting the account. One on this machine also leaves this machine's list until the app next starts; a remote
/// one that cannot be told now is told by `sever_forgotten` once it answers. Resolves to whether the server was told.
pub async fn forget(config: &Config, me: &Identity, name: &str) -> anyhow::Result<bool> {
    let mut locals = Servers::load(config)?;
    let server = locals.reach(me, name)?;
    let id = match &server.address {
        Address::Local { .. } => {
            let dialled = Connection::connect(&server.address, me).await.ok().map(|connected| connected.server().id);
            locals.servers.retain(|known| known.name != name);
            locals.save(config)?;
            dialled.or_else(|| hosted_here(me))
        }
        Address::Remote { id, .. } => Some(*id),
    };
    if let Some(id) = id.filter(|id| me.account.state().servers.iter().any(|listed| listed.id == *id)) {
        me.account.append(Change::ForgetServer { server: id })?;
    }
    let told = Connection::sever(&server.address, me).await.is_ok();
    if let Some(id) = id.filter(|_| told) {
        me.account.severed(id)?;
    }
    Ok(told)
}

/// The server the account lists as hosted on this device.
fn hosted_here(me: &Identity) -> Option<DeviceId> {
    let mine = Some(me.key().id());
    me.account.state().servers.into_iter().find(|listed| listed.host == mine).map(|listed| listed.id)
}

/// Tells each server the account forgot, and this device has not told yet, to stop trusting the account, naming each
/// that could not be told now.
pub async fn sever_forgotten(me: &Identity) -> Vec<String> {
    if !me.in_account() {
        return Vec::new();
    }
    let mine = Some(me.key().id());
    let severing = me.account.unsevered().into_iter().filter(|server| server.host != mine).map(|server| async move {
        let address = Address::Remote { id: server.id, endpoint: server.endpoint, relay: server.relay };
        Connection::sever(&address, me)
            .await
            .and_then(|()| me.account.severed(server.id))
            .err()
            .map(|error| format!("{}: {error:#}", server.name))
    });
    join_all(severing).await.into_iter().flatten().collect()
}

fn no_server(name: &str) -> anyhow::Error {
    anyhow!("no server named {name}; `octopus account show` lists the ones this client reaches")
}
