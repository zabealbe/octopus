//! An account: equal devices, their shared server list, held as one log of signed changes. Every holder keeps its own
//! copy and takes entries in the order they reach it, each only from a device in its copy when it arrives, so a
//! removal wins wherever it lands first.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::str::FromStr;

use aws_lc_rs::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};

use crate::device::{DeviceId, DeviceKey, PublicKeys, Signature};
use crate::remote::{EndpointId, RelayUrl};
use crate::schema::{Shape, arg_shape, spelled};

/// How many entries besides removals one device keeps in a log, so no device fills it for the others.
pub const DEVICE_ENTRIES: usize = 512;
/// How far past the merging peer's clock an entry may be timed; a later one is refused.
pub const MAX_CLOCK_AHEAD_MS: i64 = 24 * 60 * 60 * 1000;
/// A device's name is one line of at most this many characters, so it reads whole wherever a device is listed.
pub const NAME_CHARS: usize = 64;
/// The longest relay URL an entry lists a server at.
const RELAY_CHARS: usize = 256;
const ID_LABEL: &[u8] = b"octopus account";
const ENTRY_LABEL: &[u8] = b"octopus account entry";
const CONSENT_LABEL: &[u8] = b"octopus account consent";

/// 32 bytes spelled in hex: an account's id, an entry's id, or a link's id, proof or random number.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Digest(pub(crate) [u8; 32]);

pub type AccountId = Digest;

impl Digest {
    pub(crate) fn of(parts: &[&[u8]]) -> Self {
        let bytes = digest(&SHA256, &parts.concat());
        Self(bytes.as_ref().try_into().expect("a SHA-256 is 32 bytes"))
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// The first eight hex digits, which a person reads an account by.
    pub fn short(&self) -> String {
        hex::encode(&self.0[..4])
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for Digest {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let bytes = hex::decode(text).map_err(|error| format!("{text:?}: {error}"))?;
        Ok(Self(bytes.try_into().map_err(|_| format!("{text:?} is not 32 bytes of hex"))?))
    }
}

spelled!(Digest);
arg_shape!(Shape::Text => Digest, Account, Signed, Holds);
arg_shape!(Shape::Nullable { value: Box::new(Shape::Text), none: "decline the device" } => Option<Signed>);
arg_shape!(Shape::Nullable { value: Box::new(Shape::Text), none: "wait for a device to ask" } => Option<Digest>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    /// Lets a device in under its first name; `consent` is the device's own signature of `consent_claim`.
    Admit {
        device: PublicKeys,
        name: String,
        consent: Signature,
    },
    /// Puts a device out for good, the appending device included.
    Remove {
        device: DeviceId,
    },
    /// The appending device's name.
    Name {
        name: String,
    },
    /// Lists a server, or lists it anew; `host` is the device on whose machine it runs, or null.
    ListServer {
        server: DeviceId,
        endpoint: EndpointId,
        relay: RelayUrl,
        name: String,
        host: Option<DeviceId>,
    },
    ForgetServer {
        server: DeviceId,
    },
}

impl Change {
    /// Refuses a name that does not read whole in one line, and a relay URL longer than any relay's.
    fn check(&self) -> Result<(), String> {
        match self {
            Self::Admit { name, .. } | Self::Name { name } | Self::ListServer { name, .. } if !is_name(name) => {
                Err(format!("a name is 1 to {NAME_CHARS} characters with no control characters"))
            }
            Self::ListServer { relay, .. } if relay.as_str().len() > RELAY_CHARS => {
                Err(format!("a relay URL is at most {RELAY_CHARS} characters"))
            }
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub account: AccountId,
    /// When it was appended, in milliseconds since 1970.
    pub at: i64,
    pub change: Change,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signed {
    pub entry: Entry,
    pub by: DeviceId,
    pub signature: Signature,
}

impl Signed {
    /// What names the entry among others: its device and its content.
    pub fn id(&self) -> Digest {
        Digest::of(&[self.by.as_bytes(), &serde_json::to_vec(&self.entry).expect("an entry serializes")])
    }

    fn signs(&self, keys: &PublicKeys) -> bool {
        keys.verify(&entry_claim(&self.entry), &self.signature)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub creator: PublicKeys,
    /// Hex; empty for a device's first account.
    pub nonce: String,
    /// In the order this holder took them.
    pub entries: Vec<Signed>,
}

/// What one holder of an account holds, so another sends it only what it lacks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Holds {
    /// The log's entries, by id.
    pub entries: Vec<Digest>,
    /// The settings' values, by hash.
    pub sets: Vec<Digest>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub id: DeviceId,
    pub keys: PublicKeys,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: DeviceId,
    pub endpoint: EndpointId,
    pub relay: RelayUrl,
    pub name: String,
    /// The device whose machine runs it.
    pub host: Option<DeviceId>,
}

/// What a copy of an account's log comes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    /// The devices in: admitted and never removed.
    pub members: Vec<Member>,
    pub servers: Vec<Listed>,
    /// The servers whose newest entry forgets them, as they were last listed.
    pub forgotten: Vec<Listed>,
}

impl State {
    pub fn member(&self, id: &DeviceId) -> Option<&Member> {
        self.members.iter().find(|member| member.id == *id)
    }

    pub fn is_member(&self, id: &DeviceId) -> bool {
        self.member(id).is_some()
    }
}

/// `text` cut to what a name holds, for one no user typed here.
pub fn as_name(text: &str) -> String {
    text.chars().filter(|char| !char.is_control()).take(NAME_CHARS).collect()
}

pub fn is_name(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= NAME_CHARS && !name.chars().any(char::is_control)
}

/// A joining device's signature that it asks into `account` under `name`, which its admission carries.
pub fn consent(account: AccountId, key: &DeviceKey, name: &str) -> Signature {
    key.sign(&consent_claim(account, key.public(), name))
}

fn consent_claim(account: AccountId, device: &PublicKeys, name: &str) -> Vec<u8> {
    let keys = serde_json::to_vec(device).expect("keys serialize");
    [CONSENT_LABEL, &account.0, &keys, name.as_bytes()].concat()
}

fn entry_claim(entry: &Entry) -> Vec<u8> {
    [ENTRY_LABEL, &serde_json::to_vec(entry).expect("an entry serializes")].concat()
}

impl Account {
    /// A device's first account, whose id its key alone decides.
    pub fn first(creator: &PublicKeys) -> Self {
        Self { creator: creator.clone(), nonce: String::new(), entries: Vec::new() }
    }

    pub fn id(&self) -> AccountId {
        Digest::of(&[ID_LABEL, self.creator.id().as_bytes(), self.nonce.as_bytes()])
    }

    /// Every entry's id, which tells another holder what to leave out.
    pub fn ids(&self) -> Vec<Digest> {
        self.entries.iter().map(Signed::id).collect()
    }

    /// Appends `change` as `key`'s, timed later than every entry this copy holds, and returns it; a device that is
    /// not in this copy signs nothing.
    pub fn append(&mut self, key: &DeviceKey, change: Change) -> Result<Signed, String> {
        change.check()?;
        if !self.state().is_member(&key.id()) {
            return Err(format!("{} is not in account {}", key.id(), self.id().short()));
        }
        let latest = self.entries.iter().map(|signed| signed.entry.at + 1).max().unwrap_or(i64::MIN);
        let entry = Entry { account: self.id(), at: crate::now().max(latest), change };
        let signed = Signed { signature: key.sign(&entry_claim(&entry)), entry, by: key.id() };
        self.entries.push(signed.clone());
        Ok(signed)
    }

    /// The entries a holder of the ids `held` lacks, in the order this copy took them.
    pub fn since(&self, held: &[Digest]) -> Vec<Signed> {
        let held: HashSet<&Digest> = held.iter().collect();
        self.entries.iter().filter(|signed| !held.contains(&signed.id())).cloned().collect()
    }

    /// Takes `theirs` in order, each only from a device in this copy as it arrives, and returns how many it kept. A
    /// refused entry refuses them all and leaves this copy unchanged.
    pub fn merge(&mut self, theirs: &[Signed]) -> Result<usize, String> {
        let (id, latest) = (self.id(), crate::now() + MAX_CLOCK_AHEAD_MS);
        let mut roll = Roll::of(self);
        let mut taken = Vec::new();
        for signed in theirs {
            if roll.takes(id, latest, signed)? {
                roll.apply(signed);
                taken.push(signed.clone());
            }
        }
        if taken.is_empty() {
            return Ok(0);
        }
        let ids: HashSet<Digest> = taken.iter().map(Signed::id).collect();
        let merged = capped([self.entries.clone(), taken].concat());
        let kept = merged.iter().filter(|signed| ids.contains(&signed.id())).count();
        self.entries = merged;
        Ok(kept)
    }

    /// The account `other` holds, its entries taken as `merge` takes them.
    pub fn checked(other: &Account) -> Result<Self, String> {
        let mut account = Self { entries: Vec::new(), ..other.clone() };
        account.merge(&other.entries)?;
        Ok(account)
    }

    pub fn state(&self) -> State {
        let mut admitted: Vec<(PublicKeys, Option<String>)> = vec![(self.creator.clone(), None)];
        let mut removed = HashSet::new();
        let mut names: HashMap<DeviceId, (String, (i64, Digest))> = HashMap::new();
        let mut servers: HashMap<DeviceId, (Option<Listed>, (i64, Digest))> = HashMap::new();
        let mut last_listed: HashMap<DeviceId, (Listed, (i64, Digest))> = HashMap::new();
        for signed in &self.entries {
            let order = (signed.entry.at, signed.id());
            match &signed.entry.change {
                Change::Admit { device, name, .. } => admitted.push((device.clone(), Some(name.clone()))),
                Change::Remove { device } => {
                    removed.insert(*device);
                }
                Change::Name { name } => keep_newest(&mut names, signed.by, name.clone(), order),
                Change::ListServer { server, endpoint, relay, name, host } => {
                    let (id, endpoint, relay, name, host) = (*server, *endpoint, relay.clone(), name.clone(), *host);
                    let listed = Listed { id, endpoint, relay, name, host };
                    keep_newest(&mut last_listed, id, listed.clone(), order);
                    keep_newest(&mut servers, id, Some(listed), order);
                }
                Change::ForgetServer { server } => keep_newest(&mut servers, *server, None, order),
            }
        }
        let mut members: Vec<Member> = admitted
            .into_iter()
            .filter(|(keys, _)| !removed.contains(&keys.id()))
            .map(|(keys, admitted_as)| {
                let id = keys.id();
                let name = names.remove(&id).map(|(name, _)| name).or(admitted_as).unwrap_or_default();
                Member { id, keys, name }
            })
            .collect();
        members.sort_by(|a, b| (&a.name, a.id).cmp(&(&b.name, b.id)));
        let (mut listed, mut forgotten) = (Vec::new(), Vec::new());
        for (id, (newest, _)) in servers {
            match (newest, last_listed.remove(&id).map(|(server, _)| server)) {
                (Some(server), _) => listed.push(server),
                (None, Some(server)) => forgotten.push(server),
                (None, None) => {}
            }
        }
        listed.sort_by(|a, b| (&a.name, a.id).cmp(&(&b.name, b.id)));
        forgotten.sort_by_key(|server| server.id);
        State { members, servers: listed, forgotten }
    }

    /// Every admission this copy took, in order: what a device that missed some needs to check who signed an entry.
    pub fn admissions(&self) -> Vec<Signed> {
        let admits = self.entries.iter().filter(|signed| matches!(signed.entry.change, Change::Admit { .. }));
        admits.cloned().collect()
    }

    /// The entry this copy took that put `device` out.
    pub fn removal_of(&self, device: &DeviceId) -> Option<&Signed> {
        self.entries
            .iter()
            .find(|signed| matches!(signed.entry.change, Change::Remove { device: out } if out == *device))
    }

    /// Takes a removal of `device` that another peer took, once this copy would take it as it arrives after the
    /// `admissions` that peer took: signed by a device in this copy, or by one those admissions let in from devices in
    /// this copy.
    pub fn take_removal(&mut self, device: &DeviceId, admissions: &[Signed], removal: &Signed) -> Result<(), String> {
        let (id, latest) = (self.id(), crate::now() + MAX_CLOCK_AHEAD_MS);
        if removal.entry.account != id || removal.entry.change != (Change::Remove { device: *device }) {
            return Err(format!("entry {} is no removal of {device} from this account", removal.id().short()));
        }
        if self.removal_of(device).is_some() {
            return Ok(());
        }
        let mut vouched = self.clone();
        let admits = admissions.iter().filter(|signed| matches!(signed.entry.change, Change::Admit { .. }));
        vouched.merge(&admits.cloned().collect::<Vec<_>>())?;
        if !Roll::of(&vouched).takes(id, latest, removal)? {
            return Err(format!("entry {} is not signed by a device in this account", removal.id().short()));
        }
        self.entries.push(removal.clone());
        Ok(())
    }
}

/// Who a copy of the log holds as it stands: every device it admitted, by its keys, those it removed, and the entries
/// it took.
struct Roll {
    keys: HashMap<DeviceId, PublicKeys>,
    removed: HashSet<DeviceId>,
    held: HashSet<Digest>,
}

impl Roll {
    fn of(account: &Account) -> Self {
        let keys = HashMap::from([(account.creator.id(), account.creator.clone())]);
        let mut roll = Self { keys, removed: HashSet::new(), held: HashSet::new() };
        account.entries.iter().for_each(|signed| roll.apply(signed));
        roll
    }

    fn is_in(&self, device: &DeviceId) -> bool {
        self.keys.contains_key(device) && !self.removed.contains(device)
    }

    fn apply(&mut self, signed: &Signed) {
        self.held.insert(signed.id());
        match &signed.entry.change {
            Change::Admit { device, .. } => {
                self.keys.entry(device.id()).or_insert_with(|| device.clone());
            }
            Change::Remove { device } => {
                self.removed.insert(*device);
            }
            _ => {}
        }
    }

    /// Whether this copy takes `signed` as it arrives: an entry it holds or one whose device is not in adds nothing, as
    /// do an admission of a device already admitted or removed and a removal of a device never admitted; a malformed
    /// or forged one is refused.
    fn takes(&self, account: AccountId, latest: i64, signed: &Signed) -> Result<bool, String> {
        let id = signed.id();
        if self.held.contains(&id) {
            return Ok(false);
        }
        let refused = |why: &str| Err(format!("entry {} {why}", id.short()));
        let Entry { account: of, at, change } = &signed.entry;
        if *of != account {
            return refused("belongs to another account");
        }
        if *at > latest {
            return refused("is timed more than a day past this device's clock; check the clock");
        }
        if let Err(error) = change.check() {
            return refused(&format!("is malformed: {error}"));
        }
        let Some(keys) = self.keys.get(&signed.by) else { return Ok(false) };
        if !signed.signs(keys) {
            return refused(&format!("is not signed by {}", signed.by));
        }
        match change {
            Change::Admit { device, name, consent } => {
                if !device.verify(&consent_claim(account, device, name), consent) {
                    return refused("admits a device that did not ask to join");
                }
                if self.keys.contains_key(&device.id()) || self.removed.contains(&device.id()) {
                    return Ok(false);
                }
            }
            Change::Remove { device } if !self.keys.contains_key(device) => return Ok(false),
            _ => {}
        }
        Ok(self.is_in(&signed.by))
    }
}

/// `entries` with each device's entries besides removals cut to `DEVICE_ENTRIES`: its admissions first, earliest
/// first, then its newest other entries.
fn capped(entries: Vec<Signed>) -> Vec<Signed> {
    let mut by_device: HashMap<DeviceId, Vec<usize>> = HashMap::new();
    for (at, signed) in entries.iter().enumerate() {
        if !matches!(signed.entry.change, Change::Remove { .. }) {
            by_device.entry(signed.by).or_default().push(at);
        }
    }
    let mut dropped = HashSet::new();
    for mut placed in by_device.into_values().filter(|placed| placed.len() > DEVICE_ENTRIES) {
        let order: HashMap<usize, (bool, (i64, Digest))> = placed
            .iter()
            .map(|&at| {
                let signed = &entries[at];
                (at, (matches!(signed.entry.change, Change::Admit { .. }), (signed.entry.at, signed.id())))
            })
            .collect();
        placed.sort_by(|a, b| match (order[a], order[b]) {
            ((true, a), (true, b)) => a.cmp(&b),
            ((false, a), (false, b)) => b.cmp(&a),
            ((admit, _), _) if admit => Ordering::Less,
            _ => Ordering::Greater,
        });
        dropped.extend(placed.split_off(DEVICE_ENTRIES));
    }
    entries.into_iter().enumerate().filter(|(at, _)| !dropped.contains(at)).map(|(_, signed)| signed).collect()
}

fn keep_newest<V>(map: &mut HashMap<DeviceId, (V, (i64, Digest))>, key: DeviceId, value: V, order: (i64, Digest)) {
    if map.get(&key).is_none_or(|(_, known)| order > *known) {
        map.insert(key, (value, order));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relay() -> RelayUrl {
        "https://relay.example./".parse().expect("a relay URL")
    }

    fn devices<const N: usize>() -> [DeviceKey; N] {
        std::array::from_fn(|_| DeviceKey::generate())
    }

    fn append(account: &mut Account, by: &DeviceKey, change: Change) -> Signed {
        account.append(by, change).expect("append")
    }

    fn admit(account: &mut Account, by: &DeviceKey, device: &DeviceKey, name: &str) -> Signed {
        let consent = consent(account.id(), device, name);
        append(account, by, Change::Admit { device: device.public().clone(), name: name.into(), consent })
    }

    fn remove(account: &mut Account, by: &DeviceKey, device: &DeviceKey) -> Signed {
        append(account, by, Change::Remove { device: device.id() })
    }

    fn names(account: &Account) -> Vec<String> {
        account.state().members.into_iter().map(|member| member.name).collect()
    }

    fn named(laptop: &DeviceKey) -> Account {
        let mut account = Account::first(laptop.public());
        append(&mut account, laptop, Change::Name { name: "laptop".into() });
        account
    }

    #[test]
    fn every_admitted_device_lists_servers_for_all_and_the_newest_entry_for_a_server_stands() {
        let [laptop, phone, mac] = devices();
        let mut account = named(&laptop);
        admit(&mut account, &laptop, &phone, "phone");
        let (server, endpoint, host) = (mac.id(), mac.public().endpoint(), Some(laptop.id()));
        for name in ["mac", "desk"] {
            append(
                &mut account,
                &phone,
                Change::ListServer { server, endpoint, relay: relay(), name: name.into(), host },
            );
        }
        let state = account.state();
        assert_eq!(names(&account), ["laptop", "phone"]);
        assert_eq!((state.servers[0].name.as_str(), state.servers[0].host), ("desk", host));
        assert_eq!(Account::checked(&account).expect("a signed log checks"), account);
        append(&mut account, &laptop, Change::ForgetServer { server });
        let state = account.state();
        assert!(state.servers.is_empty());
        assert_eq!(state.forgotten.iter().map(|server| server.name.as_str()).collect::<Vec<_>>(), ["desk"]);
    }

    #[test]
    fn a_merge_ignores_a_stranger_and_refuses_what_no_honest_device_appends() {
        let [laptop, phone, stranger] = devices();
        let mut ours = named(&laptop);
        admit(&mut ours, &laptop, &phone, "phone");
        let mut theirs = Account::first(stranger.public());
        let foreign = append(&mut theirs, &stranger, Change::Name { name: "x".into() });
        let mut strangers = foreign.clone();
        strangers.entry.account = ours.id();
        strangers.signature = stranger.sign(&entry_claim(&strangers.entry));
        assert_eq!(ours.merge(&[strangers]), Ok(0), "a device this copy never admitted adds nothing");
        assert!(ours.merge(&[foreign]).expect_err("foreign").contains("another account"));
        let mut copy = ours.clone();
        let mut forged = append(&mut copy, &phone, Change::Name { name: "phone 2".into() });
        forged.by = laptop.id();
        assert!(ours.merge(&[forged]).expect_err("forged").contains("is not signed by"));
        let mut later = append(&mut copy, &phone, Change::Name { name: "later".into() });
        later.entry.at = i64::MAX;
        later.signature = phone.sign(&entry_claim(&later.entry));
        assert!(ours.merge(&[later]).expect_err("future").contains("check the clock"));
        let unasked = Change::Admit {
            device: stranger.public().clone(),
            name: "stranger".into(),
            consent: consent(ours.id(), &stranger, "someone else"),
        };
        let unasked = copy.clone().append(&laptop, unasked).expect("append");
        assert!(ours.merge(&[unasked]).expect_err("unasked").contains("did not ask"));
        assert!(copy.append(&phone, Change::Name { name: "x".repeat(65) }).is_err());
        assert_eq!(names(&ours), ["laptop", "phone"]);
    }

    #[test]
    fn devices_that_remove_each_other_lose_to_whichever_removal_reaches_a_peer_first() {
        let [laptop, phone, tablet] = devices();
        let mut account = named(&laptop);
        admit(&mut account, &laptop, &phone, "phone");
        admit(&mut account, &phone, &tablet, "tablet");
        let (mut on_laptop, mut on_phone) = (account.clone(), account.clone());
        let phone_out = remove(&mut on_laptop, &laptop, &phone);
        let laptop_out = remove(&mut on_phone, &phone, &laptop);
        let (mut one, mut two) = (account.clone(), account);
        one.merge(&[phone_out.clone(), laptop_out.clone()]).expect("merge");
        two.merge(&[laptop_out, phone_out]).expect("merge");
        assert_eq!(names(&one), ["laptop", "tablet"], "the phone let the tablet in, which stays");
        assert_eq!(names(&two), ["phone", "tablet"]);
        assert!(one.removal_of(&phone.id()).is_some() && one.removal_of(&laptop.id()).is_none());
    }

    #[test]
    fn a_removal_is_final_and_keeps_what_its_device_wrote_before_it_arrived() {
        let [laptop, phone, mac] = devices();
        let mut account = named(&laptop);
        admit(&mut account, &laptop, &phone, "phone");
        let mut on_phone = account.clone();
        let listed = Change::ListServer {
            server: mac.id(),
            endpoint: mac.public().endpoint(),
            relay: relay(),
            name: "mac".into(),
            host: None,
        };
        let early = append(&mut on_phone, &phone, listed);
        account.merge(&[early]).expect("merge");
        remove(&mut account, &laptop, &phone);
        let late = append(&mut on_phone, &phone, Change::Name { name: "late".into() });
        assert_eq!(account.merge(&[late]), Ok(0));
        assert_eq!(account.state().servers.len(), 1);
        let again = admit(&mut on_phone, &phone, &phone, "again");
        assert_eq!(account.merge(&[again]), Ok(0), "nothing lets a removed key in again");
        assert!(account.append(&phone, Change::Name { name: "out".into() }).is_err());
    }

    #[test]
    fn a_device_over_its_share_keeps_its_admissions_and_newest_entries_and_its_removals_always_fit() {
        let [laptop, phone, tablet] = devices();
        let mut account = named(&laptop);
        admit(&mut account, &laptop, &phone, "phone");
        admit(&mut account, &laptop, &tablet, "tablet");
        let mut flooded = account.clone();
        for at in 0..DEVICE_ENTRIES + 8 {
            append(&mut flooded, &phone, Change::Name { name: format!("junk {at}") });
        }
        remove(&mut flooded, &phone, &tablet);
        account.merge(&flooded.entries).expect("merge");
        let by_phone = account.entries.iter().filter(|signed| signed.by == phone.id());
        assert_eq!(by_phone.count(), DEVICE_ENTRIES + 1);
        assert_eq!(account.state().member(&phone.id()).expect("in").name, format!("junk {}", DEVICE_ENTRIES + 7));
        assert!(account.entries.iter().any(|signed| matches!(signed.entry.change, Change::Admit { .. })));
    }

    #[test]
    fn a_holder_sends_only_what_the_other_lacks_and_a_removed_device_checks_its_removal_by_a_stranger() {
        let [laptop, phone, tablet] = devices();
        let mut ours = named(&laptop);
        admit(&mut ours, &laptop, &phone, "phone");
        let mut theirs = ours.clone();
        append(&mut theirs, &phone, Change::Name { name: "iphone".into() });
        admit(&mut ours, &laptop, &tablet, "tablet");
        let out = remove(&mut ours, &tablet, &phone);
        assert_eq!(theirs.since(&ours.ids()).len(), 1);
        let mut on_phone = theirs.clone();
        let unknown = on_phone.take_removal(&phone.id(), &[], &out);
        assert!(unknown.expect_err("the phone never saw the tablet").contains("not signed"));
        let mut forged = out.clone();
        forged.by = phone.id();
        assert!(on_phone.take_removal(&phone.id(), &ours.admissions(), &forged).is_err());
        on_phone.take_removal(&phone.id(), &ours.admissions(), &out).expect("its removal");
        assert!(!on_phone.state().is_member(&phone.id()));
    }
}
