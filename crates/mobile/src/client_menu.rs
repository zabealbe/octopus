//! Pairing from the client menu: the phone takes its name on its first pairing and keeps it for every later one.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;
use octopus_client::demo;
use octopus_client::servers::{self, Config};
use octopus_proto::pairing::{Invite, Link};
use octopus_shell::hub::Hub;
use tauri::State;

const NAME_FILE: &str = "name";

pub(crate) struct Phone {
    config: Config,
    named: AtomicBool,
}

impl Phone {
    /// The phone and the name it is known by: the one kept at its first pairing, else the one the OS reports.
    pub fn load(config: Config, reported: impl FnOnce() -> anyhow::Result<String>) -> anyhow::Result<(Self, String)> {
        let path = config.file(NAME_FILE);
        let (named, name) = match servers::read_text(&path)? {
            Some(name) => (true, name),
            None => (false, reported()?),
        };
        Ok((Self { config, named: AtomicBool::new(named) }, name))
    }

    fn keep_name(&self, name: &str) -> anyhow::Result<()> {
        servers::write_text(&self.config.file(NAME_FILE), name)?;
        self.named.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn drop_name(&self) -> anyhow::Result<()> {
        let path = self.config.file(NAME_FILE);
        std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        self.named.store(false, Ordering::Relaxed);
        Ok(())
    }
}

/// Whether the phone has its name, which it takes on its first pairing.
#[tauri::command]
pub(crate) fn phone_named(phone: State<Phone>) -> bool {
    phone.named.load(Ordering::Relaxed)
}

/// Reads the id, in hex, of the server an invite pairs, shown before pairing spends it, naming the part of the
/// invite that is wrong.
#[tauri::command]
pub(crate) fn phone_invite_id(invite: String) -> Result<String, String> {
    if let Some(id) = demo::id_of(&invite) {
        return Ok(id.hex());
    }
    let invite: Invite = invite.trim().parse()?;
    Ok(invite.reach.server.hex())
}

/// Pairs with the server `invite` names and resolves to its name. A phone that has never paired names itself `name`
/// first; a named phone passes none.
#[tauri::command]
pub(crate) async fn phone_pair(
    hub: State<'_, Arc<Hub>>,
    phone: State<'_, Phone>,
    invite: String,
    name: Option<String>,
) -> Result<String, String> {
    if demo::is_code(&invite) {
        return named(&hub, &phone, name, async || demo::pair(&hub.me, demo::Computer::Tidepool)).await;
    }
    let invite: Invite = invite.trim().parse()?;
    if let Some(listed) = hub.listed_as(&invite.reach.server) {
        return Err(format!("Already paired as {listed}."));
    }
    named(&hub, &phone, name, async || hub.pair(&invite).await).await
}

/// Reads a link before the phone asks on it, naming the part that is wrong.
#[tauri::command]
pub(crate) fn phone_link(link: String) -> Result<(), String> {
    link.trim().parse::<Link>().map(drop)
}

/// Asks on `link` as the new device the phone would become, resolving to the six digits both devices show. A phone
/// that has never paired names itself `name` first; a named phone passes none.
#[tauri::command]
pub(crate) async fn phone_ask(
    hub: State<'_, Arc<Hub>>,
    phone: State<'_, Phone>,
    link: String,
    name: Option<String>,
) -> Result<String, String> {
    let link: Link = link.trim().parse()?;
    named(&hub, &phone, name, async || hub.ask_in(&link).await).await
}

/// Gives back the name the phone took to ask on a link it then joined nothing through, so the next pairing or join asks
/// for a name again.
#[tauri::command]
pub(crate) fn phone_unname(phone: State<Phone>) -> Result<(), String> {
    phone.drop_name().map_err(|error| format!("{error:#}"))
}

/// Runs `act` under the name a phone that has never paired takes, which it gives back if `act` fails.
async fn named<T>(
    hub: &Hub,
    phone: &Phone,
    name: Option<String>,
    act: impl AsyncFnOnce() -> anyhow::Result<T>,
) -> Result<T, String> {
    let naming = !phone.named.load(Ordering::Relaxed);
    match (naming, name.as_deref().map(str::trim)) {
        (true, Some("") | None) => return Err("name this phone before its first pairing".into()),
        (true, Some(name)) => {
            hub.me.rename(name.to_string()).map_err(|error| format!("{error:#}"))?;
            phone.keep_name(name).map_err(|error| format!("{error:#}"))?;
        }
        (false, Some(_)) => return Err("this phone keeps the name it first paired with".into()),
        (false, None) => {}
    }
    match act().await {
        Ok(done) => Ok(done),
        Err(error) if naming => Err(match phone.drop_name() {
            Ok(()) => format!("{error:#}"),
            Err(dropping) => format!("{error:#}; and {dropping:#}"),
        }),
        Err(error) => Err(format!("{error:#}")),
    }
}
