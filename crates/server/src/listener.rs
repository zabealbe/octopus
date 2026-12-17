use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use octopus_proto::device::{DeviceId, PublicKeys};
use octopus_proto::local::{self, Listener};
use octopus_proto::ops::{
    AccountAsk, AccountAsked, Done, PairingIntroduce, PairingPair, Revealed, SessionHello, SessionPing,
    WAITING_ON_THE_OS,
};
use octopus_proto::remote::{self, Connection, Endpoint, SendStream};
use octopus_proto::types::Stream;
use octopus_proto::{
    Error, FRAME_BYTES, FileSize, Op, Outcome, Request, Response, ServerFrame, StreamHeader, line, parse_args,
    parse_request, request_from,
};
use serde_json::Value;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, WriteHalf,
};
use tokio::sync::{Semaphore, broadcast, mpsc};

use crate::client::Client;
use crate::terminals::{Refusal, Terminal};
use crate::{Server, lock, report};

const WORKTREE_SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
const RECLAIM_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const INPUT_BYTES: usize = 4096;
/// How long each step of pairing may take: the request arriving, and the reply being acknowledged.
const PAIRING_PATIENCE: Duration = Duration::from_secs(10);
/// What a device the server does not know yet may send before it is let in: its request, and the number and
/// signature `account.ask` reveals after it.
const STRANGER_BYTES: u64 = 16 << 10;
/// A stream's first line: its request or data stream header.
const FIRST_LINE_BYTES: u64 = 16 << 10;
/// Requests of one control connection waiting their turn; a client that sends faster waits on its stream.
const QUEUED_REQUESTS: usize = 64;
/// Connections at once whose client is not yet known to be paired.
const UNPAIRED_CONNECTIONS: usize = 16;
/// Handshakes at once before a new peer must first show that it receives at the address it sends from.
const HANDSHAKES: usize = 64;
/// Connections at once whose device proof has not arrived yet.
const UNPROVEN_CONNECTIONS: usize = 64;

const NO_PROOF: &[u8] = b"no valid device proof";
const NOTHING_ON_OFFER: &[u8] =
    b"unpaired, and no pairing code or link is on offer: each expires or is spent, so make a fresh one";
const UNPAIRED: &[u8] = b"unpaired";
const CROWDED_OUT: &[u8] = b"too many connections are waiting, and this one waited longest";

/// Who a stream comes from: the local socket admits only the server's own OS user, and a paired device is the key
/// it proved.
#[derive(Clone)]
enum Peer {
    Local,
    Paired(PublicKeys),
}

impl Peer {
    /// The client a `session.hello` names; a paired device's hello records the name it gives.
    async fn hello(self, server: &Arc<Server>, name: String) -> Result<Client, Error> {
        match self {
            Self::Local => Ok(Client::Local(name)),
            Self::Paired(keys) => blocking(server, move |server| server.hello_paired(keys.id(), &name)).await,
        }
    }

    /// The client a data stream's header names; a paired device is its key, whatever name the header gives.
    fn stream(self, name: String) -> Client {
        match self {
            Self::Local => Client::Local(name),
            Self::Paired(keys) => Client::Paired(keys.id()),
        }
    }
}

/// The half of a stream the server writes.
trait Outgoing: AsyncWrite + Unpin + Send + 'static {
    /// Lets the connection's other streams send first.
    fn send_last(&self);
}

impl Outgoing for SendStream {
    fn send_last(&self) {
        remote::send_last(self);
    }
}

/// Each local stream is a socket of its own.
impl Outgoing for WriteHalf<local::Stream> {
    fn send_last(&self) {}
}

/// Serves the local socket and iroh at once, with one protocol on both.
pub async fn serve(server: Arc<Server>, local: Listener, remote: Endpoint) {
    tokio::spawn(every(WORKTREE_SWEEP_INTERVAL, Arc::clone(&server), "worktree sweep", remove_expired_worktrees));
    tokio::spawn(every(RECLAIM_SWEEP_INTERVAL, Arc::clone(&server), "agent reclaim", reclaim_agents));
    tokio::spawn(serve_remote(Arc::clone(&server), remote));
    local::accept_forever(local, |stream| {
        let (read, write) = tokio::io::split(stream);
        tokio::spawn(serve_stream(Arc::clone(&server), read, write, Peer::Local));
    })
    .await
}

/// The connections at one step before they are let in. One more than it has places for closes the one that has waited
/// longest, so strangers who hold every place cannot keep the next device out.
struct WaitingRoom {
    places: usize,
    waiting: Mutex<VecDeque<Connection>>,
}

/// A connection's place in a waiting room, given back when dropped.
struct Place<'a>(&'a WaitingRoom, usize);

impl WaitingRoom {
    fn new(places: usize) -> Self {
        Self { places, waiting: Mutex::default() }
    }

    fn enter(&self, connection: &Connection) -> Place<'_> {
        let mut waiting = lock(&self.waiting);
        if waiting.len() == self.places
            && let Some(longest) = waiting.pop_front()
        {
            longest.close(remote::REFUSED, CROWDED_OUT);
        }
        waiting.push_back(connection.clone());
        Place(self, connection.stable_id())
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        lock(&self.0.waiting).retain(|connection| connection.stable_id() != self.1);
    }
}

async fn serve_remote(server: Arc<Server>, endpoint: Endpoint) {
    let rooms = Arc::new((WaitingRoom::new(UNPROVEN_CONNECTIONS), WaitingRoom::new(UNPAIRED_CONNECTIONS)));
    let handshakes = Arc::new(Semaphore::new(HANDSHAKES));
    while let Some(incoming) = endpoint.accept().await {
        let handshaking = Arc::clone(&handshakes).try_acquire_owned();
        if handshaking.is_err() && !incoming.remote_addr_validated() {
            let _peer_gone = incoming.retry();
            continue;
        }
        let (server, rooms) = (Arc::clone(&server), Arc::clone(&rooms));
        tokio::spawn(async move {
            let shaken = incoming.await;
            drop(handshaking);
            match shaken {
                Ok(connection) => serve_remote_connection(server, connection, &rooms.0, &rooms.1).await,
                Err(error) => report!("an iroh handshake failed: {error}"),
            }
        });
    }
}

/// A device no trusted account holds is closed before any stream but its device proof is read, unless a code or a link
/// is on offer, or a trusted account removed it, which it gets told. Every stream of a paired connection carries the
/// control frames or one data stream, as a local connection does.
async fn serve_remote_connection(
    server: Arc<Server>,
    connection: Connection,
    unproven: &WaitingRoom,
    unpaired: &WaitingRoom,
) {
    let proving = unproven.enter(&connection);
    let Some(keys) = remote::meet(&connection, server.device()).await else {
        return connection.close(remote::REFUSED, NO_PROOF);
    };
    drop(proving);
    let id = keys.id();
    if !track(&server, id, &connection).await {
        let (offering, refusal) =
            blocking(&server, move |server| (server.offering(), lock(&server.state).refusal(&id))).await;
        if !offering && refusal == Error::Unpaired {
            return connection.close(remote::UNPAIRED, NOTHING_ON_OFFER);
        }
        let place = unpaired.enter(&connection);
        if !let_in(&server, &connection, &keys, refusal, place).await || !track(&server, id, &connection).await {
            return connection.close(remote::UNPAIRED, UNPAIRED);
        }
    }
    remote::admit(&connection);
    while let Ok((send, receive)) = connection.accept_bi().await {
        tokio::spawn(serve_stream(Arc::clone(&server), receive, send, Peer::Paired(keys.clone())));
    }
    blocking(&server, move |server| server.untrack(&id, &connection)).await;
}

/// Whether a trusted account holds `key`, keeping `connection` among its open ones if one does, so a removal or a
/// forget closes it.
async fn track(server: &Arc<Server>, key: DeviceId, connection: &Connection) -> bool {
    let connection = connection.clone();
    blocking(server, move |server| server.track(key, &connection)).await
}

/// Reads one line of at most `bytes`, or none when the peer takes longer than `PAIRING_PATIENCE` over it.
async fn line_within(lines: &mut (impl AsyncBufRead + Unpin), bytes: u64) -> Option<String> {
    let mut line = String::new();
    let mut bounded = lines.take(bytes);
    tokio::time::timeout(PAIRING_PATIENCE, bounded.read_line(&mut line)).await.ok()?.ok()?;
    Some(line)
}

fn encode(value: impl serde::Serialize) -> Result<Value, Error> {
    serde_json::to_value(value).map_err(Error::internal)
}

/// Whether the request is one a device sends to be let in, whether or not the server knows it already.
fn asks_in(request: &Request) -> bool {
    [PairingPair::NAME, AccountAsk::NAME].contains(&request.op.as_str())
}

/// Serves the one stream of a device no trusted account holds, and tells whether it was let in; a removed device, or a
/// request that does not ask to be let in, gets `refusal`. `place` is held only until its request proves a code or a
/// link.
async fn let_in(
    server: &Arc<Server>,
    connection: &Connection,
    keys: &PublicKeys,
    refusal: Error,
    place: Place<'_>,
) -> bool {
    let Ok(Ok((mut send, receive))) = tokio::time::timeout(PAIRING_PATIENCE, connection.accept_bi()).await else {
        return false;
    };
    let mut lines = BufReader::new(receive);
    let Some(first) = line_within(&mut lines, STRANGER_BYTES).await else { return false };
    let (id, answered) = match parse_request(&first) {
        Err((id, error)) => (id, Err(error)),
        Ok(request) if refusal != Error::Unpaired || !asks_in(&request) => (request.id, Err(refusal)),
        Ok(request) => {
            let left = STRANGER_BYTES.saturating_sub(first.len() as u64);
            knock(server, keys, &request, left, &mut lines, &mut send, || drop(place)).await
        }
    };
    let let_in = answered.is_ok();
    if send.write_all(respond(id, Outcome::from(answered)).as_bytes()).await.is_ok() && send.finish().is_ok() {
        // Closing the connection drops unacknowledged bytes, and a refusal must still reach the client.
        let _acknowledged_or_gone = tokio::time::timeout(PAIRING_PATIENCE, send.stopped()).await;
    }
    let_in
}

/// Lets a device in by an invite's code, or by the member whose link it asks on, and returns the last answer it waits
/// for with that request's id. Who the device is gets read only once its code is accepted; what `account.ask` reveals
/// after it fits in the `left` bytes the request left of `STRANGER_BYTES`.
async fn knock(
    server: &Arc<Server>,
    keys: &PublicKeys,
    request: &Request,
    left: u64,
    lines: &mut (impl AsyncBufRead + Unpin),
    send: &mut (impl AsyncWrite + Unpin),
    proved: impl FnOnce(),
) -> (u64, Result<Value, Error>) {
    let opened = match request.op.as_str() {
        AccountAsk::NAME => {
            let asked = async {
                let op = parse_args::<AccountAsk>(&request.args)?;
                if server.takes_link(&op.link) {
                    proved();
                }
                let link = op.link;
                let offered = server.account_ask(keys.clone(), op).await.and_then(encode)?;
                let told = respond(request.id, Outcome::Ok(offered));
                send.write_all(told.as_bytes()).await.map_err(Error::internal)?;
                let Some(revealed) = line_within(lines, left).await else {
                    return Err(Error::invalid("the device never revealed its number"));
                };
                let revealed = serde_json::from_str::<Revealed>(&revealed).map_err(Error::invalid)?;
                server.account_reveal(&link, revealed).await.and_then(encode)
            };
            return (request.id, asked.await);
        }
        _ => parse_args::<PairingPair>(&request.args).and_then(|op| Ok((op.code, server.takes_code(&op.code)?))),
    };
    let (code, paired) = match opened {
        Ok(opened) => opened,
        Err(error) => return (request.id, Err(error)),
    };
    proved();
    let accepted = respond(request.id, Outcome::from(encode(paired)));
    if let Err(error) = send.write_all(accepted.as_bytes()).await {
        return (request.id, Err(Error::internal(error)));
    }
    let Some(second) = line_within(lines, FRAME_BYTES).await else {
        return (request.id, Err(Error::invalid("the client never said who it is")));
    };
    let request = match parse_request(&second) {
        Ok(request) if request.op == PairingIntroduce::NAME => request,
        Ok(request) => return (request.id, Err(Error::Unpaired)),
        Err((id, error)) => return (id, Err(error)),
    };
    let introduced = async {
        let (op, device) = (parse_args::<PairingIntroduce>(&request.args)?, keys.id());
        blocking(server, move |server| server.introduce(&device, &code, op)).await.and_then(encode)
    };
    (request.id, introduced.await)
}

/// Runs `work` off the async threads once every `period`, starting now; a run that panics is reported as `name`'s and
/// the next one runs on time.
async fn every(period: Duration, server: Arc<Server>, name: &'static str, work: fn(&Server)) {
    let mut interval = tokio::time::interval(period);
    loop {
        interval.tick().await;
        let server = Arc::clone(&server);
        if let Err(error) = tokio::task::spawn_blocking(move || work(&server)).await {
            report!("{name} panicked: {error}");
        }
    }
}

fn remove_expired_worktrees(server: &Server) {
    match server.remove_expired_worktrees(crate::now()) {
        Ok(sweep) => {
            for (task, error) in sweep.failed {
                report!("removing the worktree of {task}: {error}");
            }
        }
        Err(error) => report!("worktree sweep: {error}"),
    }
}

fn reclaim_agents(server: &Server) {
    for task in server.reclaim_agents(crate::now()) {
        report!("stopped the idle agent of {task} to reclaim its memory");
    }
}

fn respond(id: u64, outcome: Outcome) -> String {
    line(&ServerFrame::Response(Response { id, outcome }))
}

/// A stream's first line opens a data stream; otherwise it is a request that pairs again or, as a `session.hello`,
/// opens the control frames.
async fn serve_stream<R, W>(server: Arc<Server>, read: R, mut write: W, peer: Peer)
where
    R: AsyncRead + Unpin + Send,
    W: Outgoing,
{
    let mut lines = BufReader::new(read);
    let mut first = String::new();
    if (&mut lines).take(FIRST_LINE_BYTES).read_line(&mut first).await.unwrap_or(0) == 0 {
        return;
    }
    let reply = match serde_json::from_str::<Value>(&first) {
        Ok(value) if value.get("open").is_some() => match serde_json::from_value::<StreamHeader>(value) {
            Ok(header) => {
                if header.open.is_bulk() {
                    write.send_last();
                }
                return serve_data_stream(server, header.open, peer.stream(header.client), lines, write).await;
            }
            Err(error) => line(&Outcome::Err(Error::invalid(error))),
        },
        Ok(value) => match (request_from(value), peer) {
            (Ok(request), Peer::Paired(keys)) if asks_in(&request) => {
                let left = STRANGER_BYTES.saturating_sub(first.len() as u64);
                let (id, answered) = knock(&server, &keys, &request, left, &mut lines, &mut write, || ()).await;
                respond(id, Outcome::from(answered))
            }
            (Ok(request), peer) => match hello(&server, &request, peer).await {
                Ok(client) => return serve_control(server, request, client, lines, write).await,
                Err(error) => respond(request.id, Outcome::Err(error)),
            },
            (Err((id, error)), _) => respond(id, Outcome::Err(error)),
        },
        Err(error) => respond(0, Outcome::Err(Error::invalid(error))),
    };
    let _peer_gone = write.write_all(reply.as_bytes()).await;
}

async fn hello(server: &Arc<Server>, request: &Request, peer: Peer) -> Result<Client, Error> {
    if request.op != SessionHello::NAME {
        return Err(Error::invalid(format!("the first request must be {}", SessionHello::NAME)));
    }
    peer.hello(server, parse_args::<SessionHello>(&request.args)?.client).await
}

async fn answer(server: Arc<Server>, client: Client, request: Request) -> Outcome {
    tokio::task::spawn_blocking(move || server.handle(&client, &request))
        .await
        .unwrap_or_else(|error| Outcome::Err(Error::internal(error)))
}

async fn serve_control<R, W>(server: Arc<Server>, hello: Request, client: Client, mut lines: BufReader<R>, mut write: W)
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    server.client_connected(&client);
    let (out, mut outbox) = mpsc::unbounded_channel::<String>();
    let mut pushes = server.subscribe();
    let _client_gone = out.send(respond(hello.id, server.handle(&client, &hello)));
    let writer = tokio::spawn(async move {
        while let Some(frame) = outbox.recv().await {
            if write.write_all(frame.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let push_out = out.clone();
    let mut forwarder = tokio::spawn(async move {
        loop {
            match pushes.recv().await {
                Ok(push) => {
                    if push_out.send(line(&ServerFrame::Push(push))).is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    report!("a client fell {missed} pushes behind; closing it so it resyncs");
                    break;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    let (queue, mut queued) = mpsc::channel::<Request>(QUEUED_REQUESTS);
    let (executor_server, executor_client, answers) = (Arc::clone(&server), client.clone(), out.clone());
    let executor = tokio::spawn(async move {
        while let Some(request) = queued.recv().await {
            let id = request.id;
            let outcome = answer(Arc::clone(&executor_server), executor_client.clone(), request).await;
            if answers.send(respond(id, outcome)).is_err() {
                break;
            }
        }
    });
    // Requests run one at a time in order. A ping is answered as it arrives, so it times the connection rather than
    // the op ahead of it, and an op that can wait on the OS asking its user runs beside the queue.
    let mut request_line = String::new();
    loop {
        request_line.clear();
        // A member drives this server anyway, and a cap would keep a removal out once its log outgrew it.
        tokio::select! {
            read = lines.read_line(&mut request_line) => if read.unwrap_or(0) == 0 { break },
            _ = &mut forwarder => break,
        }
        let sent = match parse_request(&request_line) {
            Ok(request) if request.op == SessionPing::NAME => {
                out.send(respond(request.id, server.handle(&client, &request))).is_ok()
            }
            Ok(request) if request.op == AccountAsked::NAME => {
                let (server, client, answers) = (Arc::clone(&server), client.clone(), out.downgrade());
                tokio::spawn(async move {
                    let asked = match parse_args::<AccountAsked>(&request.args) {
                        Ok(op) => server.account_asked(&client, op).await,
                        Err(error) => Err(error),
                    };
                    if let Some(answers) = answers.upgrade() {
                        let _client_gone = answers.send(respond(request.id, Outcome::from(asked.and_then(encode))));
                    }
                });
                true
            }
            Ok(request) if WAITING_ON_THE_OS.contains(&request.op.as_str()) => {
                let (server, client, answers) = (Arc::clone(&server), client.clone(), out.downgrade());
                tokio::spawn(async move {
                    let id = request.id;
                    let outcome = answer(server, client, request).await;
                    if let Some(answers) = answers.upgrade() {
                        let _client_gone = answers.send(respond(id, outcome));
                    }
                });
                true
            }
            Ok(request) => queue.send(request).await.is_ok(),
            Err((id, error)) => out.send(respond(id, Outcome::Err(error))).is_ok(),
        };
        if !sent {
            break;
        }
    }
    forwarder.abort();
    // A client that hung up gets no answers, so the requests it left queued do not run.
    executor.abort();
    drop(out);
    let _ = writer.await;
    blocking(&server, move |server| server.client_disconnected(&client)).await;
}

enum Opened {
    Read(u64, tokio::io::Take<tokio::fs::File>),
    Upload(crate::files::Upload),
    Pty(Arc<Terminal>, local::Stream),
    Tunnel(tokio::net::TcpStream),
    Mic(Arc<Terminal>),
}

impl Opened {
    /// What the open reply carries beside success: a read's file size, and nothing for any other stream.
    fn reply(&self) -> Option<FileSize> {
        match self {
            Self::Read(size, _) => Some(FileSize { size: *size }),
            Self::Upload(_) | Self::Pty(..) | Self::Tunnel(_) | Self::Mic(_) => None,
        }
    }
}

async fn open(server: &Arc<Server>, stream: Stream, client: &Client) -> Result<Opened, Error> {
    match stream {
        Stream::Read { dir, path, start, len } => {
            let opened =
                blocking(server, move |server| crate::files::open_read(&server.read_dir(&dir)?, &path, start, len));
            let (size, bytes) = opened.await?;
            Ok(Opened::Read(size, bytes))
        }
        Stream::Upload { task, bytes, path } => {
            let upload =
                blocking(server, move |server| crate::files::upload(&server.task_directory(&task)?, &path, bytes));
            Ok(Opened::Upload(upload.await?))
        }
        Stream::Pty(id) => {
            let terminal = blocking(server, move |server| server.terminal(&id)).await?;
            let output = terminal.attach().await?;
            Ok(Opened::Pty(terminal, output))
        }
        Stream::Mic(id) => {
            let client = client.clone();
            let terminal = blocking(server, move |server| {
                let terminal = server.terminal(&id)?;
                server.check_holder(&client, &terminal).map(|()| terminal)
            })
            .await?;
            Ok(Opened::Mic(terminal))
        }
        Stream::Tunnel(port) => Ok(Opened::Tunnel(crate::browser::dial(port).await?)),
    }
}

async fn serve_data_stream<R, W>(server: Arc<Server>, stream: Stream, client: Client, input: BufReader<R>, mut write: W)
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let opened = open(&server, stream, &client).await;
    // The client counts as showing a terminal before it hears the stream opened, so a claim it sends next always
    // finds it showing.
    if let Ok(Opened::Pty(terminal, _)) = &opened {
        terminal.show(&client);
    }
    let reply = line(&Outcome::from(opened.as_ref().map(Opened::reply).map_err(Error::clone)));
    if write.write_all(reply.as_bytes()).await.is_err() {
        if let Ok(Opened::Pty(terminal, _)) = opened {
            blocking(&server, move |server| server.stopped_showing(&client, terminal, true)).await;
        }
        return;
    }
    let Ok(opened) = opened else { return };
    match opened {
        Opened::Read(_, mut bytes) => {
            if tokio::io::copy(&mut bytes, &mut write).await.is_ok() {
                let _peer_gone = write.shutdown().await;
            }
        }
        Opened::Upload(upload) => {
            let landed = Outcome::from(upload.receive(input).await.map(|()| Done {}));
            if write.write_all(line(&landed).as_bytes()).await.is_ok() {
                let _peer_gone = write.shutdown().await;
            }
        }
        Opened::Pty(terminal, output) => {
            relay_terminal(server, client, terminal, output, input, write).await;
        }
        Opened::Mic(terminal) => hear(&server, &client, &terminal, input).await,
        Opened::Tunnel(mut port) => {
            let _either_side_closed =
                tokio::io::copy_bidirectional(&mut tokio::io::join(input, write), &mut port).await;
        }
    }
}

/// Input from a client without the lock is dropped: only the holder types. A local client's stream counts as a close
/// however it ends; a paired client's counts as one when the client finishes it, and one that breaks went with its
/// connection. Input is read first, so a finish that arrives with the client's hang-up still reads as a finish.
async fn relay_terminal<R, W>(
    server: Arc<Server>,
    client: Client,
    terminal: Arc<Terminal>,
    mut terminal_output: local::Stream,
    mut input: BufReader<R>,
    mut write: W,
) where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    server.client_connected(&client);
    let mut output = tokio::spawn(async move {
        tokio::io::copy(&mut terminal_output, &mut write).await?;
        write.shutdown().await
    });
    let mut buffer = [0u8; INPUT_BYTES];
    let finished = loop {
        tokio::select! {
            biased;
            read = input.read(&mut buffer) => match read {
                Ok(0) => break true,
                Err(_) => break false,
                Ok(read) => {
                    let (from, to, bytes) = (client.clone(), Arc::clone(&terminal), buffer[..read].to_vec());
                    match tokio::task::spawn_blocking(move || to.write_as(&from, &bytes)).await {
                        Ok(Ok(()) | Err(Refusal::HeldBy(_) | Refusal::Free)) => {}
                        Ok(Err(Refusal::Failed(error))) => report!("input from {client} to {}: {error}", terminal.id),
                        Err(error) => report!("input from {client} to {} panicked: {error}", terminal.id),
                    }
                }
            },
            _ = &mut output => break false,
        }
    };
    output.abort();
    let closed_cleanly = finished || matches!(client, Client::Local(_));
    blocking(&server, move |server| {
        server.stopped_showing(&client, terminal, closed_cleanly);
        server.client_disconnected(&client);
    })
    .await;
}

/// Takes the holder's audio until it closes the stream or the lock leaves it, which closes the stream.
async fn hear<R: AsyncRead + Unpin>(server: &Server, client: &Client, terminal: &Terminal, mut input: BufReader<R>) {
    let mut buffer = [0u8; INPUT_BYTES];
    while let Ok(read) = input.read(&mut buffer).await
        && read > 0
        && server.hear(client, terminal, &buffer[..read]).is_ok()
    {}
}

async fn blocking<T: Send + 'static>(server: &Arc<Server>, work: impl FnOnce(&Server) -> T + Send + 'static) -> T {
    let server = Arc::clone(server);
    tokio::task::spawn_blocking(move || work(&server)).await.expect("server work does not panic")
}
