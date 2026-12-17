//! What every client does with the pages its browser panels show, whichever engine draws them. Each kept page
//! reports each page it shows and each title it takes to its server, in the order its engine told them. Its engine
//! loads a file page, and a page on the loopback of a server on another machine, from a host of `page_hosts` through
//! this client's `Door`, and every client names the page by its own URL.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use octopus_client::door::{Behind, Door, Entrance, Lead};
use octopus_proto::ops::BrowserReport;
use octopus_proto::types::{BrowserId, web_page};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime, Url, Wry};
use tokio::sync::{mpsc, watch};
use ts_rs::TS;

use crate::hub::Hub;
use crate::page_hosts::{Host, PageHosts, Pages, is_loopback};
use crate::task_lists::TaskRef;
use crate::ui::Bounds;
use crate::webkit::Change;
use crate::{emit, lock};

pub const PAGED_EVENT: &str = "browser_paged";
pub const FAILED_EVENT: &str = "browser_failed";
pub const OPENED_EVENT: &str = "browser_opened";
pub const HELD_EVENT: &str = "browser_held";
pub const DOWNLOADED_EVENT: &str = "browser_downloaded";

/// The page a browser panel shows on this client, whenever it or its loading changes.
#[derive(Debug, Clone, PartialEq, Serialize, TS)]
pub struct Paged {
    /// The task's key.
    pub task: String,
    pub panel: BrowserId,
    pub url: String,
    pub loading: bool,
    pub back: bool,
    pub forward: bool,
    /// The port of the server's machine the page reaches through a tunnel, when it does.
    pub tunnel: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Serialize, TS)]
pub struct Failed {
    pub task: String,
    pub panel: BrowserId,
    pub url: String,
    pub error: String,
}

/// A page a browser panel's page opens in a new tab, selected or behind the selected one.
#[derive(Debug, Clone, PartialEq, Serialize, TS)]
pub struct Opened {
    pub task: String,
    pub panel: BrowserId,
    pub url: String,
    pub select: bool,
}

/// A link a finger holds in a browser panel's page, on an engine that shows no menu of its own for it.
#[derive(Debug, Clone, PartialEq, Serialize, TS)]
pub struct Held {
    pub task: String,
    pub panel: BrowserId,
    pub link: String,
}

/// A download a page started ended, as `file` in `folder`, named as the user finds them on this device.
#[derive(Debug, Clone, PartialEq, Serialize, TS)]
pub struct Downloaded {
    pub file: String,
    pub folder: String,
    pub success: bool,
}

/// The browser panel the UI shows, at its rect.
#[derive(Debug, Clone, PartialEq, Deserialize, TS)]
#[serde(deny_unknown_fields)]
pub struct OnScreen {
    pub at: TaskRef,
    pub panel: BrowserId,
    pub bounds: Bounds,
}

/// A browser panel anywhere in the client: `<server>/<task>/<panel>`.
pub fn panel_key(at: &TaskRef, panel: &BrowserId) -> String {
    format!("{}/{panel}", at.key())
}

struct Kept {
    at: TaskRef,
    panel: BrowserId,
    url: Option<Url>,
    title: String,
}

/// What becomes of a navigation a page's main frame heads out on.
pub enum Heading {
    Goes,
    /// The same page loads from this URL in its place.
    Instead(Url),
    Stays,
}

/// Leads a host of `hosts` to its server, and any other where this device would go. A phone's own loopback leads
/// nowhere: no page is there, and another app's server could pose as the door and ask for its password.
fn leading<R: Runtime>(app: AppHandle<R>, hosts: Arc<PageHosts>) -> Lead {
    Arc::new(move |name, port| {
        let (app, hosts) = (app.clone(), Arc::clone(&hosts));
        Box::pin(async move {
            if let Some(Host { server, pages }) = hosts.named(&name) {
                let hub = Arc::clone(app.state::<Arc<Hub>>().inner());
                let connection = hub.connected(&server).await?;
                return Ok(match pages {
                    Pages::Ports => Behind::Port(connection, port),
                    Pages::Files(root) => Behind::Files(connection, root),
                });
            }
            let own = name.parse::<IpAddr>().map_or(name == "localhost", |address| address.is_loopback());
            if PageHosts::is_under_localhost(&name) || (own && cfg!(mobile)) {
                return Err(format!("no page is at {name}:{port}"));
            }
            Ok(Behind::Beyond)
        })
    })
}

pub struct BrowserPages<R: Runtime = Wry> {
    app: AppHandle<R>,
    kept: Mutex<HashMap<String, Kept>>,
    hosts: Arc<PageHosts>,
    door: Door,
    reports: mpsc::UnboundedSender<(TaskRef, BrowserReport)>,
}

impl<R: Runtime> BrowserPages<R> {
    pub fn new(app: AppHandle<R>) -> std::io::Result<Self> {
        let hosts = Arc::new(PageHosts::default());
        let door = tauri::async_runtime::block_on(Door::open(leading(app.clone(), Arc::clone(&hosts))))?;
        let (reports, mut told) = mpsc::unbounded_channel::<(TaskRef, BrowserReport)>();
        let reporting = app.clone();
        tauri::async_runtime::spawn(async move {
            while let Some((at, report)) = told.recv().await {
                let hub = Arc::clone(reporting.state::<Arc<Hub>>().inner());
                if let Err(error) = hub.call(&at.server, &report).await {
                    eprintln!("octopus app: report the page of a browser panel of {}: {error}", at.key());
                }
            }
        });
        Ok(Self { app, kept: Mutex::default(), hosts, door, reports })
    }

    fn hub(&self) -> Arc<Hub> {
        Arc::clone(self.app.state::<Arc<Hub>>().inner())
    }

    /// How this client's webviews get in at the door, now and each time it moves.
    pub fn entrance(&self) -> watch::Receiver<Entrance> {
        self.door.entrance()
    }

    /// For a client the OS lets run again after freezing it, which may have closed the door.
    pub async fn resume(&self) {
        self.door.knock().await;
    }

    /// The page a URL the engine loaded stands for, as every client names it.
    pub fn page_of(&self, loaded: &str) -> Option<Url> {
        Url::parse(loaded).ok().map(|loaded| self.hosts.page_of(&loaded).0)
    }

    pub fn panel_of(&self, key: &str) -> Option<(TaskRef, BrowserId)> {
        lock(&self.kept).get(key).map(|kept| (kept.at.clone(), kept.panel.clone()))
    }

    /// Keeps the panel's page, and gives its key and the URL its engine loads.
    pub fn load(&self, at: &TaskRef, panel: &BrowserId, url: &str) -> Result<(String, Url), String> {
        let key = panel_key(at, panel);
        let loaded = self.loaded_from(&at.server, &web_page(url)?)?;
        lock(&self.kept).entry(key.clone()).or_insert_with(|| Kept {
            at: at.clone(),
            panel: panel.clone(),
            url: None,
            title: String::new(),
        });
        Ok((key, loaded))
    }

    fn loaded_from(&self, server: &str, page: &Url) -> Result<Url, String> {
        self.hosts.loaded_from(server, self.hub().id_elsewhere(server), page)
    }

    pub fn forget(&self, key: &str) {
        lock(&self.kept).remove(key);
    }

    /// Whether the panel's page may lead to `page`: a file page is reached from another file page alone, since it reads
    /// the files beside it.
    fn leads(&self, key: &str, page: &Url) -> bool {
        let kept = lock(&self.kept);
        let from = kept.get(key).and_then(|kept| kept.url.as_ref());
        page.scheme() != "file" || from.is_some_and(|from| from.scheme() == "file")
    }

    /// What becomes of the navigation of the panel's page to `page`: one to the loopback of a server on another machine
    /// loads from that server's host.
    pub fn heading(&self, key: &str, page: &Url) -> Heading {
        let Some((at, _)) = self.panel_of(key).filter(|_| self.leads(key, page)) else { return Heading::Stays };
        match self.loaded_from(&at.server, page) {
            Ok(loaded) if is_loopback(page) && loaded != *page => Heading::Instead(loaded),
            _ => Heading::Goes,
        }
    }

    /// What the engine tells of the panel's page, in the order it tells it. A download outlives its panel, so its
    /// note goes out once the panel is gone too.
    pub fn changed(&self, key: &str, change: Change) {
        let app = &self.app;
        match (change, self.panel_of(key)) {
            (Change::Downloaded { file, folder, success }, _) => {
                emit(app, DOWNLOADED_EVENT, Downloaded { file, folder, success });
            }
            (_, None) => {}
            (Change::Seen { url, loading, back, forward }, Some((at, panel))) => {
                let loaded = url.and_then(|url| Url::parse(&url).ok()).filter(|url| url.scheme() != "about");
                let (page, tunnel) = loaded.map(|loaded| self.hosts.page_of(&loaded)).unzip();
                let tunnel = tunnel.flatten();
                if let Some(kept) = lock(&self.kept).get_mut(key) {
                    kept.url.clone_from(&page);
                }
                if !loading && page.is_some() {
                    self.report(key);
                }
                let url = page.map(String::from).unwrap_or_default();
                emit(app, PAGED_EVENT, Paged { task: at.key(), panel, url, loading, back, forward, tunnel });
            }
            (Change::Titled(title), Some(_)) => {
                if let Some(kept) = lock(&self.kept).get_mut(key) {
                    kept.title = title;
                }
                self.report(key);
            }
            (Change::Failed { url, error }, Some((at, panel))) => {
                let loaded = Url::parse(&url).ok();
                let address = loaded.as_ref().and_then(|loaded| loaded.host_str().zip(loaded.port_or_known_default()));
                let error = address.and_then(|(host, port)| self.door.why_unreached(host, port)).unwrap_or(error);
                let url = loaded.map_or(url, |loaded| self.hosts.page_of(&loaded).0.into());
                emit(app, FAILED_EVENT, Failed { task: at.key(), panel, url, error });
            }
            (Change::Opened { url, select }, Some((at, panel))) => {
                if let Some(url) = self.page_of(&url).filter(|page| self.leads(key, page)) {
                    emit(app, OPENED_EVENT, Opened { task: at.key(), panel, url: url.into(), select });
                }
            }
            (Change::Held { link }, Some((at, panel))) => {
                if let Some(link) = self.page_of(&link).filter(|page| self.leads(key, page)) {
                    emit(app, HELD_EVENT, Held { task: at.key(), panel, link: link.into() });
                }
            }
        }
    }

    fn report(&self, key: &str) {
        let (at, report) = {
            let kept = lock(&self.kept);
            let Some(Kept { at, panel, url: Some(url), title }) = kept.get(key) else { return };
            let report = BrowserReport {
                task: at.task.clone(),
                panel: panel.clone(),
                url: url.to_string(),
                title: title.clone(),
            };
            (at.clone(), report)
        };
        self.reports.send((at, report)).expect("the reporter runs for as long as the app");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use octopus_proto::types::{BrowserId, TaskId};
    use tauri::{Listener, Url};

    use super::{BrowserPages, DOWNLOADED_EVENT, FAILED_EVENT, Heading, Kept, OPENED_EVENT};
    use crate::lock;
    use crate::task_lists::TaskRef;
    use crate::webkit::Change;

    #[test]
    fn a_download_tells_of_itself_once_its_panel_is_gone_and_a_page_change_does_not() {
        let app = tauri::test::mock_app();
        let pages = BrowserPages::new(app.handle().clone()).expect("open the door");
        let heard = Arc::new(Mutex::new(Vec::new()));
        for event in [DOWNLOADED_EVENT, FAILED_EVENT] {
            let hearing = Arc::clone(&heard);
            app.listen_any(event, move |told| lock(&hearing).push(told.payload().to_string()));
        }
        let gone = "server/tsk_gone/brw_gone";
        let downloaded = Change::Downloaded { file: "a.zip".into(), folder: "Downloads".into(), success: true };
        pages.changed(gone, downloaded);
        let failed = Change::Failed { url: "https://a.test/".into(), error: "gone".into() };
        pages.changed(gone, failed);
        assert_eq!(*lock(&heard), [r#"{"file":"a.zip","folder":"Downloads","success":true}"#]);
    }

    #[test]
    fn only_a_file_page_leads_to_a_file_page() {
        let app = tauri::test::mock_app();
        let pages = BrowserPages::new(app.handle().clone()).expect("open the door");
        let opened = Arc::new(Mutex::new(Vec::new()));
        let hearing = Arc::clone(&opened);
        app.listen_any(OPENED_EVENT, move |told| lock(&hearing).push(told.payload().to_string()));
        for (key, showing) in [("web", "https://a.test/"), ("file", "file:///site/index.html")] {
            let at = TaskRef { server: "server".into(), task: TaskId::random() };
            let url = Some(Url::parse(showing).expect("a URL"));
            lock(&pages.kept).insert(key.into(), Kept { at, panel: BrowserId::random(), url, title: String::new() });
        }
        let file = Url::parse("file:///site/secret.html").expect("a URL");
        assert!(matches!(pages.heading("web", &file), Heading::Stays));
        pages.changed("web", Change::Opened { url: file.to_string(), select: true });
        assert_eq!(*lock(&opened), Vec::<String>::new(), "a web page opened a file page");
        pages.changed("file", Change::Opened { url: file.to_string(), select: true });
        assert!(lock(&opened).iter().any(|told| told.contains("secret.html")), "{opened:?}");
    }
}
