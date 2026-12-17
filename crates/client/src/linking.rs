//! Linking a new device into this account, and joining another account as a new device. Both sides draw a number, the
//! joining one committing to its own before it learns the other's, and each shows the six digits the two come to.

use std::time::Duration;

use anyhow::{anyhow, bail};
use octopus_proto::Error;
use octopus_proto::account::{self, Account, Change};
use octopus_proto::device::{DeviceKey, PublicKeys, Signature};
use octopus_proto::ops::{
    AccountAnswer, AccountAsk, AccountAsked, AccountOffer, AccountSync, Hosted, Joining, Offered, Revealed,
    SessionHello,
};
use octopus_proto::pairing::{Link, Reach, Secret, commitment, draw, link_id, link_number, link_proof};
use octopus_proto::settings::Settings;

use crate::connection::{CallError, Connection, Identity, Reached};
use crate::knock::{Knock, PROMPT};
use crate::removal;

/// A link is good for 10 minutes, and its server answers once they are up.
const APPROVAL_PATIENCE: Duration = Duration::from_secs(11 * 60);

/// Opens a link into `me`'s account, held by `connection`'s server, beside when it closes.
pub async fn open_link(connection: &Connection, me: &Identity) -> Result<(Link, i64), CallError> {
    let (secret, account) = (Secret::random(), me.account.account().id());
    let offer = connection.call(&AccountOffer { account, link: link_id(&secret) }).await?;
    let Hosted { id: server, endpoint, relay, .. } = connection.server().clone();
    Ok((Link { secret, account, reach: Reach { server, endpoint, relay } }, offer.expires_at))
}

/// A device that asked on this client's link and traded numbers with it.
#[derive(Clone)]
pub struct Asked {
    pub name: String,
    /// The six digits the asking device shows too.
    pub number: String,
    device: PublicKeys,
    consent: Signature,
}

/// Waits for a device to ask on the link of `secret`, which `connection`'s server holds, and trades numbers with it;
/// none once the link ends. A device that did not read the link, or reveals another number than it committed to, ends
/// the link.
pub async fn asked(connection: &Connection, secret: &Secret) -> anyhow::Result<Option<Asked>> {
    let link = link_id(secret);
    let Some(Joining::Asks(asking)) = connection.call(&AccountAsked { link, reveal: None }).await? else {
        return Ok(None);
    };
    if asking.proof != link_proof(secret, &asking.device.id(), &asking.name) {
        refuse(connection, secret).await?;
        bail!("the link's server passed on a device that never read the link; make a new one on another server");
    }
    let offered = draw();
    let Some(Joining::Reveals(revealed)) = connection.call(&AccountAsked { link, reveal: Some(offered) }).await? else {
        return Ok(None);
    };
    if commitment(&revealed.reveal) != asking.commitment {
        refuse(connection, secret).await?;
        bail!("the asking device revealed another number than it committed to; make a new link");
    }
    let number = link_number(&offered, &revealed.reveal);
    Ok(Some(Asked { name: asking.name, number, device: asking.device, consent: revealed.consent }))
}

/// Declines whichever device asked on the link of `secret`, ending the link.
pub async fn refuse(connection: &Connection, secret: &Secret) -> Result<(), CallError> {
    connection.call(&AccountAnswer { link: link_id(secret), admit: None }).await.map(drop)
}

/// Lets in the device that asked on the link of `secret`, counter-signing the admission it signed. This device's copy
/// takes the admission once the server did.
pub async fn admit(connection: &Connection, me: &Identity, secret: &Secret, asked: Asked) -> anyhow::Result<()> {
    let Asked { name, device, consent, .. } = asked;
    let mut account = me.account.account();
    let admit = account.append(&me.key(), Change::Admit { device, name, consent }).map_err(|error| anyhow!(error))?;
    connection.call(&AccountAnswer { link: link_id(secret), admit: Some(admit.clone()) }).await?;
    me.account.absorb(account.id(), &[admit], &Settings::new(account.id()))
}

/// This device asking on a link as the new device it would become, once the two devices traded numbers.
pub struct Asking {
    pub number: String,
    link: Link,
    key: DeviceKey,
    knock: Knock,
}

/// An account that let this device in, which it has not joined yet.
pub struct LetIn {
    pub account: Account,
    settings: Settings,
    link: Link,
    key: DeviceKey,
}

/// Asks on `link` as a new device, refused while this device's account holds another or is the link's own.
pub async fn ask_in(link: &Link, me: &Identity) -> anyhow::Result<Asking> {
    let (state, account) = (me.account.state(), me.account.account().id());
    if link.account == account && me.in_account() {
        bail!("this device is already in the link's account");
    }
    if me.in_account() && state.members.len() > 1 {
        bail!("this device is in an account with other devices; leave it first");
    }
    let (key, name, drawn) = (DeviceKey::generate(), me.name(), draw());
    let proof = link_proof(&link.secret, &key.id(), &name);
    let consent = account::consent(link.account, &key, &name);
    let mut knock = Knock::dial(me, &key, &link.reach, Error::LinkEnded).await?;
    let ask = AccountAsk { link: link_id(&link.secret), name, proof, commitment: commitment(&drawn) };
    knock.request(1, ask).await?;
    let offered: Offered = knock.reply(1, APPROVAL_PATIENCE).await?;
    knock.send(&Revealed { reveal: drawn, consent }).await?;
    let number = link_number(&offered.reveal, &drawn);
    Ok(Asking { number, link: link.clone(), key, knock })
}

impl Asking {
    /// Waits for the link's maker to answer, resolving to the account it let this device into.
    pub async fn answered(mut self) -> anyhow::Result<LetIn> {
        let let_in: octopus_proto::ops::LetIn = self.knock.reply(1, APPROVAL_PATIENCE).await?;
        self.knock.done();
        let account = Account::checked(&let_in.account).map_err(|error| anyhow!(error))?;
        let server = self.link.reach.server;
        if account.id() != self.link.account {
            bail!("{server} answered with an account the link is not for");
        }
        if !account.state().is_member(&self.key.id()) {
            bail!("{server} answered with an account this device is not in");
        }
        Ok(LetIn { account, settings: let_in.settings, link: self.link, key: self.key })
    }
}

/// Moves this device into the account that let it in, as the device it asked as. A device still in an account of its
/// own removes itself there first, telling the `reached` servers, and names each that could not be told.
pub async fn join(let_in: LetIn, me: &Identity, reached: &[Reached]) -> anyhow::Result<Vec<String>> {
    let untold = if me.in_account() { removal::remove_self(me, reached).await? } else { Vec::new() };
    let mut settings = Settings::new(let_in.account.id());
    settings.merge(&let_in.settings, &let_in.account.state()).map_err(|error| anyhow!(error))?;
    me.become_device(let_in.key, let_in.account, settings)?;
    Ok(untold)
}

/// Turns down the account that let this device in: the device it asked as removes itself there.
pub async fn turn_down(let_in: LetIn, me: &Identity) -> anyhow::Result<()> {
    let LetIn { mut account, link, key, .. } = let_in;
    let held = account.ids();
    account.append(&key, Change::Remove { device: key.id() }).map_err(|error| anyhow!(error))?;
    let holds = octopus_proto::account::Holds { entries: account.ids(), sets: Vec::new() };
    let id = account.id();
    let op = AccountSync { account: id, holds, entries: account.since(&held), settings: Settings::new(id) };
    let mut knock = Knock::dial(me, &key, &link.reach, Error::Unpaired).await?;
    knock.ask(1, SessionHello { client: me.name() }, PROMPT).await?;
    knock.ask(2, op, PROMPT).await?;
    knock.done();
    Ok(())
}
