//! iroh between machines: a client dials a server's endpoint at the server's relay, the connection moves to a direct
//! path when one opens, and each side proves its device key before the other reads anything else.
//!
//! The connection is keyed by X25519 and ML-KEM-768 together and by nothing else. iroh names its endpoints with Ed25519
//! keys alone, so each side also sends a device proof as the connection's one unidirectional stream it opens: its public
//! keys, then their signature over a secret only the two ends of this connection share. A proof passed on to another
//! connection fails there.
//!
//! Every client process dials from an endpoint of its own, since a relay forwards an endpoint id to its newest
//! connection only: the app and a CLI on one device would otherwise take each other's relay path.

use std::collections::HashSet;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::endpoint::{BindOpts, QuicTransportConfig, VarInt, presets};
pub use iroh::endpoint::{Connection, RecvStream, SendStream};
pub use iroh::{Endpoint, EndpointId, RelayUrl};
use iroh::{EndpointAddr, RelayConfig, RelayMap, RelayMode, SecretKey};
use rustls::crypto::{CryptoProvider, aws_lc_rs};

use crate::congestion::ShortQueueConfig;
use crate::device::{DeviceKey, PUBLIC_KEYS_BYTES, PublicKeys, SIGNATURE_BYTES, Signature};
use crate::pairing::Reach;

const ALPN: &[u8] = b"octopus/2";
/// A paired client's streams at once: a browser panel opens many tunnel streams beside terminals and file transfers.
pub(crate) const PAIRED_STREAMS: VarInt = VarInt::from_u32(1024);
/// A connection's streams before its client is known to be paired: the one that carries `pairing.pair`.
const UNPAIRED_STREAMS: VarInt = VarInt::from_u32(1);
/// The bytes a peer may have in flight before it is known to be paired; a paired client gets the whole window.
const UNPAIRED_WINDOW: VarInt = VarInt::from_u32(16 * 1024);
/// The one unidirectional stream each side opens: its device proof.
const PROOF_STREAMS: VarInt = VarInt::from_u32(1);
/// A client opens every stream itself.
const SERVER_OPENED_STREAMS: VarInt = VarInt::from_u32(0);
const IDLE_TIMEOUT: Duration = Duration::from_secs(20);
const KEEP_ALIVE: Duration = Duration::from_secs(5);
/// Below the priority 0 every stream opens at.
const BULK_PRIORITY: i32 = -1;
const PROOF_LABEL: &[u8] = b"octopus device proof";
const PROOF_BYTES: usize = PUBLIC_KEYS_BYTES + SIGNATURE_BYTES;
/// Each side sends its proof right after the handshake.
const PROOF_PATIENCE: Duration = Duration::from_secs(3);

/// The application error code a connection closes with when its work is done.
pub const DONE: VarInt = VarInt::from_u32(0);
/// The application error code a server closes a connection with when it refuses the client.
pub const REFUSED: VarInt = VarInt::from_u32(1);
/// The application error code a server closes a connection with when the device is in no account it trusts.
pub const UNPAIRED: VarInt = VarInt::from_u32(2);

/// Whether the server closed `connection` because the device is in no account it trusts.
pub fn closed_unpaired(connection: &Connection) -> bool {
    matches!(
        connection.close_reason(),
        Some(iroh::endpoint::ConnectionError::ApplicationClosed(closed)) if closed.error_code == UNPAIRED
    )
}

/// Every cause in the chain, since iroh's errors keep theirs in `source`.
fn failed(what: impl std::fmt::Display, error: impl std::error::Error) -> io::Error {
    let mut text = format!("{what}: {error}");
    let mut cause = error.source();
    while let Some(next) = cause {
        text.push_str(&format!(": {next}"));
        cause = next.source();
    }
    io::Error::other(text)
}

/// n0's public relay in Europe, where a server the app installs is homed.
pub const N0_EU_RELAY: &str = "https://euc1-1.relay.n0.iroh.link./";

/// A relay URL a client can reach a relay at: http or https.
pub fn relay(text: &str) -> Result<RelayUrl, String> {
    let url: url::Url = text.parse().map_err(|error| format!("relay URL {text:?}: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("relay URL {text:?} is not http or https"));
    }
    Ok(url.into())
}

/// Keys every connection, to a relay too, by X25519 and ML-KEM-768 together, so a peer offering less is refused.
fn post_quantum() -> Arc<CryptoProvider> {
    let kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768];
    Arc::new(CryptoProvider { kx_groups, ..aws_lc_rs::default_provider() })
}

/// The `Minimal` preset publishes no addresses to any discovery service: a peer learns them only from a connection
/// it holds.
fn builder(secret: SecretKey, relays: RelayMap, transport: QuicTransportConfig) -> iroh::endpoint::Builder {
    Endpoint::builder(presets::Minimal)
        .crypto_provider(post_quantum())
        .secret_key(secret)
        .relay_mode(RelayMode::Custom(relays))
        .transport_config(transport)
}

fn transport() -> iroh::endpoint::QuicTransportConfigBuilder {
    QuicTransportConfig::builder()
        .max_idle_timeout(Some(IDLE_TIMEOUT.try_into().expect("the idle timeout fits a varint")))
        .keep_alive_interval(KEEP_ALIVE)
        .congestion_controller_factory(Arc::new(ShortQueueConfig::default()))
}

/// Sends `stream`'s bytes only while no other stream of its connection has any to send.
pub fn send_last(stream: &SendStream) {
    let _finished = stream.set_priority(BULK_PRIORITY);
}

/// A server's endpoint proving `key`, homed on `relay`, taking direct paths on UDP `udp`, and on IPv6 too when
/// `udp` is every IPv4 address. Each connection takes one stream and a small window until the server raises them
/// with `admit` for a paired client.
pub async fn listen(udp: SocketAddr, relay: RelayUrl, key: &DeviceKey) -> io::Result<Endpoint> {
    let transport = transport()
        .max_concurrent_bidi_streams(UNPAIRED_STREAMS)
        .max_concurrent_uni_streams(PROOF_STREAMS)
        .receive_window(UNPAIRED_WINDOW)
        .datagram_receive_buffer_size(None)
        .build();
    let mut builder = builder(key.endpoint_secret().clone(), RelayMap::from(relay), transport)
        .alpns(vec![ALPN.to_vec()])
        .clear_ip_transports()
        .bind_addr(udp)
        .map_err(|error| failed(udp, error))?;
    if udp.ip() == Ipv4Addr::UNSPECIFIED {
        let ipv6 = SocketAddr::from((Ipv6Addr::UNSPECIFIED, udp.port()));
        builder = builder
            .bind_addr_with_opts(ipv6, BindOpts::default().set_is_required(false))
            .map_err(|error| failed(ipv6, error))?;
    }
    builder.bind().await.map_err(|error| failed(format!("bind UDP {udp}"), error))
}

/// Gives a paired client's connection every stream and the whole window.
pub fn admit(connection: &Connection) {
    connection.set_max_concurrent_bi_streams(PAIRED_STREAMS);
    connection.set_receive_window(VarInt::MAX);
}

/// A client process's endpoint, under a key of its own, homed on the relays of the servers it dials. It learns each
/// relay once, since every change to its relays re-runs its network report.
#[derive(Clone)]
pub struct Dialer {
    endpoint: Endpoint,
    relays: Arc<Mutex<HashSet<RelayUrl>>>,
}

/// Which end of a connection a proof speaks for, so neither end's proof passes for the other's.
#[derive(Clone, Copy)]
enum Side {
    Client,
    Server,
}

/// What `side`'s proof signs: a secret the TLS session of `connection` gives its two ends alone.
fn claim(connection: &Connection, side: Side) -> Option<Vec<u8>> {
    let mut secret = [0; 32];
    let side = match side {
        Side::Client => b"client".as_slice(),
        Side::Server => b"server",
    };
    connection.export_keying_material(&mut secret, PROOF_LABEL, side).ok()?;
    Some([PROOF_LABEL, side, &secret].concat())
}

async fn prove(connection: &Connection, side: Side, key: &DeviceKey) -> io::Result<()> {
    let claim = claim(connection, side).ok_or_else(|| io::Error::other("the connection has no session to sign"))?;
    let proof = [key.public().to_bytes(), key.sign(&claim).to_bytes()].concat();
    let mut stream = connection.open_uni().await?;
    stream.write_all(&proof).await?;
    stream.finish()?;
    Ok(())
}

/// The keys the peer on `side` proved, read before any other stream.
async fn proven(connection: &Connection, side: Side) -> Option<PublicKeys> {
    let read = async { connection.accept_uni().await.ok()?.read_to_end(PROOF_BYTES).await.ok() };
    let proof = tokio::time::timeout(PROOF_PATIENCE, read).await.ok()??;
    connection.set_max_concurrent_uni_streams(VarInt::from_u32(0));
    let (keys, signature) = proof.split_at_checked(PUBLIC_KEYS_BYTES)?;
    let keys = PublicKeys::from_bytes(keys).ok()?;
    keys.verify(&claim(connection, side)?, &Signature::from_bytes(signature).ok()?).then_some(keys)
}

/// Proves `server` to the client on `connection`, and returns the keys the client proves.
pub async fn meet(connection: &Connection, server: &DeviceKey) -> Option<PublicKeys> {
    prove(connection, Side::Server, server).await.ok()?;
    proven(connection, Side::Client).await
}

impl Dialer {
    pub async fn bind() -> io::Result<Self> {
        let transport = transport()
            .max_concurrent_bidi_streams(SERVER_OPENED_STREAMS)
            .max_concurrent_uni_streams(PROOF_STREAMS)
            .build();
        let endpoint = builder(SecretKey::generate(), RelayMap::empty(), transport)
            .bind()
            .await
            .map_err(|error| failed("bind this client's endpoint", error))?;
        Ok(Self { endpoint, relays: Arc::default() })
    }

    /// Dials the server `reach` names and proves `device` to it. The connection is returned only once the server has
    /// proved the id `reach` pins.
    pub async fn connect(&self, device: &DeviceKey, reach: &Reach) -> io::Result<Connection> {
        let Reach { server, endpoint, relay } = reach;
        let at = format!("{server} at {relay}");
        if crate::lock(&self.relays).insert(relay.clone()) {
            self.endpoint.insert_relay(relay.clone(), Arc::new(RelayConfig::from(relay.clone()))).await;
        }
        let connection = self
            .endpoint
            .connect(EndpointAddr::new(*endpoint).with_relay_url(relay.clone()), ALPN)
            .await
            .map_err(|error| failed(&at, error))?;
        prove(&connection, Side::Client, device).await.map_err(|error| failed(&at, error))?;
        match proven(&connection, Side::Server).await {
            Some(keys) if keys.id() == *server => Ok(connection),
            _ => {
                let refused = connection.close_reason().map(|reason| reason.to_string());
                connection.close(REFUSED, b"no valid server proof");
                Err(io::Error::other(refused.unwrap_or_else(|| format!("{at} did not prove it is that server"))))
            }
        }
    }
}
