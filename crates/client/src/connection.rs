//! One connection from this client to one server, over the local socket or iroh with the same protocol on both.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use octopus_proto::account::{Account, AccountId, Change, Holds, Signed, as_name};
use octopus_proto::device::{DeviceId, DeviceKey};
use octopus_proto::ops::{AccountSync, Hosted, PairingTrust, SessionHello, SessionPing, Welcome};
use octopus_proto::pairing::Reach;
use octopus_proto::remote::{self, Connection as RemoteConnection, Dialer};
use octopus_proto::settings::Settings;
use octopus_proto::types::{LockHolder, ReadDir, Stream, TaskId};
use octopus_proto::{
    Error, FRAME_BYTES, FileSize, Op, Outcome, Push, Request, ServerFrame, StreamHeader, line, local, lock,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, WriteHalf};
use tokio::sync::{broadcast, oneshot, watch};

use crate::Task;
use crate::account::Book;
use crate::servers::Address;

/// How long a server has from the dial to the end of the account sync.
const CONNECT_PATIENCE: Duration = Duration::from_secs(60);
const PUSH_BACKLOG: usize = 4096;
const HEARTBEAT: Duration = Duration::from_secs(2);
/// A server that has sent nothing for that long after a ping is treated as gone, so the client reconnects.
const HEARTBEAT_PATIENCE: Duration = Duration::from_secs(5);

/// This client as servers know it: its name, its key and account, the servers on this machine it registered each
/// account with, and the iroh endpoint new dials go out from, bound on the first dial after each `forget_dialer`.
pub struct Identity {
    name: Mutex<String>,
    pub account: Book,
    hosted: Mutex<HashSet<(DeviceId, AccountId)>>,
    dialer: tokio::sync::Mutex<Option<Dialer>>,
}

impl Identity {
    /// Names this device in its account under `name`, cut to what a name holds, when the account names it otherwise.
    pub fn new(name: String, account: Book) -> anyhow::Result<Self> {
        let me = Self {
            name: Mutex::new(String::new()),
            account,
            hosted: Mutex::default(),
            dialer: tokio::sync::Mutex::default(),
        };
        me.rename(as_name(&name))?;
        Ok(me)
    }

    /// The key this device proves itself with, which changes when it leaves, starts over or joins.
    pub fn key(&self) -> Arc<DeviceKey> {
        self.account.key()
    }

    pub fn name(&self) -> String {
        lock(&self.name).clone()
    }

    /// Names this client on every connection and pairing it opens from now on, and in its account.
    pub fn rename(&self, name: String) -> anyhow::Result<()> {
        let state = self.account.state();
        if state.member(&self.key().id()).is_some_and(|member| member.name != name) {
            self.account.append(Change::Name { name: name.clone() })?;
        }
        *lock(&self.name) = name;
        Ok(())
    }

    /// Becomes `key` in `account`, under this client's name.
    pub fn become_device(&self, key: DeviceKey, account: Account, settings: Settings) -> anyhow::Result<()> {
        self.account.switch(key, account, settings)?;
        self.rename(self.name())
    }

    /// Whether this device's account still holds it.
    pub fn in_account(&self) -> bool {
        self.account.state().is_member(&self.key().id())
    }

    /// Lists the server on this machine in the account, as this device's, unless it is listed so already, and registers
    /// the account with it, once per server and account while this client runs; a name another device gave it stays.
    async fn host(&self, control: &Control, server: &Hosted) -> anyhow::Result<()> {
        let registered = (server.id, self.account.account().id());
        if !self.in_account() || lock(&self.hosted).contains(&registered) {
            return Ok(());
        }
        let Hosted { id, endpoint, relay, name } = server.clone();
        let host = Some(self.key().id());
        let listed = self.account.state().servers.into_iter().find(|listed| listed.id == id);
        let current = listed
            .as_ref()
            .is_some_and(|listed| (listed.endpoint, listed.host) == (endpoint, host) && listed.relay == relay);
        if !current {
            let name = listed.map_or_else(|| as_name(&name), |listed| listed.name);
            self.account.append(Change::ListServer { server: id, endpoint, relay, name, host })?;
        }
        control.call(&PairingTrust { account: self.account.account() }).await?;
        lock(&self.hosted).insert(registered);
        Ok(())
    }

    /// Whether this client holds the lock `holder` holds on the server at `address`: a server it is paired with
    /// knows it by its key, and the server on its local socket by its name.
    pub fn holds(&self, holder: &LockHolder, address: &Address) -> bool {
        match (&holder.device, address) {
            (Some(device), _) => *device == self.key().id(),
            (None, Address::Local { .. }) => holder.name == self.name(),
            (None, Address::Remote { .. }) => false,
        }
    }

    pub async fn dialer(&self) -> std::io::Result<Dialer> {
        let mut dialer = self.dialer.lock().await;
        if let Some(bound) = &*dialer {
            return Ok(bound.clone());
        }
        let bound = Dialer::bind().await?;
        *dialer = Some(bound.clone());
        Ok(bound)
    }

    pub async fn forget_dialer(&self) {
        *self.dialer.lock().await = None;
    }
}

pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}

/// One data stream: reads carry its bytes, writes are its input.
pub type DataStream = Box<dyn Duplex>;

#[derive(Debug, thiserror::Error)]
pub enum CallError {
    #[error("{0}")]
    Server(Error),
    #[error(transparent)]
    Transport(#[from] anyhow::Error),
}

/// Where each stream is opened: a fresh local socket connection, or a fresh stream of the one iroh connection.
/// Either way each stream flows on its own, so a large file transfer never blocks a terminal's bytes. A remote link
/// holds its endpoint, whose last drop ends every connection dialled from it.
enum Link {
    Local(PathBuf),
    Remote { connection: RemoteConnection, _dialer: Dialer },
    Demo(crate::demo::Line),
}

impl Link {
    /// Opens a stream, which lets the link's other streams send first when it is `bulk`.
    async fn open(&self, bulk: bool) -> std::io::Result<DataStream> {
        match self {
            Self::Local(socket) => Ok(Box::new(local::connect(socket).await?)),
            Self::Remote { connection, .. } => {
                let (send, receive) = connection.open_bi().await?;
                if bulk {
                    remote::send_last(&send);
                }
                Ok(Box::new(tokio::io::join(receive, send)))
            }
            Self::Demo(line) => Ok(line.open()),
        }
    }

    /// Counts what the server has sent on every stream, where a ping's answer may wait behind it.
    fn heard(&self) -> Heard {
        match self {
            Self::Remote { connection, .. } => {
                let connection = connection.clone();
                Box::new(move || connection.stats().frame_rx.stream)
            }
            Self::Local(_) | Self::Demo(_) => Box::new(|| 0),
        }
    }

    /// Whether the server closed the link because this device is in no account it trusts.
    fn closed_unpaired(&self) -> bool {
        matches!(self, Self::Remote { connection, .. } if remote::closed_unpaired(connection))
    }
}

type Heard = Box<dyn Fn() -> u64 + Send + Sync>;

/// A connection that said hello, beside the server's answer.
struct Greeted {
    link: Link,
    client: String,
    control: Arc<Control>,
    pushes: broadcast::Sender<Push>,
    reader: Task,
    welcomed: Result<Welcome, CallError>,
}

struct Control {
    write: tokio::sync::Mutex<WriteHalf<DataStream>>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Outcome>>>,
    next_id: AtomicU64,
    /// Why the connection closed, once it has.
    closed: watch::Sender<Option<String>>,
    rtt: Mutex<Option<Duration>>,
    heard: Heard,
}

impl Control {
    /// The first reason sticks.
    fn close(&self, reason: impl Into<String>) {
        self.closed.send_if_modified(|closed| closed.is_none() && closed.replace(reason.into()).is_none());
        lock(&self.pending).clear();
    }

    /// Records the round trip of a ping once the server answers it, and closes the connection once the server has sent
    /// nothing for `patience`; resolves to whether it answered.
    async fn ping(&self, patience: Duration) -> bool {
        let sent = Instant::now();
        let mut answer = std::pin::pin!(self.call(&SessionPing {}));
        let mut heard = (self.heard)();
        let problem = loop {
            match tokio::time::timeout(patience, &mut answer).await {
                Ok(Ok(_)) => {
                    *lock(&self.rtt) = Some(sent.elapsed());
                    return true;
                }
                Ok(Err(error)) => break format!("a ping failed: {error:#}"),
                Err(_) if (self.heard)() == heard => break format!("no ping answer within {patience:?}"),
                Err(_) => heard = (self.heard)(),
            }
        };
        self.close(problem);
        false
    }

    async fn call<O: Op>(&self, op: &O) -> Result<O::Ok, CallError> {
        let args = serde_json::to_value(op).context("encode args")?;
        match self.call_raw(O::NAME, args).await? {
            Outcome::Ok(value) => Ok(serde_json::from_value(value).context("decode result")?),
            Outcome::Err(error) => Err(CallError::Server(error)),
        }
    }

    async fn call_raw(&self, op: &str, args: Value) -> anyhow::Result<Outcome> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (waiter, outcome) = oneshot::channel();
        lock(&self.pending).insert(id, waiter);
        if let Some(reason) = self.closed.borrow().as_ref() {
            lock(&self.pending).remove(&id);
            return Err(anyhow!("the connection closed: {reason}"));
        }
        let request = line(&Request { id, op: op.to_string(), args });
        self.write.lock().await.write_all(request.as_bytes()).await.context("send request")?;
        outcome.await.map_err(|_| {
            let reason = self.closed.borrow().clone().expect("close records its reason before dropping the waiters");
            anyhow!("the connection closed before the response: {reason}")
        })
    }
}

/// Trades what this device and the server each lack of the account, while the device is in it. The server on this
/// machine lets this client in unpaired, so one that does not trust the account has nothing to trade.
async fn sync(control: &Control, me: &Identity, local: bool) -> anyhow::Result<()> {
    if !me.in_account() {
        return Ok(());
    }
    match trade(control, me).await {
        Err(CallError::Server(Error::Unpaired)) if local => Ok(()),
        done => Ok(done?),
    }
}

/// Sends the server what it lacks of the account and its settings, then takes, in the order the server sends them,
/// the parts it holds beyond them. Sending comes first, so nothing a server holds keeps a removal from reaching it.
async fn trade(control: &Control, me: &Identity) -> Result<(), CallError> {
    let (account, settings) = (me.account.account(), me.account.settings());
    let id = account.id();
    let ask = async |holds: Holds| {
        control.call(&AccountSync { account: id, holds, entries: Vec::new(), settings: Settings::new(id) }).await
    };
    let holds = Holds { entries: account.ids(), sets: settings.hashes() };
    let mut synced = ask(holds.clone()).await?;
    let (lacked, unset) = (account.since(&synced.holds.entries), settings.since(&synced.holds.sets));
    if !lacked.is_empty() || !unset.sets.is_empty() {
        control.call(&AccountSync { account: id, holds, entries: lacked, settings: unset }).await?;
    }
    // What this device leaves out of its copy, the server would send again, so each part it sent counts as held.
    let (mut heard, mut heard_sets) = (HashSet::new(), HashSet::new());
    loop {
        me.account.absorb(id, &synced.entries, &synced.settings)?;
        let before = (heard.len(), heard_sets.len());
        heard.extend(synced.entries.iter().map(Signed::id));
        heard_sets.extend(synced.settings.hashes());
        if !synced.more || before == (heard.len(), heard_sets.len()) {
            return Ok(());
        }
        let entries = me.account.account().ids().into_iter().chain(heard.iter().copied()).collect();
        let sets = me.account.settings().hashes().into_iter().chain(heard_sets.iter().copied()).collect();
        synced = ask(Holds { entries, sets }).await?;
    }
}

/// Data streams already open outlive it while its endpoint stays `Identity`'s or another connection's.
pub struct Connection {
    link: Link,
    client: String,
    local: bool,
    server: Hosted,
    control: Arc<Control>,
    pushes: broadcast::Sender<Push>,
    _reader: Task,
    _heartbeat: Task,
}

/// A connected server, beside the name this client reaches it by.
pub type Reached = (String, Arc<Connection>);

/// Pings until the server stops answering, recording each round trip.
async fn heartbeat(control: Weak<Control>) {
    let mut ticks = tokio::time::interval(HEARTBEAT);
    loop {
        ticks.tick().await;
        let Some(control) = control.upgrade() else { return };
        if !control.ping(HEARTBEAT_PATIENCE).await {
            return;
        }
    }
}

async fn read_frames(read: impl AsyncRead + Unpin, control: Weak<Control>, pushes: broadcast::Sender<Push>) {
    let mut lines = BufReader::new(read);
    let mut frame = String::new();
    let reason = loop {
        frame.clear();
        match (&mut lines).take(FRAME_BYTES).read_line(&mut frame).await {
            Ok(_) if frame.ends_with('\n') => {}
            Ok(read) if read as u64 == FRAME_BYTES => {
                break format!("the server sent over {FRAME_BYTES} bytes at once");
            }
            Ok(_) => break "the server closed the connection".to_string(),
            Err(error) => break format!("reading from the server failed: {:#}", anyhow::Error::from(error)),
        }
        let Some(control) = control.upgrade() else { return };
        match serde_json::from_str::<ServerFrame>(&frame) {
            Ok(ServerFrame::Response(response)) => {
                if let Some(waiter) = lock(&control.pending).remove(&response.id) {
                    let _caller_gone = waiter.send(response.outcome);
                }
            }
            Ok(ServerFrame::Push(push)) => {
                let _no_subscribers = pushes.send(push);
            }
            Err(error) => break format!("the server sent an unreadable frame: {error}"),
        }
    };
    if let Some(control) = control.upgrade() {
        control.close(reason);
    }
}

impl Connection {
    /// Opens the control stream, says hello and trades accounts, within `CONNECT_PATIENCE`. Over iroh, only the holder
    /// of the key `address` pins answers.
    pub async fn connect(address: &Address, me: &Identity) -> anyhow::Result<Self> {
        tokio::time::timeout(CONNECT_PATIENCE, Self::open_to(address, me))
            .await
            .map_err(|_| anyhow!("{address} did not finish connecting within {CONNECT_PATIENCE:?}"))?
    }

    /// Dials `address` and says hello, taking the removal a server answers with when it put this device out.
    async fn greet(address: &Address, me: &Identity) -> anyhow::Result<Greeted> {
        let link = match address {
            Address::Local { socket } => Link::Local(socket.clone()),
            Address::Remote { id, relay, .. } if let Some(computer) = crate::demo::reaches(id, relay) => {
                Link::Demo(crate::demo::Line::dial(computer, me))
            }
            Address::Remote { id, endpoint, relay } => {
                let dialer = me.dialer().await?;
                let reach = Reach { server: *id, endpoint: *endpoint, relay: relay.clone() };
                let connection = dialer.connect(&me.key(), &reach).await?;
                Link::Remote { connection, _dialer: dialer }
            }
        };
        let stream = link.open(false).await.with_context(|| format!("connect {address}"))?;
        let (read, write) = tokio::io::split(stream);
        let (closed, _) = watch::channel(None);
        let control = Arc::new(Control {
            write: tokio::sync::Mutex::new(write),
            pending: Mutex::default(),
            next_id: AtomicU64::new(1),
            closed,
            rtt: Mutex::default(),
            heard: link.heard(),
        });
        let (pushes, _) = broadcast::channel(PUSH_BACKLOG);
        let reader = Task(tokio::spawn(read_frames(read, Arc::downgrade(&control), pushes.clone())));
        let client = me.name();
        let welcomed = control.call(&SessionHello { client: client.clone() }).await;
        if let Err(CallError::Server(Error::Removed { account, admissions, removal })) = &welcomed {
            me.account.take_removal(*account, admissions, removal)?;
        }
        Ok(Greeted { link, client, control, pushes, reader, welcomed })
    }

    async fn open_to(address: &Address, me: &Identity) -> anyhow::Result<Self> {
        let Greeted { link, client, control, pushes, reader, welcomed } = Self::greet(address, me).await?;
        let welcome = welcomed.map_err(|error| anyhow!("{address}: {error:#}"))?;
        let local = matches!(address, Address::Local { .. });
        let server = welcome.server;
        if let Address::Remote { id, .. } = address
            && *id != server.id
        {
            bail!("{address} calls itself {}", server.id);
        }
        let registered = async {
            if local {
                me.host(&control, &server).await?;
            }
            sync(&control, me, local).await
        };
        registered.await.map_err(|error| anyhow!("{address}: {error:#}"))?;
        let heartbeat = Task(tokio::spawn(heartbeat(Arc::downgrade(&control))));
        Ok(Self { link, client, local, server, control, pushes, _reader: reader, _heartbeat: heartbeat })
    }

    /// Tells the server at `address` what the account holds, resolving once the server no longer trusts the account:
    /// it took the account's `forget server` for it, it answers unpaired, or it put this device out. A server that has
    /// not finished within `CONNECT_PATIENCE` is told another time.
    pub async fn sever(address: &Address, me: &Identity) -> anyhow::Result<()> {
        let severing = async {
            let Greeted { link, control, reader: _reader, welcomed, .. } = Self::greet(address, me).await?;
            let told = match welcomed {
                Ok(_) => trade(&control, me).await,
                Err(error) => Err(error),
            };
            match told {
                Ok(()) | Err(CallError::Server(Error::Unpaired | Error::Removed { .. })) => Ok(()),
                Err(_) if link.closed_unpaired() => Ok(()),
                Err(error) => Err(anyhow!("{address}: {error:#}")),
            }
        };
        tokio::time::timeout(CONNECT_PATIENCE, severing)
            .await
            .map_err(|_| anyhow!("{address} did not answer within {CONNECT_PATIENCE:?}"))?
    }

    /// The server as it names itself, with its id and where it is dialled.
    pub fn server(&self) -> &Hosted {
        &self.server
    }

    /// Merges this device's account with the server's copy of it, both ways.
    pub async fn sync_account(&self, me: &Identity) -> anyhow::Result<()> {
        sync(&self.control, me, self.local).await
    }

    /// Sends the server what it lacks of the account, as `sync_account` does, even once this device removed itself: a
    /// server that then closes the connection as unpaired took the removal.
    pub async fn deliver(&self, me: &Identity) -> anyhow::Result<()> {
        match trade(&self.control, me).await {
            Err(_) if self.link.closed_unpaired() => Ok(()),
            told => Ok(told?),
        }
    }

    pub fn pushes(&self) -> broadcast::Receiver<Push> {
        self.pushes.subscribe()
    }

    /// Closes the connection unless the server answers a ping within `patience`.
    pub async fn check(&self, patience: Duration) {
        self.control.ping(patience).await;
    }

    pub fn is_closed(&self) -> bool {
        self.control.closed.borrow().is_some()
    }

    /// Whether the server closed the connection because this device is in no account it trusts.
    pub fn closed_unpaired(&self) -> bool {
        self.link.closed_unpaired()
    }

    /// The round trip of the newest heartbeat.
    pub fn rtt(&self) -> Option<Duration> {
        *lock(&self.control.rtt)
    }

    /// Resolves to why the connection closed, once the server hangs up or stops answering heartbeats.
    pub async fn closed(&self) -> String {
        let mut closed = self.control.closed.subscribe();
        match closed.wait_for(Option::is_some).await {
            Ok(reason) => reason.clone().expect("waited for a reason"),
            Err(_) => "the connection is gone".to_string(),
        }
    }

    pub async fn call<O: Op>(&self, op: &O) -> Result<O::Ok, CallError> {
        self.control.call(op).await
    }

    pub async fn call_raw(&self, op: &str, args: Value) -> anyhow::Result<Outcome> {
        self.control.call_raw(op, args).await
    }

    pub async fn open_data_stream(&self, stream: &Stream) -> Result<DataStream, CallError> {
        self.open(stream).await.map(|(_, opened)| opened)
    }

    /// Up to `len` bytes of the file `path` names under `dir` from byte `start`, beside the file's size.
    pub async fn read(&self, dir: ReadDir, path: String, start: u64, len: u64) -> Result<(u64, DataStream), CallError> {
        let (reply, opened) = self.open(&Stream::Read { dir, path, start, len }).await?;
        let size: FileSize = serde_json::from_value(reply).context("hear the file's size")?;
        Ok((size.size, opened))
    }

    async fn open(&self, stream: &Stream) -> Result<(Value, DataStream), CallError> {
        let header = StreamHeader { open: stream.clone(), client: self.client.clone() };
        let mut opened = self.link.open(stream.is_bulk()).await.context("open the stream")?;
        match octopus_proto::frames::open(&mut opened, &header).await.context("open the stream")? {
            Outcome::Ok(reply) => Ok((reply, opened)),
            Outcome::Err(error) => Err(CallError::Server(error)),
        }
    }

    /// Sends `content` as a new file of a task's directory, resolving once the server has landed it.
    pub async fn upload(
        &self,
        task: TaskId,
        path: String,
        bytes: u64,
        mut content: impl AsyncRead + Unpin,
    ) -> Result<(), CallError> {
        let mut opened = self.open_data_stream(&Stream::Upload { task, bytes, path }).await?;
        tokio::io::copy(&mut content, &mut opened).await.context("send the upload")?;
        opened.shutdown().await.context("finish the upload")?;
        match octopus_proto::frames::read_outcome(&mut opened).await.context("hear the upload land")? {
            Outcome::Ok(_) => Ok(()),
            Outcome::Err(error) => Err(CallError::Server(error)),
        }
    }
}
