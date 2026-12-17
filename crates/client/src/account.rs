//! This device as it keeps itself: its key, its copy of the account it is in, that account's settings, and the servers
//! it told that the account stopped using them. Each change reloads the files and merges them first, so the app and a
//! CLI on one device never undo each other's entries.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, anyhow};
use nix::fcntl::{Flock, FlockArg};
use octopus_proto::account::{self, Account, AccountId, Change, Listed, Signed};
use octopus_proto::device::{DeviceId, DeviceKey};
use octopus_proto::lock;
use octopus_proto::settings::Settings;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::servers::{Config, create_parent, read_text};

const ACCOUNT_FILE: &str = "account-3.json";
const SETTINGS_FILE: &str = "settings-3.json";
/// The account files of the log that named the entries before each entry, which this log cannot read.
const STALE_FILES: [&str; 3] = ["account-2.json", "settings-2.json", "account-2.lock"];

/// Where this device's key is kept: a private file, or the phone's OS.
pub trait KeyStore: Send + Sync {
    fn load(&self) -> anyhow::Result<Option<Vec<u8>>>;
    fn keep(&self, seeds: &[u8]) -> anyhow::Result<()>;
}

/// The account this device is in, and the servers it told that the account forgot them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Kept {
    account: Account,
    severed: Vec<DeviceId>,
}

impl Kept {
    fn first(key: &DeviceKey) -> Self {
        Self { account: Account::first(key.public()), severed: Vec::new() }
    }

    /// Whether the account ever let `key` in: it is in, or it was removed.
    fn holds(&self, key: &DeviceKey) -> bool {
        self.account.state().is_member(&key.id()) || self.account.removal_of(&key.id()).is_some()
    }
}

#[derive(Clone)]
struct Held {
    key: Arc<DeviceKey>,
    kept: Kept,
    settings: Settings,
}

impl PartialEq for Held {
    fn eq(&self, other: &Self) -> bool {
        self.key.id() == other.key.id() && self.kept == other.kept && self.settings == other.settings
    }
}

impl Held {
    /// The settings of the account it is in, holding only the values of devices in it, and the servers it told kept
    /// only while the account still forgets them.
    fn settle(&mut self) {
        let id = self.kept.account.id();
        if self.settings.account != id {
            self.settings = Settings::new(id);
        }
        let state = self.kept.account.state();
        self.settings.retain_members(&state);
        self.kept.severed.retain(|server| state.forgotten.iter().any(|forgotten| forgotten.id == *server));
    }
}

/// This device's key, account and settings, each kept in a file of `config` when there is one.
pub struct Book {
    config: Option<Config>,
    keys: Option<Box<dyn KeyStore>>,
    held: Mutex<Held>,
    changed: watch::Sender<u64>,
}

impl Book {
    /// The device `keys` keeps, made on the first load, with the account kept in `config`: a first one for the key when
    /// the kept one never let it in.
    pub fn load(config: &Config, keys: Box<dyn KeyStore>) -> anyhow::Result<Self> {
        let _held = hold(Some(config.file(ACCOUNT_FILE)))?;
        for stale in STALE_FILES {
            remove_stale(&config.file(stale))?;
        }
        let key = match keys.load()? {
            Some(seeds) => DeviceKey::from_seeds(&seeds).map_err(|error| anyhow!("the kept device key: {error}"))?,
            None => {
                let key = DeviceKey::generate();
                keys.keep(key.seeds())?;
                key
            }
        };
        let book = Self { config: Some(config.clone()), keys: Some(keys), ..Self::memory(key) };
        let mut held = lock(&book.held);
        if let Some(kept) = read::<Kept>(&config.file(ACCOUNT_FILE))?.filter(|kept| kept.holds(&held.key)) {
            held.kept = kept;
            if let Some(settings) = read(&config.file(SETTINGS_FILE))? {
                held.settings = settings;
            }
        }
        held.settle();
        book.save(&held)?;
        drop(held);
        Ok(book)
    }

    /// A device kept in memory alone.
    pub fn memory(key: DeviceKey) -> Self {
        let kept = Kept::first(&key);
        let settings = Settings::new(kept.account.id());
        let held = Held { key: Arc::new(key), kept, settings };
        Self { config: None, keys: None, held: Mutex::new(held), changed: watch::Sender::new(0) }
    }

    fn file(&self, name: &str) -> Option<PathBuf> {
        self.config.as_ref().map(|config| config.file(name))
    }

    /// What this process holds, merged with what another process of this device saved since; ticks `changes` when the
    /// files held something new. A process that became a new device makes this one that device too.
    fn merged(&self) -> anyhow::Result<MutexGuard<'_, Held>> {
        let mut held = lock(&self.held);
        let Some(on_disk) = self.file(ACCOUNT_FILE).as_deref().map(read::<Kept>).transpose()?.flatten() else {
            return Ok(held);
        };
        let settings = self.file(SETTINGS_FILE).as_deref().map(read::<Settings>).transpose()?.flatten();
        let mut next = held.clone();
        if on_disk.account.id() == next.kept.account.id() {
            next.kept.account.merge(&on_disk.account.entries).map_err(|error| anyhow!(error))?;
            next.kept.severed.extend(on_disk.severed.iter().filter(|id| !held.kept.severed.contains(id)));
            next.settle();
            if let Some(settings) = settings.filter(|settings| settings.account == next.settings.account) {
                let state = next.kept.account.state();
                next.settings.merge(&settings, &state).map_err(|error| anyhow!(error))?;
            }
        } else if let Some(seeds) = self.keys.as_ref().map(|keys| keys.load()).transpose()?.flatten() {
            let key = DeviceKey::from_seeds(&seeds).map_err(|error| anyhow!("the kept device key: {error}"))?;
            if on_disk.holds(&key) {
                let settings = settings.unwrap_or_else(|| Settings::new(on_disk.account.id()));
                next = Held { key: Arc::new(key), kept: on_disk, settings };
                next.settle();
            }
        }
        if next != *held {
            *held = next;
            self.changed.send_modify(|version| *version += 1);
        }
        Ok(held)
    }

    /// As `merged`, keeping what this process holds when the files cannot be read.
    fn current(&self) -> MutexGuard<'_, Held> {
        self.merged().unwrap_or_else(|error| {
            eprintln!("octopus: read the account another process saved: {error:#}");
            lock(&self.held)
        })
    }

    pub fn key(&self) -> Arc<DeviceKey> {
        Arc::clone(&self.current().key)
    }

    pub fn account(&self) -> Account {
        self.current().kept.account.clone()
    }

    pub fn state(&self) -> account::State {
        self.current().kept.account.state()
    }

    pub fn settings(&self) -> Settings {
        self.current().settings.clone()
    }

    /// The servers the account forgot that this device has not told yet.
    pub fn unsevered(&self) -> Vec<Listed> {
        let held = self.current();
        let severed = &held.kept.severed;
        held.kept.account.state().forgotten.into_iter().filter(|server| !severed.contains(&server.id)).collect()
    }

    /// Ticks whenever the account takes an entry, its settings change, or this device becomes another.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn update<T>(&self, change: impl FnOnce(&mut Held) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let _held = self.hold()?;
        let mut held = self.merged()?;
        let mut next = held.clone();
        let changed = change(&mut next)?;
        next.settle();
        self.save(&next)?;
        if next != *held {
            *held = next;
            self.changed.send_modify(|version| *version += 1);
        }
        Ok(changed)
    }

    /// Appends `change` as this device's and returns the signed entry; a device that is not in signs nothing.
    pub fn append(&self, change: Change) -> anyhow::Result<Signed> {
        self.update(|held| held.kept.account.append(&held.key, change).map_err(|error| anyhow!(error)))
    }

    /// Applies `change` to the account's settings as this device's, and saves them.
    pub fn update_settings(
        &self,
        change: impl FnOnce(&mut Settings, &DeviceKey) -> Result<(), String>,
    ) -> anyhow::Result<()> {
        self.update(|held| change(&mut held.settings, &held.key).map_err(|error| anyhow!(error)))
    }

    /// Takes, in order, the entries and settings a server sent of the account `account`, when this device is in it.
    pub fn absorb(&self, account: AccountId, entries: &[Signed], settings: &Settings) -> anyhow::Result<()> {
        self.update(|held| {
            if account != held.kept.account.id() {
                return Ok(());
            }
            held.kept.account.merge(entries).map_err(|error| anyhow!(error))?;
            held.settle();
            if settings.account == account {
                let state = held.kept.account.state();
                held.settings.merge(settings, &state).map_err(|error| anyhow!(error))?;
            }
            Ok(())
        })
    }

    /// Takes the removal a server holds of this device from `account`, once it checks as signed by a device in this copy.
    pub fn take_removal(&self, account: AccountId, admissions: &[Signed], removal: &Signed) -> anyhow::Result<()> {
        self.update(|held| {
            if account != held.kept.account.id() {
                return Ok(());
            }
            let me = held.key.id();
            held.kept.account.take_removal(&me, admissions, removal).map_err(|error| anyhow!(error))
        })
    }

    /// Records that `server` no longer trusts the account.
    pub fn severed(&self, server: DeviceId) -> anyhow::Result<()> {
        self.update(|held| {
            held.kept.severed.push(server);
            Ok(())
        })
    }

    /// Makes this device `key`, in `account` with `settings`: the key is kept first, so a crash between the two leaves
    /// the new key with a first account of its own.
    pub fn switch(&self, key: DeviceKey, account: Account, settings: Settings) -> anyhow::Result<()> {
        if let Some(keys) = &self.keys {
            keys.keep(key.seeds()).context("keep the new device key")?;
        }
        self.update(|held| {
            *held = Held { key: Arc::new(key), kept: Kept { account, severed: Vec::new() }, settings };
            Ok(())
        })
    }

    fn hold(&self) -> anyhow::Result<Option<Flock<std::fs::File>>> {
        hold(self.file(ACCOUNT_FILE))
    }

    fn save(&self, held: &Held) -> anyhow::Result<()> {
        let Some(config) = &self.config else { return Ok(()) };
        write(&config.file(ACCOUNT_FILE), &held.kept)?;
        write(&config.file(SETTINGS_FILE), &held.settings)
    }
}

/// Holds the account file at `path`, when there is one, against every other process of this device until dropped. The
/// lock is `flock`, which std's `File::lock` does not implement on Android.
fn hold(path: Option<PathBuf>) -> anyhow::Result<Option<Flock<std::fs::File>>> {
    let Some(path) = path else { return Ok(None) };
    create_parent(&path)?;
    let held = path.with_extension("lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&held)
        .with_context(|| format!("open {}", held.display()))?;
    let locked = Flock::lock(file, FlockArg::LockExclusive)
        .map_err(|(_, error)| error)
        .with_context(|| format!("lock {}", held.display()))?;
    Ok(Some(locked))
}

fn remove_stale(path: &std::path::Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Writes `value` whole or not at all.
pub(crate) fn write(path: &std::path::Path, value: &impl Serialize) -> anyhow::Result<()> {
    replace(path, serde_json::to_string(value)?.as_bytes())
}

/// Replaces the file at `path` with `bytes` whole or not at all, readable by this OS user alone.
pub(crate) fn replace(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let staged = path.with_extension(format!("{}.new", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staged)
        .with_context(|| format!("open {}", staged.display()))?;
    file.write_all(bytes).with_context(|| format!("write {}", staged.display()))?;
    std::fs::rename(&staged, path).with_context(|| format!("replace {}", path.display()))
}

fn read<T: DeserializeOwned>(path: &std::path::Path) -> anyhow::Result<Option<T>> {
    let parsed = read_text(path)?.map(|text| serde_json::from_str(&text));
    parsed.transpose().with_context(|| format!("parse {}", path.display()))
}

/// The change that lists `server` again, under `name`.
pub fn relisting(server: &Listed, name: &str) -> Change {
    let (relay, name) = (server.relay.clone(), name.to_string());
    Change::ListServer { server: server.id, endpoint: server.endpoint, relay, name, host: server.host }
}
