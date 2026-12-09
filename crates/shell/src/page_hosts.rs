//! The hosts under `localhost` a browser panel's engine loads a server's pages from, which lead through this client's
//! `Door` and nowhere else. A server on another machine has one host, named by its key, whose ports are the ports on its
//! machine: its `localhost:3000` loads from `<key>.localhost:3000`, so two servers' pages on one port share nothing. A
//! file page's root, the directory of the file a page loads from, has a host named at random for as long as this client
//! runs, so a page shares its origin with its own root's files alone and names no root it was not loaded from.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use octopus_proto::device::PublicKey;
use percent_encoding::percent_decode_str;
use tauri::Url;

use crate::lock;

const UNDER: &str = ".localhost";
const ROOT_BYTES: usize = 16;
/// As much of a server's key as tells it from every other, within the 63 characters of a host's label.
const KEY_CHARS: usize = 32;

/// What a host's pages are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pages {
    /// Those of the ports on the server's machine.
    Ports,
    /// The files under this directory on the server's machine.
    Files(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Host {
    pub server: String,
    pub pages: Pages,
}

#[derive(Default)]
pub(crate) struct PageHosts(Mutex<HashMap<String, Host>>);

/// Whether the URL's host is the loopback of whichever machine reads it.
pub(crate) fn is_loopback(page: &Url) -> bool {
    match page.host() {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

impl PageHosts {
    /// Where an engine loads `page` of `server` from, whose key is `elsewhere` when it runs on another machine.
    pub fn loaded_from(&self, server: &str, elsewhere: Option<PublicKey>, page: &Url) -> Result<Url, String> {
        if page.scheme() == "file" {
            let file = page.to_file_path().map_err(|()| format!("{page} names no absolute path"))?;
            let root = file.parent().ok_or_else(|| format!("{page} names no file"))?.display().to_string();
            let name = page.path_segments().and_then(Iterator::last).unwrap_or_default();
            let host = self.root(Host { server: server.to_string(), pages: Pages::Files(root) });
            let mut loaded = Url::parse(&format!("http://{host}{UNDER}/{name}")).map_err(|error| error.to_string())?;
            loaded.set_query(page.query());
            loaded.set_fragment(page.fragment());
            return Ok(loaded);
        }
        let mut loaded = page.clone();
        if let Some(key) = elsewhere.filter(|_| is_loopback(page)) {
            let host = key.hex()[..KEY_CHARS].to_string();
            loaded.set_host(Some(&format!("{host}{UNDER}"))).map_err(|error| error.to_string())?;
            lock(&self.0).insert(host, Host { server: server.to_string(), pages: Pages::Ports });
        }
        Ok(loaded)
    }

    fn root(&self, root: Host) -> String {
        let mut hosts = lock(&self.0);
        if let Some((name, _)) = hosts.iter().find(|(_, known)| **known == root) {
            return name.clone();
        }
        let mut bytes = [0u8; ROOT_BYTES];
        getrandom::fill(&mut bytes).expect("the OS gives random bytes");
        let name: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        hosts.insert(name.clone(), root);
        name
    }

    /// What the host `name` stands for, `None` for a host that is none of these.
    pub fn named(&self, name: &str) -> Option<Host> {
        lock(&self.0).get(name.strip_suffix(UNDER)?).cloned()
    }

    /// Whether `name` is under `localhost`, where no host beyond this client is.
    pub fn is_under_localhost(name: &str) -> bool {
        name.ends_with(UNDER)
    }

    /// The page an engine shows at `loaded`, as every client names it, and the port on the server's machine it reaches.
    pub fn page_of(&self, loaded: &Url) -> (Url, Option<u16>) {
        let mut page = loaded.clone();
        match loaded.host_str().and_then(|host| self.named(host)).map(|host| host.pages) {
            Some(Pages::Ports) => {
                page.set_host(Some("localhost")).expect("a web page's host can change");
                (page, loaded.port_or_known_default())
            }
            Some(Pages::Files(root)) => {
                let path = percent_decode_str(loaded.path().trim_start_matches('/')).decode_utf8_lossy();
                page = Url::from_file_path(PathBuf::from(root).join(&*path)).expect("a root is an absolute path");
                page.set_query(loaded.query());
                page.set_fragment(loaded.fragment());
                (page, None)
            }
            None => (page, None),
        }
    }
}

#[cfg(test)]
mod tests {
    use octopus_proto::device::DeviceKey;

    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).expect("a URL")
    }

    #[test]
    fn a_file_page_shares_its_host_with_its_own_root_alone_and_reads_back_as_its_file_url() {
        let hosts = PageHosts::default();
        let page = url("file:///tmp/my%20site/index.html?tab=2#top");
        let loaded = hosts.loaded_from("mac mini", None, &page).expect("a file page");
        assert_eq!(hosts.page_of(&loaded), (page, None));
        let style = loaded.join("sub%20dir/../style.css").expect("a URL");
        assert_eq!(hosts.page_of(&style).0.as_str(), "file:///tmp/my%20site/style.css");
        let host = |server: &str, page: &str| {
            let loaded = hosts.loaded_from(server, None, &url(page)).expect("a file page");
            loaded.host_str().expect("a host").to_string()
        };
        let site = host("mac mini", "file:///tmp/site/index.html");
        assert_eq!(host("mac mini", "file:///tmp/site/other.html"), site, "one root, one host");
        assert_ne!(host("mac mini", "file:///tmp/site/sub/page.html"), site, "a deeper root is a root of its own");
        assert_ne!(host("laptop", "file:///tmp/site/index.html"), site, "another server's same directory");
        assert_eq!(hosts.named(&format!("{}{UNDER}", "0".repeat(2 * ROOT_BYTES))), None, "a host never given");
    }

    #[test]
    fn a_servers_localhost_loads_from_a_host_of_its_own_and_reads_back_as_localhost() {
        let hosts = PageHosts::default();
        let [mini, laptop] = [(); 2].map(|()| DeviceKey::generate().public());
        let page = url("http://localhost:3000/a?b#c");
        let on_mini = hosts.loaded_from("mac mini", Some(mini), &page).expect("a page");
        let on_laptop = hosts.loaded_from("laptop", Some(laptop), &page).expect("a page");
        assert_ne!(on_mini.host_str(), on_laptop.host_str(), "one port on two servers");
        for loaded in [&on_mini, &on_laptop] {
            assert_eq!(hosts.page_of(loaded), (page.clone(), Some(3000)));
        }
        let named = hosts.named(on_mini.host_str().expect("a host"));
        assert_eq!(named, Some(Host { server: "mac mini".into(), pages: Pages::Ports }));
        for same in ["http://127.0.0.1:3000/", "http://[::1]:3000/"] {
            let loaded = hosts.loaded_from("laptop", Some(laptop), &url(same)).expect("a page");
            assert_eq!(loaded.host_str(), on_laptop.host_str(), "{same}");
        }
        for as_it_is in ["https://example.com/", "http://localhost.example.com/"] {
            assert_eq!(hosts.loaded_from("laptop", Some(laptop), &url(as_it_is)), Ok(url(as_it_is)));
        }
        assert_eq!(hosts.loaded_from("here", None, &page), Ok(page), "this machine's own port");
    }
}
