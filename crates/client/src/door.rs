//! The door the browser panels' webviews reach their pages through: one port of this device's loopback that carries
//! only a visitor with the password, which this process gives its own webviews and no one else. A webview speaks to it
//! as to a proxy, WebKit in SOCKS5 and Chromium in HTTP, and the door leads each address to what it names: a port on a
//! server's machine, the files under a directory there, or a host beyond this device.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::client::conn::http1::SendRequest;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Uri, header};
use hyper_util::rt::TokioIo;
use octopus_proto::types::{ReadDir, Stream};
use octopus_proto::{Error, lock};
use percent_encoding::percent_decode_str;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf, Take};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, broadcast, watch};

use crate::connection::Duplex;
use crate::{CallError, Connection, DataStream, Task};

const USER: &str = "octopus";
const PASSWORD_BYTES: usize = 32;
const REOPEN_RETRY: Duration = Duration::from_millis(100);
/// How long a visitor has to greet the door.
const GREETING_PATIENCE: Duration = Duration::from_secs(10);
/// How long a knock has to land on the door's own listener.
const KNOCK_PATIENCE: Duration = Duration::from_millis(500);
const VISITS_KEPT: usize = 64;
const FILE_CHUNK: usize = 64 << 10;

const SOCKS5: u8 = 5;
const BY_PASSWORD: u8 = 2;
const NO_METHOD: u8 = 0xff;
const REACHED: u8 = 0;
const UNREACHED: u8 = 1;

/// What an address leads to.
pub enum Behind {
    /// A port on the server's machine.
    Port(Arc<Connection>, u16),
    /// The files under a directory on the server's machine.
    Files(Arc<Connection>, String),
    /// The address itself, dialled from this device.
    Beyond,
}

/// Where the host and port of an address lead, or why they lead nowhere.
pub type Lead = Arc<dyn Fn(String, u16) -> Pin<Box<dyn Future<Output = Result<Behind, String>> + Send>> + Send + Sync>;

/// How a webview gets in.
#[derive(Clone, PartialEq, Eq)]
pub struct Entrance {
    pub port: u16,
    pub user: &'static str,
    pub password: String,
}

/// Open for as long as it lives. Visits under way finish on their own.
pub struct Door {
    entrance: watch::Receiver<Entrance>,
    shut: Arc<Notify>,
    visits: broadcast::Sender<SocketAddr>,
    ways: Arc<Ways>,
    _open: Task,
}

impl Door {
    pub async fn open(lead: Lead) -> io::Result<Self> {
        let (listener, first) = bind().await?;
        let (moved, entrance) = watch::channel(first);
        let shut = Arc::new(Notify::new());
        let visits = broadcast::Sender::new(VISITS_KEPT);
        let ways = Arc::new(Ways { lead, unreached: Mutex::default() });
        let open = Task(tokio::spawn(keep_open(listener, moved, Arc::clone(&shut), visits.clone(), Arc::clone(&ways))));
        Ok(Self { entrance, shut, visits, ways, _open: open })
    }

    /// The entrance, and each one after it: an OS that closed the door's port while this app slept leaves the port to
    /// any other app, so the door opens anew elsewhere, under a new password.
    pub fn entrance(&self) -> watch::Receiver<Entrance> {
        self.entrance.clone()
    }

    /// Why the address was not reached when it was last asked for, which no engine says of a proxy's refusal.
    pub fn why_unreached(&self, host: &str, port: u16) -> Option<String> {
        lock(&self.ways.unreached).get(&(host.to_string(), port)).cloned()
    }

    /// Opens the door anew unless a visit to its port lands on its own listener: the OS may have closed the port without
    /// telling it, and another app may listen there since.
    pub async fn knock(&self) {
        let (mut visits, port) = (self.visits.subscribe(), self.entrance.borrow().port);
        let lands = async {
            let knock = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.ok()?;
            let from = knock.local_addr().ok()?;
            while visits.recv().await.ok()? != from {}
            Some(())
        };
        if !matches!(tokio::time::timeout(KNOCK_PATIENCE, lands).await, Ok(Some(()))) {
            self.shut.notify_one();
        }
    }
}

async fn bind() -> io::Result<(TcpListener, Entrance)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let mut password = [0; PASSWORD_BYTES];
    getrandom::fill(&mut password).expect("the OS gives random bytes");
    let password = password.iter().map(|byte| format!("{byte:02x}")).collect();
    let entrance = Entrance { port: listener.local_addr()?.port(), user: USER, password };
    Ok((listener, entrance))
}

async fn keep_open(
    mut listener: TcpListener,
    moved: watch::Sender<Entrance>,
    shut: Arc<Notify>,
    visits: broadcast::Sender<SocketAddr>,
    ways: Arc<Ways>,
) {
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            () = shut.notified() => Err(io::ErrorKind::NotConnected.into()),
        };
        match accepted {
            Ok((visitor, from)) => {
                let _no_one_knocks = visits.send(from);
                let password = moved.borrow().password.clone();
                tokio::spawn(welcome(visitor, password, Arc::clone(&ways)));
            }
            Err(error) => {
                eprintln!("octopus: the door closed: {error}");
                listener = loop {
                    match bind().await {
                        Ok((listener, entrance)) => {
                            moved.send_replace(entrance);
                            break listener;
                        }
                        Err(error) => {
                            eprintln!("octopus: reopen the door: {error}");
                            tokio::time::sleep(REOPEN_RETRY).await;
                        }
                    }
                };
            }
        }
    }
}

/// Compares in a time that tells nothing of where the two differ.
fn same(given: &[u8], wanted: &[u8]) -> bool {
    given.len() == wanted.len() && given.iter().zip(wanted).fold(0, |differs, (a, b)| differs | (a ^ b)) == 0
}

async fn welcome(mut visitor: TcpStream, password: String, ways: Arc<Ways>) {
    let _tcp_batches = visitor.set_nodelay(true);
    let mut first = [0];
    let greeting = tokio::time::timeout(GREETING_PATIENCE, visitor.peek(&mut first)).await;
    if !matches!(greeting, Ok(Ok(1))) {
        return;
    }
    if first[0] != SOCKS5 {
        return proxy(visitor, password, ways).await;
    }
    let Ok(Ok((host, port))) = tokio::time::timeout(GREETING_PATIENCE, socks(&mut visitor, &password)).await else {
        return;
    };
    let reached = ways.reach(&host, port).await;
    let answer = if reached.is_ok() { REACHED } else { UNREACHED };
    let answered = visitor.write_all(&[SOCKS5, answer, 0, 1, 0, 0, 0, 0, 0, 0]).await;
    if let (Ok(reached), Ok(())) = (reached, answered) {
        enter(visitor, reached).await;
    }
}

/// Reads the address a SOCKS5 visitor with the password asks for, which then waits to hear whether it is reached.
async fn socks(visitor: &mut (impl Duplex + ?Sized), password: &str) -> io::Result<(String, u16)> {
    async fn counted(visitor: &mut (impl Duplex + ?Sized)) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; usize::from(visitor.read_u8().await?)];
        visitor.read_exact(&mut bytes).await?;
        Ok(bytes)
    }
    let refused = |why: &str| io::Error::new(io::ErrorKind::PermissionDenied, why.to_string());
    visitor.read_u8().await?;
    if !counted(visitor).await?.contains(&BY_PASSWORD) {
        visitor.write_all(&[SOCKS5, NO_METHOD]).await?;
        return Err(refused("no password offered"));
    }
    visitor.write_all(&[SOCKS5, BY_PASSWORD]).await?;
    visitor.read_u8().await?;
    let (user, given) = (counted(visitor).await?, counted(visitor).await?);
    let known = same(&user, USER.as_bytes()) & same(&given, password.as_bytes());
    visitor.write_all(&[1, u8::from(!known)]).await?;
    if !known {
        return Err(refused("a wrong password"));
    }
    let mut asked = [0; 4];
    visitor.read_exact(&mut asked).await?;
    let host = match asked {
        [SOCKS5, 1, _, 1] => Ipv4Addr::from_bits(visitor.read_u32().await?).to_string(),
        [SOCKS5, 1, _, 4] => Ipv6Addr::from_bits(visitor.read_u128().await?).to_string(),
        [SOCKS5, 1, _, 3] => String::from_utf8(counted(visitor).await?).map_err(io::Error::other)?,
        _ => return Err(refused("only connections to an address")),
    };
    Ok((host, visitor.read_u16().await?))
}

type Reply = Response<UnsyncBoxBody<Bytes, io::Error>>;

fn say(status: StatusCode, text: String) -> Reply {
    let body = Full::new(Bytes::from(text)).map_err(|never: Infallible| match never {}).boxed_unsync();
    let reply = Response::builder().status(status).header(header::CONTENT_TYPE, "text/plain; charset=utf-8");
    reply.header(header::CACHE_CONTROL, "no-store").body(body).expect("a status and a text make a response")
}

/// What a visitor finds at an address.
enum Reached {
    Files(Arc<Connection>, String),
    Bytes(DataStream),
}

/// Where addresses lead, and why each one last asked for and not reached was not.
struct Ways {
    lead: Lead,
    unreached: Mutex<HashMap<(String, u16), String>>,
}

impl Ways {
    async fn reach(&self, host: &str, port: u16) -> Result<Reached, String> {
        let reached = self.open(host, port).await;
        let address = (host.to_string(), port);
        match &reached {
            Ok(_) => lock(&self.unreached).remove(&address),
            Err(why) => lock(&self.unreached).insert(address, why.clone()),
        };
        reached
    }

    async fn open(&self, host: &str, port: u16) -> Result<Reached, String> {
        match (self.lead)(host.to_string(), port).await? {
            Behind::Files(connection, root) => Ok(Reached::Files(connection, root)),
            Behind::Port(connection, port) => {
                let opened = connection.open_data_stream(&Stream::Tunnel(port)).await;
                opened.map(Reached::Bytes).map_err(|error| error.to_string())
            }
            Behind::Beyond => {
                let dialled = TcpStream::connect((host, port)).await.map_err(|error| error.to_string())?;
                let _tcp_batches = dialled.set_nodelay(true);
                Ok(Reached::Bytes(Box::new(dialled)))
            }
        }
    }
}

async fn enter(mut visitor: impl Duplex + 'static, reached: Reached) {
    match reached {
        Reached::Files(connection, root) => {
            let served = service_fn(move |request| {
                let (connection, root) = (Arc::clone(&connection), root.clone());
                async move { Ok::<_, Infallible>(file(&connection, root, &request).await) }
            });
            let serving = hyper::server::conn::http1::Builder::new();
            let _visitor_gone = serving.serve_connection(TokioIo::new(visitor), served).await;
        }
        Reached::Bytes(mut bytes) => {
            let _either_side_gone = tokio::io::copy_bidirectional(&mut visitor, &mut bytes).await;
        }
    }
}

/// The dev server the last request of a visitor went to, kept for its next.
type Kept = Arc<tokio::sync::Mutex<Option<(String, SendRequest<Incoming>)>>>;

/// Serves a visitor that speaks HTTP to its proxy: it asks for a plain page by the page's whole URL, and for anything
/// else to be carried to an address. One whose address is not reached is hung up on, so its page fails to load.
async fn proxy(visitor: TcpStream, password: String, ways: Arc<Ways>) {
    let wanted = format!("Basic {}", STANDARD.encode(format!("{USER}:{password}")));
    let kept = Kept::default();
    let served = service_fn(move |mut request: Request<Incoming>| {
        let (ways, kept) = (Arc::clone(&ways), Arc::clone(&kept));
        let given = request.headers_mut().remove(header::PROXY_AUTHORIZATION);
        let known = given.is_some_and(|given| same(given.as_bytes(), wanted.as_bytes()));
        async move { if known { carry(request, &ways, &kept).await } else { Ok(ask_password()) } }
    });
    let serving = hyper::server::conn::http1::Builder::new();
    let _visitor_gone = serving.serve_connection(TokioIo::new(visitor), served).with_upgrades().await;
}

fn ask_password() -> Reply {
    let mut reply = say(StatusCode::PROXY_AUTHENTICATION_REQUIRED, String::new());
    let basic = header::HeaderValue::from_static("Basic realm=\"octopus\"");
    reply.headers_mut().insert(header::PROXY_AUTHENTICATE, basic);
    reply
}

async fn carry(request: Request<Incoming>, ways: &Ways, kept: &Kept) -> Result<Reply, String> {
    let uri = request.uri();
    let Some(host) = uri.host().map(|host| host.trim_matches(['[', ']']).to_string()) else {
        return Ok(say(StatusCode::BAD_REQUEST, "the door takes only whole URLs".to_string()));
    };
    if request.method() == Method::CONNECT {
        let reached = ways.reach(&host, uri.port_u16().unwrap_or(443)).await?;
        tokio::spawn(async move {
            if let Ok(visitor) = hyper::upgrade::on(request).await {
                enter(TokioIo::new(visitor), reached).await;
            }
        });
        return Ok(say(StatusCode::OK, String::new()));
    }
    let port = uri.port_u16().unwrap_or(80);
    let address = format!("{host}:{port}");
    let mut kept = kept.lock().await;
    let mut request = request;
    if let Some((_, mut open)) = kept.take().filter(|(to, _)| *to == address)
        && open.ready().await.is_ok()
    {
        match open.try_send_request(from_origin(request)?).await {
            Ok(reply) => {
                *kept = Some((address, open));
                return Ok(streamed(reply));
            }
            Err(mut unsent) => {
                request = unsent.take_message().ok_or_else(|| format!("{address}: {}", unsent.error()))?;
            }
        }
    }
    match ways.reach(&host, port).await? {
        Reached::Files(connection, root) => Ok(file(&connection, root, &request).await),
        Reached::Bytes(bytes) => {
            let failed = |error: hyper::Error| format!("{address}: {error}");
            let (mut open, carrying) =
                hyper::client::conn::http1::handshake(TokioIo::new(bytes)).await.map_err(failed)?;
            tokio::spawn(carrying);
            let reply = open.send_request(from_origin(request)?).await.map_err(failed)?;
            *kept = Some((address, open));
            Ok(streamed(reply))
        }
    }
}

/// The request as the server of its page expects it, rather than a proxy.
fn from_origin(mut request: Request<Incoming>) -> Result<Request<Incoming>, String> {
    let asked = request.uri().path_and_query().map_or("/", |asked| asked.as_str());
    *request.uri_mut() = asked.parse::<Uri>().map_err(|error| error.to_string())?;
    request.headers_mut().remove("proxy-connection");
    Ok(request)
}

fn streamed(reply: Response<Incoming>) -> Reply {
    reply.map(|body| body.map_err(io::Error::other).boxed_unsync())
}

/// A file's bytes as they arrive from its server, which sends no faster than the webview takes them.
struct Arriving {
    bytes: Take<DataStream>,
    chunk: Box<[u8]>,
}

impl Body for Arriving {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let Self { bytes, chunk } = self.get_mut();
        if bytes.limit() == 0 {
            return Poll::Ready(None);
        }
        let mut buffer = ReadBuf::new(chunk);
        ready!(Pin::new(bytes).poll_read(context, &mut buffer))?;
        Poll::Ready(Some(match buffer.filled() {
            [] => Err(io::ErrorKind::UnexpectedEof.into()),
            read => Ok(Frame::data(Bytes::copy_from_slice(read))),
        }))
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        hyper::body::SizeHint::with_exact(self.bytes.limit())
    }
}

/// The file under `root` the request names, or the range of it the request asks for.
async fn file<B>(connection: &Connection, root: String, request: &Request<B>) -> Reply {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return say(StatusCode::METHOD_NOT_ALLOWED, "a file is only read".to_string());
    }
    let Ok(path) = percent_decode_str(request.uri().path().trim_start_matches('/')).decode_utf8() else {
        return say(StatusCode::NOT_FOUND, "a file's path is UTF-8".to_string());
    };
    let range = request.headers().get(header::RANGE).and_then(|range| range.to_str().ok()).and_then(range);
    let (start, len) = range.unwrap_or((0, Stream::TO_END));
    let sent = if *request.method() == Method::HEAD { 0 } else { len };
    let (size, stream) = match connection.read(ReadDir::Page(root), path.to_string(), start, sent).await {
        Ok(read) => read,
        Err(error) => {
            let status = match &error {
                CallError::Server(Error::NotFound { .. }) => StatusCode::NOT_FOUND,
                CallError::Server(Error::InvalidArgs { .. }) => StatusCode::FORBIDDEN,
                CallError::Transport(_) | CallError::Server(_) => StatusCode::BAD_GATEWAY,
            };
            return say(status, error.to_string());
        }
    };
    let len = len.min(size.saturating_sub(start));
    let reply = Response::builder()
        .header(header::CONTENT_TYPE, content_type(&path))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-store")
        .header("cross-origin-resource-policy", "same-origin");
    let reply = match range {
        None => reply.status(StatusCode::OK),
        Some(_) if len == 0 => {
            let mut none = say(StatusCode::RANGE_NOT_SATISFIABLE, String::new());
            let size = format!("bytes */{size}").parse().expect("a size makes a header");
            none.headers_mut().insert(header::CONTENT_RANGE, size);
            return none;
        }
        Some(_) => reply
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{}/{size}", start + len - 1)),
    };
    let reply = reply.header(header::CONTENT_LENGTH, len);
    let arriving = Arriving { bytes: stream.take(len), chunk: vec![0; FILE_CHUNK].into() };
    reply.body(arriving.boxed_unsync()).expect("a file makes a response")
}

/// The first byte and the byte count a `Range` header asks for. A suffix, several ranges, or a header that parses as
/// none of them reads as no header, which asks for the whole file.
pub fn range(header: &str) -> Option<(u64, u64)> {
    let (first, last) = header.strip_prefix("bytes=")?.split_once('-')?;
    let start: u64 = first.trim().parse().ok()?;
    let len = match last.trim() {
        "" => Stream::TO_END,
        last => last.parse::<u64>().ok()?.checked_sub(start)?.saturating_add(1),
    };
    Some((start, len))
}

pub fn content_type(path: &str) -> &'static str {
    let extension = path.rsplit_once('.').map(|(_, extension)| extension.to_ascii_lowercase());
    match extension.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs" | "cjs") => "text/javascript; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("bmp") => "image/bmp",
        Some("tif" | "tiff") => "image/tiff",
        Some("heic") => "image/heic",
        Some("wasm") => "application/wasm",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("pdf") => "application/pdf",
        Some("xml") => "application/xml",
        Some("mp4") => "video/mp4",
        Some("m4v") => "video/x-m4v",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("m4a") => "audio/mp4",
        Some("aac") => "audio/aac",
        Some("flac") => "audio/flac",
        Some("wav") => "audio/wav",
        Some("ogg" | "oga") => "audio/ogg",
        Some("opus") => "audio/opus",
        _ => "text/plain; charset=utf-8",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_header_asks_for_a_run_of_bytes() {
        assert_eq!(range("bytes=0-1"), Some((0, 2)));
        assert_eq!(range("bytes=100-"), Some((100, Stream::TO_END)));
        assert_eq!(range("bytes=0-18446744073709551615"), Some((0, Stream::TO_END)));
        for whole in ["bytes=-500", "bytes=0-1,4-5", "bytes=9-3", "items=0-1"] {
            assert_eq!(range(whole), None, "{whole:?}");
        }
    }
}
