//! The accounts a server trusts: each one's copy of the log and its settings, merged with what the devices in it send.
//! A merge that puts a device out, forgets this server or leaves an account empty takes effect at once.

use std::collections::HashMap;

use octopus_proto::account::{self, Account, AccountId, Holds, Signed};
use octopus_proto::device::DeviceId;
use octopus_proto::ops::{AccountSync, Done, Hosted, PairingTrust, Synced};
use octopus_proto::remote;
use octopus_proto::settings::{AgentFlags, Settings};
use octopus_proto::{Error, Event};

use crate::client::Client;
use crate::{Server, State, lock};

const OUT: &[u8] = b"this device is in no account this server trusts";
/// How much of a log, and of its settings, one reply carries.
const PART_BYTES: usize = 1 << 20;

/// The first of `items` that fit one reply, at least one, and whether any is left.
fn first_part<T: serde::Serialize>(mut items: Vec<T>) -> (Vec<T>, bool) {
    let ends = items.iter().scan(0, |end, item| {
        *end += serde_json::to_vec(item).expect("a signed item serializes").len();
        Some(*end)
    });
    let fitting = ends.take_while(|&end| end <= PART_BYTES).count().max(1);
    let more = items.len() > fitting;
    items.truncate(fitting);
    (items, more)
}

/// A trusted account's copy of the log, what it comes to, and its settings.
#[derive(Clone)]
pub(crate) struct Trusted {
    pub account: Account,
    pub state: account::State,
    pub settings: Settings,
}

pub(crate) fn load(accounts: Vec<(Account, Settings)>) -> HashMap<AccountId, Trusted> {
    accounts.into_iter().map(|(account, settings)| (account.id(), Trusted::new(account, settings))).collect()
}

impl State {
    pub(crate) fn is_member(&self, key: &DeviceId) -> bool {
        self.trusted.values().any(|trusted| trusted.state.is_member(key))
    }

    /// Why a device no trusted account holds is refused: the removal that put it out of an account that admitted it,
    /// the only kind a log takes, if one did.
    pub(crate) fn refusal(&self, device: &DeviceId) -> Error {
        let told = |(id, trusted): (&AccountId, &Trusted)| {
            let removal = Box::new(trusted.account.removal_of(device)?.clone());
            Some(Error::Removed { account: *id, admissions: trusted.account.admissions(), removal })
        };
        self.trusted.iter().find_map(told).unwrap_or(Error::Unpaired)
    }

    /// The flags `client`'s account keeps for `harness`: a paired device's own account, and the owner's for a client
    /// on this machine.
    pub(crate) fn agent_flags(&self, client: &Client, harness: &str) -> Result<Vec<String>, Error> {
        let account = match client {
            Client::Paired(key) => self.trusted.values().find(|trusted| trusted.state.is_member(key)),
            Client::Local(_) => self.store.owner()?.and_then(|id| self.trusted.get(&id)),
        };
        let flags = account.and_then(|trusted| trusted.settings.current().agent_flags.remove(harness));
        Ok(flags.as_ref().map(AgentFlags::args).unwrap_or_default())
    }
}

impl Trusted {
    fn new(account: Account, settings: Settings) -> Self {
        let state = account.state();
        Self { account, state, settings }
    }

    /// This copy merged with `entries`, keeping the settings of the devices still in. Nothing is kept until `keep`.
    pub(crate) fn merged(&self, entries: &[Signed]) -> Result<Self, Error> {
        let mut account = self.account.clone();
        if account.merge(entries).map_err(Error::invalid)? == 0 {
            return Ok(self.clone());
        }
        let mut merged = Self::new(account, self.settings.clone());
        merged.settings.retain_members(&merged.state);
        Ok(merged)
    }

    fn holds(&self) -> Holds {
        Holds { entries: self.account.ids(), sets: self.settings.hashes() }
    }

    /// Whether the account stopped using the server `id`: its newest entry for it forgets it.
    fn forgets(&self, id: &DeviceId) -> bool {
        self.state.forgotten.iter().any(|server| server.id == *id)
    }
}

impl Server {
    pub(crate) fn hosted(&self) -> Hosted {
        let (id, endpoint) = (self.device.id(), self.device.public().endpoint());
        Hosted { id, endpoint, relay: self.relay.clone(), name: self.name.clone() }
    }

    /// Trusts `account`; one the server trusts already only takes the entries it lacks.
    pub(crate) fn trust(&self, state: &mut State, account: &Account) -> Result<(), Error> {
        let trusted = match state.trusted.get(&account.id()) {
            Some(trusted) => trusted.merged(&account.entries)?,
            None => {
                let account = Account::checked(account).map_err(Error::invalid)?;
                let settings = Settings::new(account.id());
                Trusted::new(account, settings)
            }
        };
        self.keep(state, trusted)
    }

    /// Trusts the account of the client on this machine, which only the local socket sends.
    pub(crate) fn pairing_trust(&self, client: &Client, op: PairingTrust) -> Result<Done, Error> {
        if matches!(client, Client::Paired(_)) {
            return Err(Error::invalid("pairing.trust comes over the local socket alone"));
        }
        let mut state = lock(&self.state);
        self.trust(&mut state, &op.account)?;
        state.store.set_owner(&op.account.id())?;
        self.evict(&mut state)?;
        Ok(Done {})
    }

    /// Keeps the merged copy and settings in place of the trusted ones, telling every client when either changed.
    pub(crate) fn keep(&self, state: &mut State, merged: Trusted) -> Result<(), Error> {
        let id = merged.account.id();
        let unchanged = state
            .trusted
            .get(&id)
            .is_some_and(|trusted| trusted.account == merged.account && trusted.settings == merged.settings);
        if unchanged {
            return Ok(());
        }
        state.store.keep_account(&merged.account, &merged.settings)?;
        state.trusted.insert(id, merged);
        let rev = state.store.rev()?;
        self.publish(state, rev, Event::AccountUpdated { account: id });
        Ok(())
    }

    /// Stops trusting every account that forgot this server or has no device left in it, dropping its log and
    /// settings. Then every device no trusted account holds loses its name here and its connections, every lock it
    /// holds, and the invites and links it offered.
    pub(crate) fn evict(&self, state: &mut State) -> Result<(), Error> {
        let me = self.device.id();
        let lost: Vec<AccountId> = state
            .trusted
            .iter()
            .filter(|(_, trusted)| trusted.state.members.is_empty() || trusted.forgets(&me))
            .map(|(id, _)| *id)
            .collect();
        for id in &lost {
            state.trusted.remove(id);
            state.store.forget_account(id)?;
        }
        let named: Vec<DeviceId> = state.store.devices()?.into_keys().filter(|key| !state.is_member(key)).collect();
        state.store.forget_devices(&named)?;
        lock(&self.offers).keep_members(|key| state.is_member(key));
        lock(&self.links).keep_held(|account, by| {
            state.trusted.get(account).is_some_and(|trusted| by.is_none_or(|by| trusted.state.is_member(by)))
        });
        let out: Vec<DeviceId> = lock(&self.connections).keys().filter(|key| !state.is_member(key)).copied().collect();
        for key in &out {
            for connection in lock(&self.connections).remove(key).into_iter().flatten() {
                connection.close(remote::UNPAIRED, OUT);
            }
        }
        let holding: Vec<Client> = state
            .every_terminal()
            .filter_map(|(_, terminal)| terminal.holder())
            .filter(|holder| matches!(holder, Client::Paired(key) if !state.is_member(key)))
            .collect();
        for holder in &holding {
            self.touch_terminals(state, |terminal| terminal.free(holder))?;
        }
        Ok(())
    }

    /// A paired device acts only on a trusted account that holds it in this server's copy.
    pub(crate) fn check_member(&self, state: &State, client: &Client, account: &AccountId) -> Result<(), Error> {
        let trusted = state.trusted.get(account).ok_or(Error::Unpaired)?;
        match client {
            Client::Local(_) => Ok(()),
            Client::Paired(id) if trusted.state.is_member(id) => Ok(()),
            Client::Paired(_) => Err(Error::Unpaired),
        }
    }

    /// Trades what the device and the server each lack, writing only into a trusted account that holds the device. A
    /// merge that forgets this server is confirmed, then the account loses its trust.
    pub(crate) fn account_sync(&self, client: &Client, op: AccountSync) -> Result<Synced, Error> {
        let mut state = lock(&self.state);
        self.check_member(&state, client, &op.account)?;
        let mut merged = state.trusted[&op.account].merged(&op.entries)?;
        merged.settings.merge(&op.settings, &merged.state).map_err(Error::invalid)?;
        let (entries, more_entries) = first_part(merged.account.since(&op.holds.entries));
        let mut settings = merged.settings.since(&op.holds.sets);
        let (sets, more_sets) = first_part(settings.sets);
        settings.sets = sets;
        let synced = Synced { holds: merged.holds(), entries, settings, more: more_entries || more_sets };
        self.keep(&mut state, merged)?;
        self.evict(&mut state)?;
        Ok(synced)
    }
}
