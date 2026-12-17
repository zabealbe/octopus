mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{
    Running, SERVER, agent, connect, create, echo_agent, eventually, focus, holder_name, identity, read_until,
    relayed_server, send, set_harness, task, workspace,
};
use octopus_client::door::{Behind, Door, Entrance};
use octopus_client::servers::{self, Address, Servers};
use octopus_client::{CallError, Connection, DataStream, Identity, Reached, linking, removal};
use octopus_proto::account::{Change, Holds};
use octopus_proto::device::DeviceKey;
use octopus_proto::ops::{
    AccountAsk, AccountAsked, AccountSync, BrowserClose, BrowserMove, BrowserOpen, BrowserReport, Joining,
    PairedClient, PairingList, PairingOffer, PairingTrust, TaskGet, TermClaim, TermSend,
};
use octopus_proto::pairing::{Invite, Link, Reach, Secret, draw, link_id, link_proof};
use octopus_proto::remote::Dialer;
use octopus_proto::settings::{Setting, Settings};
use octopus_proto::types::{BrowserId, BrowserPanel, BrowserTarget, Mode, ReadDir, Stream, Task, TaskId};
use octopus_proto::{Error, Event, Op, Request, line};
use rustls::crypto::{CryptoProvider, SupportedKxGroup, aws_lc_rs};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The device `of` as the server lists it among its trusted accounts' devices.
async fn device(connection: &Connection, of: &Identity) -> PairedClient {
    let accounts = connection.call(&PairingList {}).await.expect("pairing.list").accounts;
    let mut devices = accounts.into_iter().flat_map(|account| account.devices);
    devices.find(|device| device.id == of.key().id()).expect("the server lists the device")
}

async fn offer(running: &Running) -> Invite {
    connect(&running.socket, "owner").await.call(&PairingOffer {}).await.expect("pairing.offer").invite
}

fn reach(running: &Running) -> Reach {
    let (server, endpoint) = (running.server.device().id(), running.server.device().public().endpoint());
    Reach { server, endpoint, relay: running.server.relay().clone() }
}

/// The server as a client reaches it through its relay alone.
fn remote(running: &Running) -> Address {
    reach(running).into()
}

async fn paired(running: &Running, me: &Identity) -> Connection {
    let listed = servers::pair(&offer(running).await, me).await.expect("pair");
    assert_eq!(listed, servers::Server { name: SERVER.into(), address: remote(running) });
    Connection::connect(&listed.address, me).await.expect("connect over iroh")
}

/// Lets `who` into `of`'s account over `on` as the new device it asks as, once both show the same digits, then has it
/// join, telling the `reached` servers of the account it leaves.
async fn join(on: &Connection, of: &Identity, who: &Identity, reached: &[Reached]) {
    let (link, _) = linking::open_link(on, of).await.expect("account.offer");
    let asked = async { linking::asked(on, &link.secret).await.expect("account.asked").expect("it asks") };
    let (asking, asked) = tokio::join!(linking::ask_in(&link, who), asked);
    let asking = asking.expect("account.ask");
    assert_eq!((asked.name.as_str(), &asked.number), (who.name().as_str(), &asking.number));
    let (let_in, admitted) = tokio::join!(asking.answered(), linking::admit(on, of, &link.secret, asked));
    admitted.expect("account.answer");
    linking::join(let_in.expect("let in"), who, reached).await.expect("join");
}

/// Has `of`'s account forget the server `running`, and tells the server, which stops trusting the account.
async fn forget(running: &Running, of: &Identity) {
    of.account.append(Change::ForgetServer { server: running.server.device().id() }).expect("forget");
    Connection::sever(&remote(running), of).await.expect("tell the server");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_outlives_the_client_forgetting_its_endpoint_and_the_next_dial_works() {
    let (_dir, running) = relayed_server().await;
    let phone = identity("phone", &DeviceKey::generate());
    let before = paired(&running, &phone).await;
    phone.forget_dialer().await;
    let after = Connection::connect(&remote(&running), &phone).await.expect("dial from a new endpoint");
    after.call(&PairingList {}).await.expect("the new connection works");
    before.call(&PairingList {}).await.expect("the open connection keeps its endpoint");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_client_that_spent_a_code_reaches_a_remote_server() {
    let (_dir, running) = relayed_server().await;
    let laptop = identity("laptop", &DeviceKey::generate());

    let closed = Connection::connect(&remote(&running), &laptop).await.err().expect("no code is on offer");
    assert!(format!("{closed:#}").contains("no pairing code or link is on offer"), "{closed:#}");

    let invite = offer(&running).await;
    let refused = Connection::connect(&remote(&running), &laptop).await.err().expect("an unpaired client is refused");
    assert!(format!("{refused:#}").contains("not paired"), "{refused:#}");
    servers::pair(&invite, &laptop).await.expect("pair");
    let spent = servers::pair(&invite, &identity("desk", &DeviceKey::generate())).await.expect_err("spent");
    assert_eq!(format!("{spent:#}"), Error::CodeRefused.to_string());
    let (fresh, namesake) = (offer(&running).await, identity("laptop", &DeviceKey::generate()));
    let refused = servers::pair(&fresh, &namesake).await;
    assert!(format!("{:#}", refused.expect_err("a namesake")).contains("belongs to another device"));
    forget(&running, &laptop).await;
    servers::pair(&fresh, &namesake).await.expect("the refusal left the code unspent");
    let laptop = namesake;

    let connection = Connection::connect(&remote(&running), &laptop).await.expect("a paired client is accepted");
    eventually("a heartbeat round trip", async || connection.rtt().is_some()).await;
    let client = device(&connection, &laptop).await;
    assert!(client.name == "laptop" && client.connected && client.seen_at.is_some(), "{client:?}");
    assert_eq!(client.id, laptop.key().id(), "the list carries the id the client is pinned by");
    let desk = identity("desk", &laptop.key());
    let renamed = Connection::connect(&remote(&running), &desk).await.expect("a renamed client");
    let client = device(&renamed, &laptop).await;
    assert_eq!(client.name, "desk", "a paired client goes by the name its hello gives");
    let seen_at = client.seen_at;
    tokio::time::sleep(Duration::from_millis(5)).await;
    drop(renamed);
    let list = || async { device(&connection, &laptop).await };
    eventually("the renamed connection closes", async || list().await.seen_at > seen_at).await;
    assert!(list().await.connected, "the device stays connected while its connection under the old name is open");
    servers::pair(&offer(&running).await, &identity("phone", &DeviceKey::generate())).await.expect("pair a phone");
    let namesake =
        Connection::connect(&remote(&running), &identity("phone", &laptop.key())).await.err().expect("a namesake");
    assert!(format!("{namesake:#}").contains("belongs to another device"), "{namesake:#}");

    let second_process =
        Connection::connect(&remote(&running), &identity("laptop", &laptop.key())).await.expect("a second");
    for open in [&connection, &second_process] {
        open.call(&PairingList {}).await.expect("both processes of one device stay connected");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_name_of_the_device_running_the_server_is_refused_to_another_accounts_device() {
    let (_dir, running) = relayed_server().await;
    let laptop = identity("laptop", &DeviceKey::generate());
    Connection::connect(&common::local(&running.socket), &laptop).await.expect("the laptop registers its account");
    let refused = servers::pair(&offer(&running).await, &identity("laptop", &DeviceKey::generate())).await;
    assert!(format!("{:#}", refused.expect_err("a namesake")).contains("belongs to another device"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_runs_over_iroh_and_a_stalled_file_transfer_never_blocks_its_terminal() {
    let (dir, running) = relayed_server().await;
    let laptop = paired(&running, &identity("laptop", &DeviceKey::generate())).await;
    let (id, _shown) = held_terminal(dir.path(), &laptop).await;

    let large = vec![b'x'; 8 << 20];
    std::fs::write(dir.path().join("large.bin"), &large).expect("write a large file");
    let mut transfer = laptop.read(ReadDir::Task(id.clone()), "large.bin".into(), 0, Stream::TO_END).await;
    let mut terminal = laptop.open_data_stream(&agent(&laptop, &id).await).await.expect("attach");
    laptop.call(&send(&id, "agent", "over-iroh")).await.expect("term.send");
    read_until(&mut terminal, "over-iroh").await;

    let mut received = Vec::new();
    transfer.as_mut().expect("open the transfer").1.read_to_end(&mut received).await.expect("read the transfer");
    assert_eq!(received.len(), large.len());
}

/// A task whose agent terminal `holder` shows and holds the lock of.
async fn held_terminal(dir: &Path, holder: &Connection) -> (TaskId, DataStream) {
    let workspace = workspace(holder, dir).await;
    set_harness(holder, "echo", echo_agent("agent:up")).await;
    let id = create(holder, &workspace, Mode::InPlace, "echo").await;
    focus(holder, &id).await;
    let mut shown = holder.open_data_stream(&agent(holder, &id).await).await.expect("attach");
    read_until(&mut shown, "agent:up").await;
    holder.call(&send(&id, "agent", "x")).await.expect("take the lock");
    (id, shown)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_lock_follows_its_holders_key_and_not_a_name_it_gave_up() {
    let (dir, running) = relayed_server().await;
    let [laptop, phone, local_laptop] =
        ["laptop", "phone", "laptop"].map(|name| identity(name, &DeviceKey::generate()));
    let holder = paired(&running, &laptop).await;
    paired(&running, &phone).await;
    let (id, _shown) = held_terminal(dir.path(), &holder).await;
    let (on_socket, over_iroh) = (common::local(&running.socket), remote(&running));

    let renamed = Connection::connect(&over_iroh, &identity("desk", &laptop.key())).await.expect("rename the laptop");
    let panel = task(&renamed, &id).await.panels.remove(0);
    assert_eq!(holder_name(&panel), Some("desk"), "the lock is labelled with its holder's new name");
    let write = TermSend { take_lock: false, ..send(&id, "agent", "x") };
    let impostor = Connection::connect(&over_iroh, &identity("laptop", &phone.key())).await.expect("a freed name");
    let local = Connection::connect(&on_socket, &local_laptop).await.expect("connect on the socket");
    for other in [&impostor, &local] {
        let written = other.call(&write).await;
        let refused = matches!(&written, Err(CallError::Server(Error::PtyLocked { holder })) if holder == "desk");
        assert!(refused, "{written:?}");
    }
    let paired_lock = panel.lock_holder.expect("the paired laptop holds the lock");
    assert!(laptop.holds(&paired_lock, &over_iroh) && !local_laptop.holds(&paired_lock, &on_socket));
    holder.call(&write).await.expect("the holder still writes under its old name");

    let claim = TermClaim { task: id.clone(), panel: "agent".into(), cols: panel.cols, rows: panel.rows };
    holder.call(&claim).await.expect("claim under the old name");
    holder.call(&send(&id, "agent", "x")).await.expect("take under the old name");
    assert_eq!(holder_name(&task(&holder, &id).await.panels[0]), Some("desk"));

    local.call(&send(&id, "agent", "x")).await.expect("the local laptop takes the lock");
    let local_lock = task(&local, &id).await.panels.remove(0).lock_holder.expect("the local laptop holds it");
    assert!(local_laptop.holds(&local_lock, &on_socket) && !laptop.holds(&local_lock, &over_iroh));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_its_account_forgets_closes_the_accounts_connections_frees_its_locks_and_wants_a_new_invite() {
    let (dir, running) = relayed_server().await;
    let laptop = identity("laptop", &DeviceKey::generate());
    let holder = paired(&running, &laptop).await;
    let (id, _shown) = held_terminal(dir.path(), &holder).await;

    forget(&running, &laptop).await;
    let owner = connect(&running.socket, "owner").await;
    assert_eq!(holder_name(&task(&owner, &id).await.panels[0]), None);
    let closed = tokio::time::timeout(Duration::from_secs(5), holder.closed()).await.expect("the connection closes");
    assert!(closed.contains("no account this server trusts"), "{closed}");
    let claim = TermClaim { task: id.clone(), panel: "agent".into(), cols: 80, rows: 24 };
    assert!(holder.call(&claim).await.is_err(), "a device of a forgetting account claims nothing");
    let trusted = owner.call(&PairingList {}).await.expect("pairing.list").accounts;
    let forgotten = laptop.account.account().id();
    assert!(trusted.iter().all(|paired| paired.account != forgotten), "its log is dropped");
    let back = Connection::connect(&remote(&running), &laptop).await.err().expect("coming back takes an invite");
    assert!(format!("{back:#}").contains("no pairing code or link is on offer"), "{back:#}");
}

fn open(task: &TaskId, url: &str, panel: BrowserTarget) -> BrowserOpen {
    BrowserOpen { task: task.clone(), url: url.into(), panel }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_panel_is_task_state_and_its_localhost_page_tunnels_to_the_servers_port() {
    let (dir, running) = relayed_server().await;
    let laptop = Arc::new(paired(&running, &identity("laptop", &DeviceKey::generate())).await);
    let desk = connect(&running.socket, "desk").await;
    let mut pushes = desk.pushes();
    let workspace = workspace(&desk, dir.path()).await;
    let id = create(&desk, &workspace, Mode::InPlace, "none").await;

    let shown = laptop.call(&open(&id, "http://localhost:5173/", BrowserTarget::New)).await.expect("browser.open");
    let settings = "http://localhost:5173/settings";
    let again = laptop.call(&open(&id, settings, BrowserTarget::Panel(shown.panel.clone()))).await.expect("again");
    assert_eq!(again.panel, shown.panel);
    let reported =
        BrowserReport { task: id.clone(), panel: shown.panel.clone(), url: settings.into(), title: "S".into() };
    let titled = laptop.call(&reported).await.expect("browser.report");
    assert_eq!(
        laptop.call(&reported).await.expect("the same report").rev,
        titled.rev,
        "an idle report revises nothing"
    );
    let expected = vec![BrowserPanel { panel: shown.panel, url: settings.into(), title: "S".into(), load: 2 }];
    let pushed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::TaskUpdated { task } = pushes.recv().await.expect("push").event
                && task.browsers == expected
            {
                return;
            }
        }
    });
    assert!(pushed.await.is_ok(), "desk never saw the browser panel");
    for (url, panel) in [
        ("javascript:alert(1)", BrowserTarget::New),
        ("file://mac-mini/etc/hosts", BrowserTarget::New),
        (settings, BrowserTarget::Panel(BrowserId::random())),
    ] {
        match laptop.call(&open(&id, url, panel)).await {
            Err(CallError::Server(Error::InvalidArgs { .. } | Error::NotFound { .. })) => {}
            other => panic!("{url} must be refused, got {other:?}"),
        }
    }

    let site = dir.path().join("site");
    std::fs::create_dir_all(site.join("css")).expect("make the site");
    std::fs::write(site.join("css/style.css"), "h1{}").expect("write the style");
    std::fs::write(dir.path().join("secret"), "key").expect("write a secret beside the site");
    std::os::unix::fs::symlink(dir.path().join("secret"), site.join("leak")).expect("link out of the site");
    let file = laptop.call(&open(&id, &format!("file://{}/index.html", site.display()), BrowserTarget::New)).await;
    let read = |path, start, len| common::read(&laptop, ReadDir::Page(site.display().to_string()), path, start, len);
    assert_eq!(
        read("css/style.css", 0, Stream::TO_END).await.expect("a file of the page's root"),
        (4, b"h1{}".to_vec())
    );
    assert_eq!(read("css/style.css", 1, 2).await.expect("a range of it"), (4, b"1{".to_vec()));
    let secret = dir.path().join("secret").display().to_string();
    for outside in ["../secret", "css/../../secret", "leak", secret.as_str()] {
        let refused = read(outside, 0, Stream::TO_END).await;
        assert!(matches!(refused, Err(CallError::Server(Error::InvalidArgs { .. }))), "{outside}: {refused:?}");
    }
    let missing = read("css", 0, Stream::TO_END).await;
    assert!(matches!(missing, Err(CallError::Server(Error::NotFound { .. }))), "a directory is no page");
    let file = file.expect("a file page").panel;
    let order = |task: Task| task.browsers.into_iter().map(|panel| panel.panel).collect::<Vec<_>>();
    let moved = laptop.call(&BrowserMove { task: id.clone(), panel: file.clone(), to: 0 }).await.expect("browser.move");
    let task = laptop.call(&TaskGet { task: id.clone() }).await.expect("task.get");
    assert_eq!(order(task), [file.clone(), expected[0].panel.clone()], "a moved browser panel takes its index");
    let still = laptop.call(&BrowserMove { task: id.clone(), panel: file.clone(), to: 0 }).await.expect("idle move");
    assert_eq!(still.rev, moved.rev, "a move to the index the panel holds revises nothing");
    let past = laptop.call(&BrowserMove { task: id.clone(), panel: file.clone(), to: 2 }).await;
    assert!(matches!(past, Err(CallError::Server(Error::InvalidArgs { .. }))), "{past:?}");
    let behind = laptop.call(&open(&id, settings, BrowserTarget::Background)).await.expect("a background panel");
    let task = laptop.call(&TaskGet { task: id.clone() }).await.expect("task.get");
    let last = task.browsers.last().expect("the background panel");
    assert_eq!((&last.panel, last.load), (&behind.panel, 0), "a background panel joins the end, never shown");
    laptop.call(&BrowserClose { task: id.clone(), panel: behind.panel }).await.expect("close the background panel");
    let closed = BrowserClose { task: id.clone(), panel: file };
    laptop.call(&closed).await.expect("browser.close");
    let task = laptop.call(&TaskGet { task: id.clone() }).await.expect("task.get");
    assert_eq!(task.browsers, expected, "a closed browser panel is gone");

    let dev_server = TcpListener::bind("127.0.0.1:0").await.expect("bind the dev server");
    let port = dev_server.local_addr().expect("its port").port();
    tokio::spawn(async move {
        let (mut socket, _) = dev_server.accept().await.expect("accept");
        let mut request = Vec::new();
        socket.read_to_end(&mut request).await.expect("read the request");
        socket.write_all(&[b"echo:".as_slice(), &request].concat()).await.expect("reply");
    });
    let root = site.display().to_string();
    let door = Door::open(Arc::new(move |host, port| {
        let (laptop, root) = (Arc::clone(&laptop), root.clone());
        Box::pin(async move {
            match host.as_str() {
                "server.localhost" => Ok(Behind::Port(laptop, port)),
                "files.localhost" => Ok(Behind::Files(laptop, root)),
                _ => Err(format!("nothing at {host}")),
            }
        })
    }))
    .await
    .expect("open the door");
    let first = door.entrance().borrow().clone();
    door.knock().await;
    assert!(*door.entrance().borrow() == first, "a door still open stays where it is");

    let reply = by_socks(&first, &first.password, "server.localhost", port, "GET / HTTP/1.1").await;
    assert_eq!(reply.as_deref(), Some("echo:GET / HTTP/1.1"));
    assert_eq!(by_socks(&first, "guessed", "server.localhost", port, "").await, None, "a wrong password");
    assert_eq!(by_socks(&first, &first.password, "server.localhost", port, "").await, None, "a port no one serves");
    let why = door.why_unreached("server.localhost", port).expect("why the port is not reached");
    assert!(why.contains(&port.to_string()), "{why}");

    let credentials = STANDARD.encode(format!("{}:{}", first.user, first.password));
    let file = |more: &str| {
        format!(
            "GET http://files.localhost/css/style.css HTTP/1.1\r\nhost: files.localhost\r\nconnection: close\r\n{more}\r\n"
        )
    };
    let refused = visit(&first, file("").as_bytes()).await;
    assert!(refused.starts_with("HTTP/1.1 407 ") && !refused.contains("h1{}"), "{refused}");
    let range = file(&format!("proxy-authorization: Basic {credentials}\r\nrange: bytes=1-2\r\n"));
    let ranged = visit(&first, range.as_bytes()).await;
    assert!(ranged.starts_with("HTTP/1.1 206 ") && ranged.contains("content-range: bytes 1-2/4"), "{ranged}");
    assert!(ranged.ends_with("\r\n\r\n1{"), "{ranged}");
}

/// What the door sends back for `bytes` until it hangs up.
async fn visit(door: &Entrance, bytes: &[u8]) -> String {
    let mut visitor = TcpStream::connect(("127.0.0.1", door.port)).await.expect("reach the door");
    visitor.write_all(bytes).await.expect("send");
    let mut reply = String::new();
    visitor.read_to_string(&mut reply).await.expect("read the reply");
    reply
}

/// What `host:port` sends back for `request` through the door's SOCKS5, `None` once the door refuses.
async fn by_socks(door: &Entrance, password: &str, host: &str, port: u16, request: &str) -> Option<String> {
    let counted = |text: &str| [&[u8::try_from(text.len()).expect("a short text")], text.as_bytes()].concat();
    let mut visitor = TcpStream::connect(("127.0.0.1", door.port)).await.expect("reach the door");
    visitor.write_all(&[5, 1, 2]).await.expect("offer a password");
    let mut method = [0; 2];
    visitor.read_exact(&mut method).await.expect("the method");
    assert_eq!(method, [5, 2]);
    visitor.write_all(&[vec![1], counted(door.user), counted(password)].concat()).await.expect("send the password");
    let mut known = [0; 2];
    visitor.read_exact(&mut known).await.expect("the verdict");
    if known != [1, 0] {
        return None;
    }
    let address = [vec![5, 1, 0, 3], counted(host), port.to_be_bytes().to_vec()].concat();
    visitor.write_all(&address).await.expect("send the address");
    let mut reached = [0; 10];
    visitor.read_exact(&mut reached).await.expect("whether it is reached");
    if reached[1] != 0 {
        return None;
    }
    visitor.write_all(request.as_bytes()).await.expect("send the request");
    visitor.shutdown().await.expect("end the request");
    let mut reply = String::new();
    visitor.read_to_string(&mut reply).await.expect("read the reply");
    Some(reply)
}

/// An endpoint of no octopus client, offering `kx_groups` alone.
async fn forger(running: &Running, kx_groups: Vec<&'static dyn SupportedKxGroup>) -> iroh::Endpoint {
    let provider = CryptoProvider { kx_groups, ..aws_lc_rs::default_provider() };
    iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .crypto_provider(Arc::new(provider))
        .relay_mode(iroh::RelayMode::Custom(iroh::RelayMap::from(running.server.relay().clone())))
        .bind()
        .await
        .expect("bind")
}

async fn raw(forger: &iroh::Endpoint, running: &Running) -> Result<iroh::endpoint::Connection, String> {
    let Reach { endpoint, relay, .. } = reach(running);
    let dialled = forger.connect(iroh::EndpointAddr::new(endpoint).with_relay_url(relay), b"octopus/2").await;
    dialled.map_err(|error| format!("{error:#}"))
}

/// The proof of `device` a client sends on `connection`.
fn proof(device: &DeviceKey, connection: &iroh::endpoint::Connection) -> Vec<u8> {
    const LABEL: &[u8] = b"octopus device proof";
    let mut secret = [0; 32];
    connection.export_keying_material(&mut secret, LABEL, b"client").expect("the session's secret");
    let signature = device.sign(&[LABEL, b"client", &secret].concat());
    let bytes = |spelled: serde_json::Value| STANDARD.decode(spelled.as_str().expect("a string")).expect("base64");
    let keys = bytes(serde_json::to_value(device.public()).expect("keys"));
    [keys, bytes(serde_json::to_value(signature).expect("a signature"))].concat()
}

/// Why the server closes `connection` once `proof` is sent on it.
async fn refusal(connection: &iroh::endpoint::Connection, proof: &[u8]) -> String {
    let mut stream = connection.open_uni().await.expect("open the proof stream");
    stream.write_all(proof).await.expect("send the proof");
    stream.finish().expect("finish the proof");
    let closed = tokio::time::timeout(Duration::from_secs(5), connection.closed()).await;
    closed.expect("the server closes it").to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_proof_counts_on_its_own_connection_alone_and_only_under_both_signatures() {
    let (_dir, running) = relayed_server().await;
    let forger = forger(&running, vec![aws_lc_rs::kx_group::X25519MLKEM768]).await;
    let device = DeviceKey::generate();
    let first = raw(&forger, &running).await.expect("the handshake completes");
    let lifted = proof(&device, &first);
    let valid = refusal(&first, &lifted).await;
    assert!(valid.contains("no pairing code or link is on offer"), "the proof itself is good: {valid}");

    let mut unsigned = lifted.clone();
    let half = unsigned.len() - 100;
    unsigned[half..].fill(0);
    for proof in [lifted, unsigned] {
        let second = raw(&forger, &running).await.expect("the handshake completes");
        let refused = refusal(&second, &proof).await;
        assert!(refused.contains("no valid device proof"), "{refused}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_offering_no_post_quantum_key_exchange_gets_no_connection() {
    let (_dir, running) = relayed_server().await;
    let classical = forger(&running, vec![aws_lc_rs::kx_group::X25519, aws_lc_rs::kx_group::SECP256R1]).await;
    let refused = tokio::time::timeout(Duration::from_secs(10), raw(&classical, &running)).await.expect("an answer");
    assert!(refused.is_err(), "a classical handshake completed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_refuses_an_endpoint_that_is_not_the_server_its_invite_pins() {
    let (_dir, running) = relayed_server().await;
    let mut invite = offer(&running).await;
    invite.reach.server = DeviceKey::generate().id();
    let refused = servers::pair(&invite, &identity("phone", &DeviceKey::generate())).await.expect_err("an impostor");
    assert!(format!("{refused:#}").contains("did not prove it is that server"), "{refused:#}");
}

#[tokio::test(flavor = "multi_thread")]
async fn strangers_who_hold_every_place_keep_no_device_from_pairing() {
    let (_dir, running) = relayed_server().await;
    let invite = offer(&running).await;
    let dialer = Dialer::bind().await.expect("bind");
    let mut strangers = Vec::new();
    for _ in 0..16 {
        strangers.push(dialer.connect(&DeviceKey::generate(), &reach(&running)).await.expect("a stranger waits"));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    servers::pair(&invite, &identity("phone", &DeviceKey::generate())).await.expect("pair past the strangers");
    let closed =
        tokio::time::timeout(Duration::from_secs(2), strangers[0].closed()).await.expect("the longest waiting");
    assert!(closed.to_string().contains("waited longest"), "{closed}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leaked_link_lets_nobody_in_unapproved_and_takes_one_device() {
    let (_dir, running) = relayed_server().await;
    let [laptop, thief, late] = ["laptop", "thief", "late"].map(|name| identity(name, &DeviceKey::generate()));
    let on_laptop = Connection::connect(&common::local(&running.socket), &laptop).await.expect("connect");
    let (link, _) = linking::open_link(&on_laptop, &laptop).await.expect("account.offer");
    let link = link.to_string().parse::<Link>().expect("a link");
    let decline = async {
        let asked = linking::asked(&on_laptop, &link.secret).await.expect("account.asked").expect("the thief asks");
        assert_eq!(asked.name, "thief");
        linking::refuse(&on_laptop, &link.secret).await.expect("decline");
    };
    let (asking, ()) = tokio::join!(linking::ask_in(&link, &thief), decline);
    let refused = asking.expect("the thief asks").answered().await.err().expect("the thief is declined");
    assert_eq!(format!("{refused:#}"), Error::Declined.to_string());
    assert_eq!(laptop.account.state().members.len(), 1, "nobody joined");
    let spent = linking::ask_in(&link, &late).await.err().expect("the link took one device");
    assert_eq!(format!("{spent:#}"), Error::LinkEnded.to_string());

    let (link, _) = linking::open_link(&on_laptop, &laptop).await.expect("account.offer");
    let second_ask_ends_it = async {
        let first = on_laptop.call(&AccountAsked { link: link_id(&link.secret), reveal: None }).await;
        assert!(matches!(first, Ok(Some(Joining::Asks(_)))), "{first:?}");
        let second = linking::ask_in(&link, &late).await.err().expect("a second device asks");
        assert!(format!("{second:#}").contains("ended"), "{second:#}");
        let reveal = AccountAsked { link: link_id(&link.secret), reveal: Some(draw()) };
        assert!(on_laptop.call(&reveal).await.is_err(), "the link is gone");
    };
    let (first, ()) = tokio::join!(linking::ask_in(&link, &thief), second_ask_ends_it);
    assert!(format!("{:#}", first.err().expect("the first asker loses the link too")).contains("ended"));
}

/// The link's server knows the link's id, what every device shows, and nothing of the secret.
#[tokio::test(flavor = "multi_thread")]
async fn the_links_server_can_neither_ask_in_a_devices_place_nor_answer_with_another_account() {
    let (_dir, running) = relayed_server().await;
    let [laptop, phone] = ["laptop", "phone"].map(|name| identity(name, &DeviceKey::generate()));
    let on_laptop = Connection::connect(&common::local(&running.socket), &laptop).await.expect("connect");

    let (link, _) = linking::open_link(&on_laptop, &laptop).await.expect("account.offer");
    let (planted, dialer) = (DeviceKey::generate(), Dialer::bind().await.expect("bind"));
    let connection = dialer.connect(&planted, &link.reach).await.expect("dial");
    let (mut send, _receive) = connection.open_bi().await.expect("open a stream");
    let proof = link_proof(&Secret::random(), &planted.id(), "phone");
    let ask = AccountAsk { link: link_id(&link.secret), name: "phone".into(), proof, commitment: draw() };
    let args = serde_json::to_value(ask).expect("args");
    let ask = line(&Request { id: 1, op: AccountAsk::NAME.into(), args });
    send.write_all(ask.as_bytes()).await.expect("ask");
    let refused = linking::asked(&on_laptop, &link.secret).await.err().expect("the laptop's user is never asked");
    assert!(format!("{refused:#}").contains("never read the link"), "{refused:#}");

    let (mut link, _) = linking::open_link(&on_laptop, &laptop).await.expect("account.offer");
    link.account = identity("elsewhere", &DeviceKey::generate()).account.account().id();
    let approve = async {
        let asked = linking::asked(&on_laptop, &link.secret).await.expect("account.asked").expect("it asks");
        let admitted = linking::admit(&on_laptop, &laptop, &link.secret, asked).await;
        assert!(format!("{:#}", admitted.expect_err("refused")).contains("did not ask to join"));
        let ended = linking::refuse(&on_laptop, &link.secret).await.expect_err("the refused admission ended it");
        assert!(format!("{ended:#}").contains("ended"), "{ended:#}");
    };
    let (asking, ()) = tokio::join!(linking::ask_in(&link, &phone), approve);
    let swapped = asking.expect("it asks").answered().await.err().expect("its consent names another account");
    assert!(format!("{swapped:#}").contains("declined"), "{swapped:#}");
    assert_eq!(laptop.account.state().members.len(), 1, "the laptop's copy took nothing the server refused");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_joins_as_a_new_device_and_the_account_it_leaves_loses_its_servers() {
    let (_laptop_dir, laptop_server) = relayed_server().await;
    let (_desk_dir, desk) = relayed_server().await;
    let (laptop, phone) = (identity("laptop", &DeviceKey::generate()), identity("phone", &DeviceKey::generate()));
    let on_laptop = Connection::connect(&common::local(&laptop_server.socket), &laptop).await.expect("connect");
    let on_desk = Arc::new(paired(&desk, &phone).await);
    let (old, left) = (phone.key().id(), phone.account.account().id());

    join(&on_laptop, &laptop, &phone, &[("desk".into(), on_desk)]).await;
    assert_eq!(phone.account.account().id(), laptop.account.account().id());
    assert_ne!(phone.key().id(), old, "the phone joined with a new key");
    let reachable = Servers::default().reachable(&phone);
    let addresses: Vec<String> = reachable.iter().map(|server| server.address.to_string()).collect();
    assert_eq!(addresses, [remote(&laptop_server).to_string()], "the phone reaches the account's servers alone");
    Connection::connect(&reachable[0].address, &phone).await.expect("the phone reaches the laptop's server");
    let owner = connect(&desk.socket, "owner").await;
    let trusted = owner.call(&PairingList {}).await.expect("pairing.list").accounts;
    let dropped = trusted.iter().all(|paired| paired.account != left);
    assert!(dropped, "the account the phone left has no device in, so the desk dropped it");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_removal_that_reaches_a_server_first_wins_and_the_removed_device_finds_no_way_back_in() {
    let (_laptop_dir, laptop_server) = relayed_server().await;
    let (_desk_dir, desk) = relayed_server().await;
    let [laptop, phone, guest] = ["laptop", "phone", "guest"].map(|name| identity(name, &DeviceKey::generate()));
    let on_laptop = Connection::connect(&common::local(&laptop_server.socket), &laptop).await.expect("connect");
    join(&on_laptop, &laptop, &phone, &[]).await;
    let laptop_on_desk = Arc::new(paired(&desk, &laptop).await);
    let on_desk = Connection::connect(&remote(&desk), &phone).await.expect("the phone follows the account");
    let invite = on_desk.call(&PairingOffer {}).await.expect("any device invites another account").invite;
    servers::pair(&invite, &guest).await.expect("the guest's account is trusted beside this one");
    let saved = on_desk.call(&PairingOffer {}).await.expect("the phone saves a code").invite;

    phone.account.append(Change::Remove { device: laptop.key().id() }).expect("the phone removes the laptop");
    let reached = [("desk".to_string(), Arc::clone(&laptop_on_desk))];
    let untold = removal::remove(&laptop, phone.key().id(), &reached).await.expect("the laptop removes the phone");
    assert!(untold.is_empty(), "{untold:?}");

    let closed = tokio::time::timeout(Duration::from_secs(5), on_desk.closed()).await.expect("closes");
    assert!(closed.contains("no account this server trusts"), "{closed}");
    let late = servers::pair(&saved, &identity("late", &DeviceKey::generate())).await.expect_err("the code went too");
    assert_eq!(format!("{late:#}"), Error::CodeRefused.to_string());
    let told = Connection::connect(&remote(&desk), &phone).await.err().expect("the desk put the phone out");
    assert!(phone.in_account(), "the phone's own copy put the laptop out first, so it ignores its removal: {told:#}");
    laptop_on_desk.sync_account(&laptop).await.expect("the laptop's removal stood, so the laptop is in");
    let guests = Connection::connect(&remote(&desk), &guest).await.expect("no account removes another");
    assert_eq!(device(&guests, &guest).await.name, "guest");

    removal::start_over(&phone).expect("start over");
    assert!(phone.in_account(), "a fresh account holds the phone's new key");
    let stranger = Connection::connect(&remote(&desk), &phone).await.err().expect("a stranger to the desk");
    assert!(format!("{stranger:#}").contains("no pairing code or link is on offer"), "{stranger:#}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_takes_a_removal_of_itself_only_from_a_device_its_own_copy_holds_in() {
    let (_laptop_dir, laptop_server) = relayed_server().await;
    let (_desk_dir, desk) = relayed_server().await;
    let [laptop, phone, tablet] = ["laptop", "phone", "tablet"].map(|name| identity(name, &DeviceKey::generate()));
    let on_laptop =
        Arc::new(Connection::connect(&common::local(&laptop_server.socket), &laptop).await.expect("connect"));
    join(&on_laptop, &laptop, &phone, &[]).await;
    join(&on_laptop, &laptop, &tablet, &[]).await;
    paired(&desk, &laptop).await;
    let phone_on_desk = Connection::connect(&remote(&desk), &phone).await.expect("the phone reaches the desk");

    let own = [("laptop".to_string(), Arc::clone(&on_laptop))];
    let untold = removal::remove(&laptop, phone.key().id(), &own).await.expect("the laptop removes the phone");
    assert!(untold.is_empty(), "{untold:?}");
    phone.account.append(Change::Remove { device: laptop.key().id() }).expect("the phone removes the laptop");
    phone_on_desk.sync_account(&phone).await.expect("the desk takes the phone's removal first");
    let refused = Connection::connect(&remote(&desk), &laptop).await.err().expect("the desk put the laptop out");
    assert!(laptop.in_account(), "a removal by a device the laptop removed stays out of its copy: {refused:#}");

    tablet.account.append(Change::Remove { device: laptop.key().id() }).expect("the tablet removes the laptop");
    Connection::connect(&remote(&laptop_server), &tablet).await.expect("the tablet delivers its removal");
    let told = Connection::connect(&remote(&laptop_server), &laptop).await.err().expect("the laptop is out");
    assert!(!laptop.in_account(), "a removal by a device still in is taken: {told:#}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_another_device_forgets_stays_forgotten_by_the_device_on_its_machine() {
    let (_laptop_dir, laptop_server) = relayed_server().await;
    let (_desk_dir, desk) = relayed_server().await;
    let (laptop, phone) = (identity("laptop", &DeviceKey::generate()), identity("phone", &DeviceKey::generate()));
    let on_laptop = Connection::connect(&common::local(&laptop_server.socket), &laptop).await.expect("connect");
    join(&on_laptop, &laptop, &phone, &[]).await;
    let laptop_on_desk = paired(&desk, &laptop).await;
    Connection::connect(&remote(&desk), &phone).await.expect("the phone reaches the desk");

    forget(&laptop_server, &phone).await;
    Connection::connect(&remote(&desk), &phone).await.expect("the phone tells the desk");
    let own = laptop_server.server.device().id();
    let forgotten = || async {
        let listed = laptop.account.state().servers.iter().any(|server| server.id == own);
        let owner = connect(&laptop_server.socket, "owner").await;
        let trusted = owner.call(&PairingList {}).await.expect("pairing.list").accounts;
        !listed && trusted.iter().all(|paired| paired.account != laptop.account.account().id())
    };
    laptop_on_desk.sync_account(&laptop).await.expect("the laptop hears of the forget");
    assert!(forgotten().await, "the laptop's copy forgets its own server");
    for _ in 0..2 {
        on_laptop.sync_account(&laptop).await.expect("sync on this machine");
        laptop_on_desk.sync_account(&laptop).await.expect("sync on the desk");
        Connection::connect(&common::local(&laptop_server.socket), &laptop).await.expect("reconnect");
        assert!(forgotten().await, "no later sync lists or trusts it again");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_device_holding_an_invite_gets_its_removal_and_no_pairing() {
    let (_dir, running) = relayed_server().await;
    let (laptop, phone) = (identity("laptop", &DeviceKey::generate()), identity("phone", &DeviceKey::generate()));
    let on_laptop = Arc::new(Connection::connect(&common::local(&running.socket), &laptop).await.expect("connect"));
    join(&on_laptop, &laptop, &phone, &[]).await;
    let own = [("laptop".to_string(), Arc::clone(&on_laptop))];
    removal::remove(&laptop, phone.key().id(), &own).await.expect("the laptop removes the phone");

    let invite = offer(&running).await;
    let refused = servers::pair(&invite, &phone).await.expect_err("a removed device pairs nothing");
    assert!(format!("{refused:#}").contains("removed from its account"), "{refused:#}");
    servers::pair(&invite, &identity("desk", &DeviceKey::generate())).await.expect("the code stays unspent");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removal_another_account_signs_never_lands_and_a_device_hears_its_own_accounts() {
    let (_dir, running) = relayed_server().await;
    let [laptop, phone, guest] = ["laptop", "phone", "guest"].map(|name| identity(name, &DeviceKey::generate()));
    let on_laptop = Arc::new(Connection::connect(&common::local(&running.socket), &laptop).await.expect("connect"));
    join(&on_laptop, &laptop, &phone, &[]).await;
    let on_guest = paired(&running, &guest).await;

    let foreign = guest.account.append(Change::Remove { device: phone.key().id() }).expect("the guest signs it");
    on_guest.sync_account(&guest).await.expect("the guest delivers it");
    let account = guest.account.account().id();
    let holds = Holds { entries: Vec::new(), sets: Vec::new() };
    let sync = AccountSync { account, holds, entries: Vec::new(), settings: Settings::new(account) };
    let held = on_guest.call(&sync).await.expect("account.sync").holds.entries;
    assert!(!held.contains(&foreign.id()), "no account removes a device it never admitted");

    let own = [("laptop".to_string(), Arc::clone(&on_laptop))];
    assert_eq!(Servers::default().reachable(&phone).len(), 1, "the phone reaches the account's server");
    removal::remove(&laptop, phone.key().id(), &own).await.expect("the laptop removes the phone");
    let told = Connection::connect(&remote(&running), &phone).await.err().expect("the phone is out");
    let taken = phone.account.account().removal_of(&phone.key().id()).map(|removal| removal.by);
    assert_eq!(taken, Some(laptop.key().id()), "the phone hears its own account's removal: {told:#}");
    assert!(Servers::default().reachable(&phone).is_empty(), "a removed device keeps no servers");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_log_longer_than_one_reply_holds_up_no_removal_and_its_removed_writer_is_ignored_after() {
    let (_dir, running) = relayed_server().await;
    let [laptop, phone, tablet] = ["laptop", "phone", "tablet"].map(|name| identity(name, &DeviceKey::generate()));
    let on_laptop = Connection::connect(&common::local(&running.socket), &laptop).await.expect("connect");
    join(&on_laptop, &laptop, &phone, &[]).await;
    join(&on_laptop, &laptop, &tablet, &[]).await;
    for at in 0..300 {
        phone.account.append(Change::Name { name: format!("junk {at}") }).expect("append");
    }
    assert!(line(&phone.account.account()).len() > 1 << 20, "the flood outgrows one reply");
    Connection::connect(&remote(&running), &phone).await.expect("the flood syncs");
    Connection::connect(&remote(&running), &tablet).await.expect("the tablet takes the flood in parts");
    assert!(tablet.account.account().entries.len() > 300);

    removal::remove(&laptop, phone.key().id(), &[]).await.expect("remove");
    on_laptop.sync_account(&laptop).await.expect("the removal goes out before the flood comes in");
    assert!(laptop.account.account().entries.len() < 300, "the laptop ignores what the phone wrote once it is out");
    let refused = Connection::connect(&remote(&running), &phone).await.err().expect("the phone is out");
    assert!(format!("{refused:#}").contains("removed from its account"), "{refused:#}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_setting_one_device_of_an_account_sets_reads_the_same_on_another() {
    let (_dir, running) = relayed_server().await;
    let (laptop, phone) = (identity("laptop", &DeviceKey::generate()), identity("phone", &DeviceKey::generate()));
    let on_laptop = Connection::connect(&common::local(&running.socket), &laptop).await.expect("connect");
    join(&on_laptop, &laptop, &phone, &[]).await;
    let order = Setting::SectionOrder(vec!["willow".into(), "acme".into()]);
    phone.account.update_settings(|settings, key| settings.set(key, order)).expect("set");
    let _on_phone = Connection::connect(&remote(&running), &phone).await.expect("connecting syncs the settings");
    on_laptop.sync_account(&laptop).await.expect("sync");
    assert_eq!(laptop.account.settings().current().section_order, ["willow", "acme"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_paired_to_the_links_server_joins_through_it_and_no_other_account_writes_into_this_one() {
    let (_dir, running) = relayed_server().await;
    let [laptop, tablet, stranger] =
        ["laptop", "tablet", "stranger"].map(|name| identity(name, &DeviceKey::generate()));
    let on_laptop = Connection::connect(&common::local(&running.socket), &laptop).await.expect("connect");
    paired(&running, &tablet).await;
    let intruder = paired(&running, &stranger).await;

    let entries = laptop.account.account().entries.len();
    let account = laptop.account.account().id();
    let theirs = stranger.account.account().entries;
    let holds = Holds { entries: Vec::new(), sets: Vec::new() };
    let op = AccountSync { account, holds, entries: theirs, settings: Settings::new(account) };
    let written = intruder.call(&op).await;
    assert!(matches!(written, Err(CallError::Server(Error::Unpaired))), "{written:?}");
    let handed = intruder.call(&PairingTrust { account: laptop.account.account() }).await;
    assert!(matches!(handed, Err(CallError::Server(Error::InvalidArgs { .. }))), "{handed:?}");
    on_laptop.sync_account(&laptop).await.expect("sync");
    assert_eq!(laptop.account.account().entries.len(), entries, "the stranger's entry never reached the log");

    join(&on_laptop, &laptop, &tablet, &[]).await;
    assert!(laptop.account.state().is_member(&tablet.key().id()));
}
