//! Letting a new device into an account: a device in it opens a one-time link, the first device to ask locks it, the
//! two trade random numbers through the server, committed before revealed, and the link's maker answers. A device that
//! only holds the link is let in by nobody.

use octopus_proto::Error;
use octopus_proto::account::{AccountId, Change, Digest, Signed};
use octopus_proto::device::{DeviceId, PublicKeys};
use octopus_proto::ops::{
    AccountAnswer, AccountAsk, AccountAsked, AccountOffer, Asking, Done, Joining, LetIn, LinkOffer, Offered, Revealed,
};
use octopus_proto::pairing::LinkId;
use tokio::sync::watch;

use crate::client::{self, Client};
use crate::pairing::OFFER_LIFETIME_MS;
use crate::{Server, State, lock, now};

/// Where a link stands; each step waits on the one before it.
#[derive(Clone)]
enum Phase {
    Open,
    Asked(Asking),
    Offered(Digest),
    Revealed(Revealed),
    Answered { admitted: bool },
}

struct Link {
    id: LinkId,
    account: AccountId,
    expires_at: i64,
    /// The client that opened it, which alone answers.
    by: Client,
    phase: watch::Sender<Phase>,
}

/// Kept in memory only: a server restart ends every link. A link that ends drops its sender, which wakes every wait on
/// it.
#[derive(Default)]
pub(crate) struct Links(Vec<Link>);

impl Links {
    fn forget_expired(&mut self, now: i64) {
        self.0.retain(|link| link.expires_at > now);
    }

    /// Whether a link is live, so an ask can reach it: the first locks it, and a second ends it.
    pub(crate) fn live(&mut self, now: i64) -> bool {
        self.forget_expired(now);
        !self.0.is_empty()
    }

    fn find(&mut self, now: i64, id: &LinkId) -> Result<&Link, Error> {
        self.forget_expired(now);
        self.0.iter().find(|link| link.id == *id).ok_or(Error::LinkEnded)
    }

    fn end(&mut self, id: &LinkId) {
        self.0.retain(|link| link.id != *id);
    }

    /// Ends every link into an account `holds` no longer trusts, or made by a paired device it no longer holds in it.
    pub(crate) fn keep_held(&mut self, holds: impl Fn(&AccountId, Option<&DeviceId>) -> bool) {
        self.0.retain(|link| match &link.by {
            Client::Paired(id) => holds(&link.account, Some(id)),
            Client::Local(_) => holds(&link.account, None),
        });
    }
}

/// The phase `reached` picks out, or none once the link ends or `expires_at` comes first.
async fn until(mut phase: watch::Receiver<Phase>, expires_at: i64, reached: impl Fn(&Phase) -> bool) -> Option<Phase> {
    let left = std::time::Duration::from_millis((expires_at - now()).max(0).cast_unsigned());
    let waited = tokio::time::timeout(left, phase.wait_for(|phase| reached(phase))).await;
    Some(waited.ok()?.ok()?.clone())
}

impl Server {
    /// Opens a link in place of any this client opened before.
    pub(crate) fn account_offer(&self, client: &Client, op: AccountOffer) -> Result<LinkOffer, Error> {
        self.check_member(&lock(&self.state), client, &op.account)?;
        let expires_at = now() + OFFER_LIFETIME_MS;
        let mut links = lock(&self.links);
        links.0.retain(|link| link.by != *client);
        let (by, phase) = (client.clone(), watch::Sender::new(Phase::Open));
        links.0.push(Link { id: op.link, account: op.account, expires_at, by, phase });
        Ok(LinkOffer { expires_at })
    }

    /// Waits for a device to ask on the client's link, or reveals the client's number to the device that asked and
    /// waits for the device's own.
    pub(crate) async fn account_asked(&self, client: &Client, op: AccountAsked) -> Result<Option<Joining>, Error> {
        let (phase, expires_at) = {
            let mut links = lock(&self.links);
            let link = links.find(now(), &op.link)?;
            if link.by != *client {
                return Err(Error::LinkEnded);
            }
            if let Some(reveal) = op.reveal {
                let offered = link.phase.send_if_modified(|phase| {
                    let asked = matches!(phase, Phase::Asked(_));
                    if asked {
                        *phase = Phase::Offered(reveal);
                    }
                    asked
                });
                if !offered {
                    return Err(Error::conflict("no device waits for this client's number on the link"));
                }
            }
            (link.phase.subscribe(), link.expires_at)
        };
        Ok(match until(phase, expires_at, |phase| matches!(phase, Phase::Asked(_) | Phase::Revealed(_))).await {
            Some(Phase::Asked(asking)) if op.reveal.is_none() => Some(Joining::Asks(asking)),
            Some(Phase::Revealed(revealed)) => Some(Joining::Reveals(revealed)),
            _ => None,
        })
    }

    pub(crate) fn takes_link(&self, id: &LinkId) -> bool {
        lock(&self.links).find(now(), id).is_ok()
    }

    /// Asks on a link, which locks it to this device; a second ask ends it. Resolves to the link maker's number once
    /// it reveals it.
    pub(crate) async fn account_ask(&self, device: PublicKeys, op: AccountAsk) -> Result<Offered, Error> {
        client::check_name(&op.name)?;
        let (phase, expires_at) = {
            let state = lock(&self.state);
            let mut links = lock(&self.links);
            let link = links.find(now(), &op.link)?;
            if let Some(trusted) = state.trusted.get(&link.account) {
                if trusted.state.is_member(&device.id()) {
                    return Err(Error::conflict("this device is already in the link's account"));
                }
                if trusted.account.removal_of(&device.id()).is_some() {
                    return Err(state.refusal(&device.id()));
                }
            }
            let asking = Phase::Asked(Asking { device, name: op.name, proof: op.proof, commitment: op.commitment });
            let first = link.phase.send_if_modified(|phase| {
                let open = matches!(phase, Phase::Open);
                if open {
                    *phase = asking;
                }
                open
            });
            if !first {
                links.end(&op.link);
                return Err(Error::LinkEnded);
            }
            (link.phase.subscribe(), link.expires_at)
        };
        match until(phase, expires_at, |phase| matches!(phase, Phase::Offered(_) | Phase::Answered { .. })).await {
            Some(Phase::Offered(reveal)) => Ok(Offered { reveal }),
            Some(_) => Err(Error::Declined),
            None => Err(Error::LinkEnded),
        }
    }

    /// Passes the asking device's number and consent to the link maker, and waits for its answer.
    pub(crate) async fn account_reveal(&self, link: &LinkId, revealed: Revealed) -> Result<LetIn, Error> {
        let (phase, account, expires_at) = {
            let mut links = lock(&self.links);
            let found = links.find(now(), link)?;
            let passed = found.phase.send_if_modified(|phase| {
                let offered = matches!(phase, Phase::Offered(_));
                if offered {
                    *phase = Phase::Revealed(revealed);
                }
                offered
            });
            if !passed {
                return Err(Error::LinkEnded);
            }
            (found.phase.subscribe(), found.account, found.expires_at)
        };
        match until(phase, expires_at, |phase| matches!(phase, Phase::Answered { .. })).await {
            Some(Phase::Answered { admitted: true }) => {
                let state = lock(&self.state);
                let trusted = state.trusted.get(&account).ok_or(Error::Unpaired)?;
                Ok(LetIn { account: trusted.account.clone(), settings: trusted.settings.clone() })
            }
            Some(_) => Err(Error::Declined),
            None => Err(Error::LinkEnded),
        }
    }

    /// Lets the asking device in with the admission both devices signed, or declines it. Either way the link ends, and
    /// an admission the server refuses declines it.
    pub(crate) fn account_answer(&self, client: &Client, op: AccountAnswer) -> Result<Done, Error> {
        let mut state = lock(&self.state);
        let mut links = lock(&self.links);
        let link = links.find(now(), &op.link)?;
        if link.by != *client {
            return Err(Error::LinkEnded);
        }
        let account = link.account;
        self.check_member(&state, client, &account)?;
        let admitted = match op.admit {
            None => Ok(false),
            Some(signed) => self.admit(&mut state, account, &link.phase.borrow(), &signed).map(|()| true),
        };
        link.phase.send_replace(Phase::Answered { admitted: matches!(admitted, Ok(true)) });
        links.end(&op.link);
        drop(links);
        admitted?;
        self.evict(&mut state)?;
        Ok(Done {})
    }

    fn admit(&self, state: &mut State, account: AccountId, phase: &Phase, signed: &Signed) -> Result<(), Error> {
        let Phase::Revealed(revealed) = phase else {
            return Err(Error::conflict("the asking device has not revealed its number yet"));
        };
        let Change::Admit { device, consent, .. } = &signed.entry.change else {
            return Err(Error::invalid("the entry is no admission"));
        };
        if consent != &revealed.consent {
            return Err(Error::invalid("the entry does not let in the device that asked"));
        }
        let merged = state.trusted[&account].merged(std::slice::from_ref(signed))?;
        if !merged.state.is_member(&device.id()) {
            return Err(Error::invalid("the entry lets nobody in"));
        }
        self.keep(state, merged)
    }
}
