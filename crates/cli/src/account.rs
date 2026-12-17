//! The account verbs: what this device's account holds, linking and joining devices, removing them, and leaving.

use std::io::IsTerminal;
use std::sync::Arc;

use anyhow::{anyhow, bail};
use clap::Subcommand;
use futures::future::join_all;
use octopus_client::servers::{self, Config, Server, Servers};
use octopus_client::{Connection, Identity, Reached, linking, removal};
use octopus_proto::pairing::Link;
use serde::Serialize;

use crate::commands::SERVER_HELP;
use crate::{connect_as, print};

#[derive(Subcommand)]
pub enum AccountVerb {
    /// Show this device's account: its id, its devices and the servers it lists.
    Show,
    /// Make a link another device joins this account with, then wait for that device and ask here, in the terminal,
    /// whether to let it in. The named server holds the link for 10 minutes.
    Link {
        #[arg(long, help = SERVER_HELP)]
        server: String,
    },
    /// Join the account of the device that made a link, as a new device, once that device lets this one in. This
    /// device must be its account's one device, or removed from it.
    Join {
        /// The link `account link` printed: octopus://<server id>?link=…&account=…&at=…&relay=….
        #[arg(long)]
        link: String,
    },
    /// Remove another device from this account; it loses every server of the account.
    Remove {
        /// The device's name, as `account show` lists it.
        #[arg(long)]
        device: String,
    },
    /// Leave this account and start over as a new device in a fresh account of its own, with no servers.
    Leave,
    /// Start over as a new device in a fresh account with no servers, as a device its account removed does.
    StartOver,
}

#[derive(Serialize)]
struct Shown {
    account: String,
    member: bool,
    devices: Vec<Device>,
    servers: Vec<Server>,
}

#[derive(Serialize)]
struct Device {
    name: String,
    id: String,
    this: bool,
}

#[derive(Serialize)]
struct Linked {
    link: Link,
    expires_at: i64,
}

#[derive(Serialize)]
struct Synced {
    synced: Vec<String>,
    unreachable: Vec<String>,
    /// The servers the account forgot that this device could not tell yet; it tells them once they answer.
    untold: Vec<String>,
}

fn shown(config: &Config, me: &Identity) -> anyhow::Result<Shown> {
    let (state, key) = (me.account.state(), me.key());
    let devices = state
        .members
        .iter()
        .map(|member| Device { name: member.name.clone(), id: member.id.to_string(), this: member.id == key.id() })
        .collect();
    Ok(Shown {
        account: me.account.account().id().to_string(),
        member: me.in_account(),
        devices,
        servers: Servers::load(config)?.reachable(me),
    })
}

/// Dials every server this client lists at once, which syncs the account with each.
async fn dial_all(config: &Config, me: &Identity) -> anyhow::Result<Vec<(String, anyhow::Result<Connection>)>> {
    let servers = Servers::load(config)?.reachable(me);
    let dials =
        servers.into_iter().map(|server| async move { (server.name, Connection::connect(&server.address, me).await) });
    Ok(join_all(dials).await)
}

/// Syncs the account with every server this client reaches, and tells each server the account forgot to stop
/// trusting it, naming the ones it could not reach.
pub(crate) async fn sync_everywhere(config: &Config, me: &Identity) -> anyhow::Result<()> {
    let (mut synced, mut unreachable) = (Vec::new(), Vec::new());
    for (server, dialled) in dial_all(config, me).await? {
        match dialled {
            Ok(_) => synced.push(server),
            Err(error) => unreachable.push(format!("{server}: {error:#}")),
        }
    }
    let untold = servers::sever_forgotten(me).await;
    print(&Synced { synced, unreachable, untold })
}

/// Every server this device reaches now, connected.
async fn reach_all(config: &Config, me: &Identity) -> anyhow::Result<Vec<Reached>> {
    let mut reached = Vec::new();
    for (server, dialled) in dial_all(config, me).await? {
        match dialled {
            Ok(connection) => reached.push((server, Arc::new(connection))),
            Err(error) => eprintln!("octopus: {server} is unreachable: {error:#}"),
        }
    }
    Ok(reached)
}

async fn link(config: &Config, me: &Identity, server: &str) -> anyhow::Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!("letting a device in is asked in a terminal; run this in one");
    }
    let connection = connect_as(config, me, server).await?;
    let (link, expires_at) = linking::open_link(&connection, me).await?;
    let secret = link.secret;
    eprintln!("{}", octopus_client::qr::text(&link)?);
    print(&Linked { link, expires_at })?;
    let Some(asked) = linking::asked(&connection, &secret).await? else {
        bail!("no device read the link in time");
    };
    let (name, number) = (asked.name.clone(), asked.number.clone());
    eprint!("{name:?} asks to join, showing {number}. Let it in if it shows the same number [y/N] ");
    let mut typed = String::new();
    std::io::stdin().read_line(&mut typed)?;
    if !typed.trim().eq_ignore_ascii_case("y") {
        linking::refuse(&connection, &secret).await?;
        bail!("{name:?} was not let in");
    }
    linking::admit(&connection, me, &secret, asked).await?;
    sync_everywhere(config, me).await
}

async fn join(config: &Config, me: &Identity, link: &str) -> anyhow::Result<()> {
    let link: Link = link.parse().map_err(|error: String| anyhow!(error))?;
    let asking = linking::ask_in(&link, me).await?;
    eprintln!("Let this device in on the other one, if it shows {}.", asking.number);
    let let_in = asking.answered().await?;
    let reached = reach_all(config, me).await?;
    for server in linking::join(let_in, me, &reached).await? {
        eprintln!("octopus: left the account here, but could not tell {server}");
    }
    reach_all(config, me).await?;
    print(&shown(config, me)?)
}

async fn remove(config: &Config, me: &Identity, device: &str) -> anyhow::Result<()> {
    let state = me.account.state();
    let named: Vec<_> = state.members.iter().filter(|member| member.name == device).collect();
    let id = match named.as_slice() {
        [member] => member.id,
        [] => bail!("no device named {device} in this account"),
        _ => bail!("{} devices are named {device}; rename one first", named.len()),
    };
    let reached = reach_all(config, me).await?;
    for server in removal::remove(me, id, &reached).await? {
        eprintln!("octopus: removed the device, but could not tell {server}");
    }
    sync_everywhere(config, me).await
}

async fn leave(config: &Config, me: &Identity) -> anyhow::Result<()> {
    let reached = reach_all(config, me).await?;
    for server in removal::leave(me, &reached).await? {
        eprintln!("octopus: left the account, but could not tell {server}");
    }
    print(&shown(config, me)?)
}

fn start_over(config: &Config, me: &Identity) -> anyhow::Result<()> {
    if me.in_account() {
        bail!("this device is in its account; `account leave` leaves it first");
    }
    removal::start_over(me)?;
    print(&shown(config, me)?)
}

impl AccountVerb {
    pub async fn run(self) -> anyhow::Result<()> {
        let config = Config::user()?;
        let me = Identity::load(&config)?;
        match self {
            Self::Show => print(&shown(&config, &me)?),
            Self::Link { server } => link(&config, &me, &server).await,
            Self::Join { link } => join(&config, &me, &link).await,
            Self::Remove { device } => remove(&config, &me, &device).await,
            Self::Leave => leave(&config, &me).await,
            Self::StartOver => start_over(&config, &me),
        }
    }
}
