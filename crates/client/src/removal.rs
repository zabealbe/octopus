//! Removing a device from the account, this one included, and starting over as a new device in an account of its own.

use anyhow::bail;
use octopus_proto::account::{Account, Change};
use octopus_proto::device::{DeviceId, DeviceKey};
use octopus_proto::settings::Settings;

use crate::connection::{Identity, Reached};

/// Removes `device` from the account and tells the `reached` servers, naming each that could not be told; it hears
/// the removal when this device next reaches it.
pub async fn remove(me: &Identity, device: DeviceId, reached: &[Reached]) -> anyhow::Result<Vec<String>> {
    if device == me.key().id() {
        bail!("this is this device; leave the account instead");
    }
    me.account.append(Change::Remove { device })?;
    Ok(deliver(me, reached).await)
}

/// Removes this device from its account and tells the `reached` servers, which are all it can tell: a device that is
/// out delivers nothing more. Names each server that could not be told.
pub(crate) async fn remove_self(me: &Identity, reached: &[Reached]) -> anyhow::Result<Vec<String>> {
    me.account.append(Change::Remove { device: me.key().id() })?;
    Ok(deliver(me, reached).await)
}

/// Leaves the account, telling the `reached` servers, and starts over as a new device in an account of its own.
/// Names each server that could not be told.
pub async fn leave(me: &Identity, reached: &[Reached]) -> anyhow::Result<Vec<String>> {
    let untold = remove_self(me, reached).await?;
    start_over(me)?;
    Ok(untold)
}

/// Becomes a new device, with a new key, in a first account of its own with no servers.
pub fn start_over(me: &Identity) -> anyhow::Result<()> {
    let key = DeviceKey::generate();
    let account = Account::first(key.public());
    let settings = Settings::new(account.id());
    me.become_device(key, account, settings)
}

/// Sends each of `reached` what it lacks of the account, naming each that could not take it.
async fn deliver(me: &Identity, reached: &[Reached]) -> Vec<String> {
    let mut problems = Vec::new();
    for (server, connection) in reached {
        if let Err(error) = connection.deliver(me).await {
            problems.push(format!("{server}: {error:#}"));
        }
    }
    problems
}
