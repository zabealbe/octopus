//! Who may connect: the one-time codes a server offers, and the accounts trusted by proving one. A code pairs the first
//! account that proves it, then is spent.

use std::collections::HashMap;

use octopus_proto::Error;
use octopus_proto::account::Account;
use octopus_proto::device::DeviceId;
use octopus_proto::ops::{Accounts, Done, Offer, Paired, PairedAccount, PairedClient, PairingIntroduce};
use octopus_proto::pairing::{Invite, Reach, Secret};
use octopus_proto::remote::Connection;

use crate::client::{self, Client};
use crate::{Server, State, lock, now};

/// How long a pairing code or a link is good for.
pub(crate) const OFFER_LIFETIME_MS: i64 = 10 * 60 * 1000;

struct Offered {
    code: Secret,
    expires_at: i64,
    /// The paired device that offered it; none for a client on this machine.
    by: Option<DeviceId>,
}

/// Kept in memory only: a server restart spends every code.
#[derive(Default)]
pub(crate) struct Offers(Vec<Offered>);

impl Offers {
    /// A fresh code and when it stops pairing.
    fn offer(&mut self, now: i64, by: Option<DeviceId>) -> (Secret, i64) {
        self.forget_expired(now);
        let (code, expires_at) = (Secret::random(), now + OFFER_LIFETIME_MS);
        self.0.push(Offered { code, expires_at, by });
        (code, expires_at)
    }

    fn offering(&mut self, now: i64) -> bool {
        self.forget_expired(now);
        !self.0.is_empty()
    }

    fn holds(&mut self, now: i64, code: &Secret) -> bool {
        self.forget_expired(now);
        self.0.iter().any(|offered| offered.code == *code)
    }

    /// Spends an unexpired code, telling whether it was on offer.
    fn redeem(&mut self, now: i64, code: &Secret) -> bool {
        let held = self.holds(now, code);
        self.0.retain(|offered| offered.code != *code);
        held
    }

    /// Drops the codes of every paired device `is_member` no longer holds.
    pub(crate) fn keep_members(&mut self, is_member: impl Fn(&DeviceId) -> bool) {
        self.0.retain(|offered| offered.by.as_ref().is_none_or(&is_member));
    }

    fn forget_expired(&mut self, now: i64) {
        self.0.retain(|offered| offered.expires_at > now);
    }
}

impl State {
    /// Each device a trusted account holds, under the name it gave here, else the one its account gives it, beside when
    /// one of its connections last opened or closed.
    fn devices(&self) -> Result<HashMap<DeviceId, (String, Option<i64>)>, Error> {
        let mut recorded = self.store.devices()?;
        let members = self.trusted.values().flat_map(|trusted| &trusted.state.members);
        Ok(members
            .map(|member| (member.id, recorded.remove(&member.id).unwrap_or_else(|| (member.name.clone(), None))))
            .collect())
    }

    /// A name another device goes by here stays its until that device is removed, its account stops using this
    /// server, or it is renamed.
    fn refuse_claim(&self, name: &str, device: &DeviceId) -> Result<(), Error> {
        if self.devices()?.into_iter().any(|(id, (named, _))| named == name && id != *device) {
            return Err(Error::conflict(format!(
                "the client name {name} belongs to another device; rename this device, or remove the other one from \
                 its account"
            )));
        }
        Ok(())
    }
}

impl Server {
    pub(crate) fn offer(&self, client: &Client) -> Offer {
        let by = match client {
            Client::Local(_) => None,
            Client::Paired(id) => Some(*id),
        };
        let (code, expires_at) = lock(&self.offers).offer(now(), by);
        Offer { invite: Invite { code, reach: Reach::of(self.device.public(), self.relay.clone()) }, expires_at }
    }

    /// Whether a code or a link is on offer, the one time an unpaired device gets past the handshake.
    pub(crate) fn offering(&self) -> bool {
        let offering = lock(&self.offers).offering(now());
        offering || lock(&self.links).live(now())
    }

    /// Keeps `connection` among the open connections of `key` while a trusted account holds the key, so a removal or
    /// a forget closes them.
    pub(crate) fn track(&self, key: DeviceId, connection: &Connection) -> bool {
        let state = lock(&self.state);
        let member = state.is_member(&key);
        if member {
            lock(&self.connections).entry(key).or_default().push(connection.clone());
        }
        member
    }

    pub(crate) fn untrack(&self, key: &DeviceId, connection: &Connection) {
        let mut connections = lock(&self.connections);
        if let Some(open) = connections.get_mut(key) {
            open.retain(|each| each.stable_id() != connection.stable_id());
            if open.is_empty() {
                connections.remove(key);
            }
        }
    }

    /// A member device goes by the name its `session.hello` gives; a device no trusted account holds says hello to
    /// nobody.
    pub(crate) fn hello_paired(&self, key: DeviceId, name: &str) -> Result<Client, Error> {
        let mut state = lock(&self.state);
        if !state.is_member(&key) {
            return Err(Error::Unpaired);
        }
        self.name_device(&mut state, &key, name)?;
        Ok(Client::Paired(key))
    }

    /// Records the device's name, republishing the tasks whose lock it holds, as their label, when the name changed.
    fn name_device(&self, state: &mut State, key: &DeviceId, name: &str) -> Result<(), Error> {
        let named = state.store.device_name(key)?;
        if named.as_deref() != Some(name) {
            client::check_name(name)?;
            state.refuse_claim(name, key)?;
            state.store.name_device(name, key)?;
            if named.is_some() {
                let holder = Client::Paired(*key);
                self.touch_terminals(state, |terminal| terminal.holds(&holder))?;
            }
        }
        Ok(())
    }

    /// Whether `code` is on offer, checked before anything else the device sends is read.
    pub(crate) fn takes_code(&self, code: &Secret) -> Result<Paired, Error> {
        let held = lock(&self.offers).holds(now(), code);
        held.then(|| Paired { server: self.name.clone() }).ok_or(Error::CodeRefused)
    }

    /// Spends `code` and trusts the device's account, once its log holds the device and lists this server and no
    /// trusted account removed the device.
    pub(crate) fn introduce(&self, device: &DeviceId, code: &Secret, op: PairingIntroduce) -> Result<Done, Error> {
        client::check_name(&op.client)?;
        let mut state = lock(&self.state);
        if let removed @ Error::Removed { .. } = state.refusal(device) {
            return Err(removed);
        }
        state.refuse_claim(&op.client, device)?;
        let account = Account::checked(&op.account).map_err(Error::invalid)?;
        let introduced = account.state();
        if !introduced.is_member(device) {
            return Err(Error::invalid("pairing.introduce carries an account the pairing device is in"));
        }
        if !introduced.servers.iter().any(|listed| listed.id == self.device.id()) {
            return Err(Error::invalid("pairing.introduce carries an account that lists this server"));
        }
        if !lock(&self.offers).redeem(now(), code) {
            return Err(Error::CodeRefused);
        }
        self.trust(&mut state, &account)?;
        self.name_device(&mut state, device, &op.client)?;
        self.evict(&mut state)?;
        Ok(Done {})
    }

    pub(crate) fn pairing_list(&self) -> Result<Accounts, Error> {
        let state = lock(&self.state);
        let named = state.devices()?;
        let connected = lock(&self.clients);
        let mut accounts: Vec<PairedAccount> = state
            .trusted
            .iter()
            .map(|(id, trusted)| PairedAccount {
                account: *id,
                devices: trusted
                    .state
                    .members
                    .iter()
                    .map(|member| {
                        let (name, seen_at) = named[&member.id].clone();
                        let connected = connected.contains_key(&Client::Paired(member.id));
                        let hosts = trusted
                            .state
                            .servers
                            .iter()
                            .any(|listed| listed.id == self.device.id() && listed.host == Some(member.id));
                        PairedClient { name, id: member.id, hosts, connected, seen_at }
                    })
                    .collect(),
            })
            .collect();
        accounts.sort_by_key(|paired| paired.account);
        Ok(Accounts { accounts })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_pairs_once_until_ten_minutes_after_its_offer() {
        let mut offers = Offers::default();
        let ((early, early_end), (late, late_end)) = (offers.offer(0, None), offers.offer(0, None));
        assert_eq!(early_end, 10 * 60 * 1000);
        assert!(offers.holds(early_end - 1, &early));
        assert!(offers.redeem(early_end - 1, &early));
        assert!(!offers.redeem(early_end - 1, &early), "a spent code pairs nobody else");
        assert!(!offers.holds(late_end, &late) && !offers.offering(late_end));
    }
}
