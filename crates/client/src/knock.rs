//! One stream to a server that may not know this device yet, carrying a request at a time.

use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use octopus_proto::device::{DeviceId, DeviceKey};
use octopus_proto::pairing::Reach;
use octopus_proto::remote::{self, Connection, SendStream};
use octopus_proto::{Error, FRAME_BYTES, Op, Outcome, Request, Response, line};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use crate::connection::Identity;

/// How long a server has to take the dial, and to answer what it answers at once.
pub(crate) const PROMPT: Duration = Duration::from_secs(10);

pub(crate) struct Knock {
    server: DeviceId,
    connection: Connection,
    /// Why the server turned this device away when it closes the connection as unpaired: what the device knocks with
    /// is no longer on offer.
    spent: Error,
    send: SendStream,
    receive: BufReader<remote::RecvStream>,
    // A redial can forget this endpoint while a reply is on its way, and its last drop ends the connection.
    _dialer: remote::Dialer,
}

impl Knock {
    /// Dials the server `reach` names from `me`'s endpoint, proving `key`, to present what the server refuses as
    /// `spent` once it no longer offers it.
    pub(crate) async fn dial(me: &Identity, key: &DeviceKey, reach: &Reach, spent: Error) -> anyhow::Result<Self> {
        let dialled = async {
            let dialer = me.dialer().await?;
            let connection = dialer.connect(key, reach).await?;
            let opened = connection.open_bi().await.context("open the stream");
            let (send, receive) = opened.map_err(|error| turned_away(&connection, &spent, error))?;
            let receive = BufReader::new(receive);
            Ok(Self { server: reach.server, connection, spent, send, receive, _dialer: dialer })
        };
        tokio::time::timeout(PROMPT, dialled)
            .await
            .map_err(|_| anyhow!("{} did not answer within {PROMPT:?}", reach.server))?
    }

    pub(crate) async fn ask<O: Op>(&mut self, id: u64, op: O, patience: Duration) -> anyhow::Result<O::Ok> {
        self.request(id, op).await?;
        self.reply(id, patience).await
    }

    /// Sends `op` as request `id`, leaving its replies unread.
    pub(crate) async fn request<O: Op>(&mut self, id: u64, op: O) -> anyhow::Result<()> {
        self.send(&Request { id, op: O::NAME.to_string(), args: serde_json::to_value(op)? }).await
    }

    /// Sends `frame` as one line.
    pub(crate) async fn send(&mut self, frame: &impl serde::Serialize) -> anyhow::Result<()> {
        let sent = self.send.write_all(line(frame).as_bytes()).await.context("send to the server");
        sent.map_err(|error| turned_away(&self.connection, &self.spent, error))
    }

    /// The server's next answer to request `id`.
    pub(crate) async fn reply<T: DeserializeOwned>(&mut self, id: u64, patience: Duration) -> anyhow::Result<T> {
        let (server, connection, spent, receive) = (self.server, &self.connection, &self.spent, &mut self.receive);
        let answered = async {
            let mut reply = String::new();
            let read = receive.take(FRAME_BYTES).read_line(&mut reply).await.context("read the reply");
            read.map_err(|error| turned_away(connection, spent, error))?;
            let response: Response =
                serde_json::from_str(&reply).with_context(|| format!("{server} did not answer"))?;
            match response.outcome {
                Outcome::Ok(value) if response.id == id => serde_json::from_value(value).context("decode the reply"),
                Outcome::Ok(_) => bail!("{server} answered request {}, not {id}", response.id),
                Outcome::Err(error) => bail!(error),
            }
        };
        tokio::time::timeout(patience, answered)
            .await
            .map_err(|_| anyhow!("{server} did not answer within {patience:?}"))?
    }

    pub(crate) fn done(self) {
        self.connection.close(remote::DONE, b"done");
    }
}

/// `spent` in place of a transport `error` once the server turned this device away; else `error`.
fn turned_away(connection: &Connection, spent: &Error, error: anyhow::Error) -> anyhow::Error {
    if remote::closed_unpaired(connection) { anyhow!(spent.clone()) } else { error }
}
