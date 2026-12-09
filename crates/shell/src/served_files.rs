//! The Files tab loads a task's files from `octopus-file://<root>/<path>`, where each task's directory is a root with a
//! random name this client keeps for as long as it runs. They go to the UI's own webviews alone, which may read them
//! across origins. Android's webviews give a custom scheme no origin, so there a root is a path under
//! `octopus-file.localhost`, which wry hands this client as `octopus-file://localhost/<root>/<path>`. This client answers
//! each request with the bytes the task's server reads at `<path>` under the root, which the server keeps the path
//! inside: the range a `Range` header asks for, so a video plays and seeks, or else the whole file.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use octopus_client::CallError;
use octopus_client::door::{content_type, range};
use octopus_proto::Error;
use octopus_proto::types::{ReadDir, Stream};
use percent_encoding::percent_decode_str;
use tauri::http::{Method, Request, Response, StatusCode, header};
use tauri::{Manager, Url, Wry};
use tokio::io::AsyncReadExt;

use crate::hub::Hub;
use crate::lock;
use crate::task_lists::TaskRef;

const SCHEME: &str = "octopus-file";
const ROOT_BYTES: usize = 16;

const ANDROID: bool = cfg!(target_os = "android");

/// The origin the app's own UI loads from.
const UI_ORIGIN: &str = if ANDROID { "http://tauri.localhost" } else { "tauri://localhost" };

/// The label of the window and of the UI's base webview, as `tauri.conf.json` declares them.
pub const BASE_WEBVIEW: &str = "main";
/// The label of the desktop's float layer, the UI's other webview.
pub const FLOAT_WEBVIEW: &str = "float";
const UI_WEBVIEWS: [&str; 2] = [BASE_WEBVIEW, FLOAT_WEBVIEW];

/// The tasks whose directories this client has served files from, by the name of their root.
#[derive(Default)]
pub struct ServedFiles(Mutex<HashMap<String, TaskRef>>);

impl ServedFiles {
    /// The URL a task's files load under, each at its path, percent-encoded, after a `/`.
    pub fn task(&self, at: TaskRef) -> String {
        let mut roots = lock(&self.0);
        let name = match roots.iter().find(|(_, known)| **known == at) {
            Some((name, _)) => name.clone(),
            None => {
                let mut bytes = [0u8; ROOT_BYTES];
                getrandom::fill(&mut bytes).expect("the OS gives random bytes");
                let name: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
                roots.insert(name.clone(), at);
                name
            }
        };
        if ANDROID { format!("http://{SCHEME}.localhost/{name}") } else { format!("{SCHEME}://{name}") }
    }

    /// The task `loaded` is a file of, and its path under the task's directory.
    fn served(&self, loaded: &Url) -> Option<(TaskRef, String)> {
        let (name, path) = named(loaded, ANDROID)?;
        let root = lock(&self.0).get(name)?.clone();
        Some((root, percent_decode_str(path).decode_utf8().ok()?.into_owned()))
    }

    async fn answer(
        &self,
        hub: &Hub,
        asker: &str,
        loaded: &Url,
        method: &Method,
        range: Option<&str>,
    ) -> Response<Vec<u8>> {
        let Some((root, path)) = self.served(loaded).filter(|_| UI_WEBVIEWS.contains(&asker)) else {
            return respond(StatusCode::NOT_FOUND, format!("no root at {loaded}"));
        };
        readable(if method == Method::OPTIONS {
            Response::builder().status(StatusCode::NO_CONTENT).body(Vec::new()).expect("a status makes a response")
        } else {
            read(hub, &root, path, range).await
        })
    }
}

/// The name of the root `loaded` is a file of, and its path under the root.
fn named(loaded: &Url, android: bool) -> Option<(&str, &str)> {
    let path = loaded.path().strip_prefix('/')?;
    match (loaded.scheme(), loaded.host_str()?) {
        (SCHEME, "localhost") if android => path.split_once('/'),
        (SCHEME, root) if !android => Some((root, path)),
        _ => None,
    }
}

/// Lets the app's own UI read the reply across origins.
fn readable(mut reply: Response<Vec<u8>>) -> Response<Vec<u8>> {
    let headers = reply.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, header::HeaderValue::from_static(UI_ORIGIN));
    headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, header::HeaderValue::from_static("range"));
    let exposed = header::HeaderValue::from_static("content-range, accept-ranges");
    headers.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, exposed);
    reply
}

/// The bytes of `path` under `root` that a request's `Range` header asks for, the whole file without one.
async fn read(hub: &Hub, root: &TaskRef, path: String, asked: Option<&str>) -> Response<Vec<u8>> {
    let wanted = asked.and_then(wanted);
    let (start, len) = wanted.unwrap_or((0, Stream::TO_END));
    let read = match hub.connected(&root.server).await {
        Ok(connection) => {
            connection.read(ReadDir::Task(root.task.clone()), path.clone(), start, len).await.map_err(|error| {
                let status = match &error {
                    CallError::Server(Error::NotFound { .. }) => StatusCode::NOT_FOUND,
                    CallError::Server(Error::InvalidArgs { .. }) => StatusCode::FORBIDDEN,
                    CallError::Transport(_) | CallError::Server(_) => StatusCode::BAD_GATEWAY,
                };
                (status, hub.failure(&root.server, error))
            })
        }
        Err(unreachable) => Err((StatusCode::BAD_GATEWAY, unreachable)),
    };
    let (size, mut stream) = match read {
        Ok(read) => read,
        Err((status, problem)) => return respond(status, problem),
    };
    let mut bytes = Vec::new();
    if let Err(error) = stream.read_to_end(&mut bytes).await {
        return respond(StatusCode::BAD_GATEWAY, format!("read {path}: {error}"));
    }
    let (status, range) = match (wanted, bytes.len() as u64) {
        (None, _) => (StatusCode::OK, None),
        (Some(_), 0) => (StatusCode::RANGE_NOT_SATISFIABLE, Some(format!("bytes */{size}"))),
        (Some(_), sent) => (StatusCode::PARTIAL_CONTENT, Some(format!("bytes {start}-{}/{size}", start + sent - 1))),
    };
    let mut reply = response(status, content_type(&path)).header(header::ACCEPT_RANGES, "bytes");
    if let Some(range) = range {
        reply = reply.header(header::CONTENT_RANGE, range);
    }
    reply.body(bytes).expect("a status, its headers and a body make a response")
}

/// The most bytes one ranged reply carries; the webview asks again for the rest.
const RANGE_BYTES: u64 = 2 << 20;

/// The first byte and the byte count a `Range` header asks for, at most `RANGE_BYTES`.
fn wanted(header: &str) -> Option<(u64, u64)> {
    range(header).map(|(start, len)| (start, len.min(RANGE_BYTES)))
}

fn response(status: StatusCode, kind: &str) -> tauri::http::response::Builder {
    Response::builder().status(status).header(header::CONTENT_TYPE, kind).header(header::CACHE_CONTROL, "no-store")
}

fn respond(status: StatusCode, problem: String) -> Response<Vec<u8>> {
    response(status, "text/plain").body(problem.into_bytes()).expect("a status, two headers and a body make a response")
}

/// Answers the webviews' `octopus-file` requests.
pub fn protocol(builder: tauri::plugin::Builder<Wry>) -> tauri::plugin::Builder<Wry> {
    #[cfg(target_os = "linux")]
    let builder = builder.on_webview_ready(cross_origin);
    builder.register_asynchronous_uri_scheme_protocol(SCHEME, |context, request: Request<Vec<u8>>, responder| {
        let app = context.app_handle();
        let asker = context.webview_label().to_owned();
        let hub = Arc::clone(app.state::<Arc<Hub>>().inner());
        let served = Arc::clone(app.state::<Arc<ServedFiles>>().inner());
        let loaded = Url::parse(&request.uri().to_string());
        let method = request.method().clone();
        let range = request.headers().get(header::RANGE).and_then(|range| range.to_str().ok()).map(str::to_owned);
        tauri::async_runtime::spawn(async move {
            responder.respond(match loaded {
                Ok(loaded) => served.answer(&hub, &asker, &loaded, &method, range.as_deref()).await,
                Err(error) => respond(StatusCode::BAD_REQUEST, error.to_string()),
            });
        });
    })
}

/// WebKitGTK lets a page read a custom scheme's replies across origins only once the scheme is marked for it.
#[cfg(target_os = "linux")]
fn cross_origin(webview: tauri::Webview<Wry>) {
    if let Err(error) = webview.with_webview(|shown| {
        use webkit2gtk::{SecurityManagerExt, WebContextExt, WebViewExt};
        if let Some(security) = shown.inner().context().and_then(|context| context.security_manager()) {
            security.register_uri_scheme_as_cors_enabled(SCHEME);
        }
    }) {
        eprintln!("octopus app: {}: {error}", webview.label());
    }
}

#[cfg(test)]
mod tests {
    use octopus_proto::types::TaskId;

    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).expect("a URL")
    }

    #[test]
    fn a_ranged_reply_is_bounded() {
        assert_eq!(wanted("bytes=0-1"), Some((0, 2)));
        assert_eq!(wanted("bytes=100-"), Some((100, RANGE_BYTES)));
    }

    #[test]
    fn a_tasks_directory_is_a_root_of_its_own() {
        let served = ServedFiles::default();
        let at = |server: &str| TaskRef { server: server.to_string(), task: TaskId("tsk_1".into()) };
        let directory = served.task(at("mac mini"));
        assert_eq!(served.task(at("mac mini")), directory, "one task, one root");
        assert_ne!(served.task(at("laptop")), directory, "another server's task of the same id");
        let plan = served.served(&url(&format!("{directory}/docs/my%20plan.pdf"))).expect("the task's directory");
        assert_eq!(plan, (at("mac mini"), "docs/my plan.pdf".to_string()));
        let guessed = url(&format!("{SCHEME}://{}/plan.pdf", "0".repeat(2 * ROOT_BYTES)));
        assert_eq!(served.served(&guessed), None, "a root this client never gave names nothing");
    }

    #[test]
    fn android_names_a_root_by_the_path_wry_hands_over() {
        let on_android = |text: &str| named(&url(text), true).map(|(root, path)| format!("{root} {path}"));
        assert_eq!(on_android("octopus-file://localhost/ab12/docs/plan.md").as_deref(), Some("ab12 docs/plan.md"));
        assert_eq!(on_android("http://example.com/ab12/plan.md"), None);
    }
}
