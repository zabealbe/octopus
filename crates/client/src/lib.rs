pub mod account;
pub mod cache;
pub mod connection;
pub mod demo;
pub mod door;
mod knock;
pub mod linking;
pub mod qr;
pub mod removal;
pub mod servers;

pub use connection::{CallError, Connection, DataStream, Identity, Reached};

/// Ends its task when dropped, so background work ends with what owns it.
struct Task(tokio::task::JoinHandle<()>);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use octopus_proto::device::DeviceKey;
    use octopus_proto::local;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use crate::account::Book;
    use crate::servers::Address;
    use crate::{Connection, Identity};

    fn address(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("octopus-client-{}-{name}.sock", std::process::id()))
    }

    #[tokio::test]
    async fn a_call_after_the_server_hangs_up_fails_instead_of_waiting() {
        let socket = address("closed");
        let mut listener = local::Listener::bind(&socket).expect("bind");
        let device = DeviceKey::generate();
        let (id, endpoint) = (device.id(), device.public().endpoint());
        let hosted =
            serde_json::json!({"id": id, "endpoint": endpoint, "relay": "https://relay.example./", "name": "s"});
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(listener.accept().await.expect("accept"));
            let mut lines = BufReader::new(read).lines();
            lines.next_line().await.expect("hello");
            let welcome = serde_json::json!({"id": 1, "ok": {"server": hosted, "rev": 0}});
            write.write_all(format!("{welcome}\n").as_bytes()).await.expect("welcome");
            lines.next_line().await.expect("trust");
            write.write_all(b"{\"id\":2,\"ok\":{}}\n").await.expect("trusted");
            // The account, which now lists this server as this client's, syncs once, holding what the server holds.
            let sync: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.expect("sync").expect("a line")).expect("a request");
            let (holds, settings) = (&sync["args"]["holds"], &sync["args"]["settings"]);
            let synced = serde_json::json!({"holds": holds, "entries": [], "settings": settings, "more": false});
            let synced = serde_json::json!({"id": 3, "ok": synced});
            write.write_all(format!("{synced}\n").as_bytes()).await.expect("synced");
        });
        let me = Identity::new("laptop".into(), Book::memory(DeviceKey::generate())).expect("me");
        let connection = Connection::connect(&Address::Local { socket }, &me).await.expect("connect");
        tokio::time::timeout(Duration::from_secs(5), connection.closed()).await.expect("closed resolves");
        let call = connection.call_raw("workspace.list", serde_json::json!({}));
        assert!(tokio::time::timeout(Duration::from_secs(5), call).await.expect("no hang").is_err());
    }
}
