use futures::{
    FutureExt as _, StreamExt,
    channel::{mpsc, oneshot},
    future::Shared,
};
use gpui::{BackgroundExecutor, FutureExt as _};
use i18n::t;
use serde::Serialize;
use serde_json::{Value, json};
use smol::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use util::{
    ResultExt as _,
    command::{Stdio, new_command},
};
use zeroize::Zeroizing;

const VERSION: u64 = 3;
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(330);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
#[cfg(not(windows))]
pub(super) const EXECUTABLE_NAME: &str = "wu-plus-subversion-provider";
#[cfg(windows)]
pub(super) const EXECUTABLE_NAME: &str = "wu-plus-subversion-provider.exe";

#[cfg(not(test))]
pub(super) fn bundled_executable(_cx: &gpui::App) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let executable = _cx.path_for_auxiliary_executable(EXECUTABLE_NAME).ok()?;
    #[cfg(not(target_os = "macos"))]
    let executable = std::env::current_exe()
        .ok()?
        .with_file_name(EXECUTABLE_NAME);
    executable.is_file().then_some(executable)
}

#[cfg(test)]
pub(super) fn bundled_executable(_cx: &gpui::App) -> Option<PathBuf> {
    // The GPUI test platform does not load an application bundle.
    None
}

pub(super) fn development_executable(extension_dir: &Path) -> Result<PathBuf, Error> {
    let canonical = |path: &Path| {
        path.canonicalize()
            .map_err(|error| Error::transport(error.to_string()))
    };
    let extension_dir = canonical(extension_dir)?;
    let executable = canonical(&extension_dir.join("bin").join(EXECUTABLE_NAME))?;
    if !executable.starts_with(&extension_dir) {
        return Err(Error::transport(
            t!("The SVN provider executable points outside the installed extension.").to_string(),
        ));
    }
    Ok(executable)
}

#[derive(Clone, Debug)]
pub(super) struct Error {
    pub kind: String,
    pub message: String,
}

impl Error {
    fn transport(message: impl Into<String>) -> Self {
        Self {
            kind: "transport".into(),
            message: message.into(),
        }
    }

    fn closed() -> Self {
        Self::transport(t!("The SVN provider connection was closed.").to_string())
    }
}

type Reply = Result<Value, Error>;

struct Session {
    pending: HashMap<u64, oneshot::Sender<Reply>>,
    shutdown: Option<oneshot::Sender<()>>,
}

#[derive(Serialize)]
struct Request<'a, Params> {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    method: &'a str,
    params: Params,
}

#[derive(Serialize)]
struct RequestParams<'a> {
    #[serde(flatten)]
    value: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    auth: Option<&'a super::Credentials>,
}

pub(super) struct Client {
    outgoing: mpsc::UnboundedSender<Zeroizing<Vec<u8>>>,
    session: Arc<Mutex<Session>>,
    disconnected: Shared<oneshot::Receiver<()>>,
    executor: BackgroundExecutor,
    next: AtomicU64,
}

impl Client {
    pub(super) async fn connect(
        executable: &Path,
        executor: BackgroundExecutor,
    ) -> Result<Arc<Self>, Error> {
        let client = Self::start(executable, executor)?;
        let result = client
            .request(client.next_id(), "initialize", json!({}))
            .await?;
        if result["protocol_version"].as_u64() != Some(VERSION) {
            return Err(Error {
                kind: "protocol".into(),
                message: t!("SVN plugin protocol is incompatible.").to_string(),
            });
        }
        Ok(client)
    }

    fn start(executable: &Path, executor: BackgroundExecutor) -> Result<Arc<Self>, Error> {
        let mut child = new_command(executable)
            // A development extension may live in a macOS-protected folder.
            // Relaunching the IDE does not carry transient folder access.
            .current_dir(paths::data_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| Error::transport(error.to_string()))?;
        let mut stdin = child.stdin.take().ok_or_else(Error::closed)?;
        let stdout = child.stdout.take().ok_or_else(Error::closed)?;
        let stderr = child.stderr.take().ok_or_else(Error::closed)?;
        let (shutdown, disconnected) = oneshot::channel();
        let disconnected = disconnected.shared();
        let session = Arc::new(Mutex::new(Session {
            pending: HashMap::new(),
            shutdown: Some(shutdown),
        }));
        let (outgoing, mut outgoing_rx) = mpsc::unbounded::<Zeroizing<Vec<u8>>>();
        let writer_session = session.clone();
        let writer = smol::spawn(async move {
            while let Some(message) = outgoing_rx.next().await {
                if let Err(error) = stdin.write_all(&message).await {
                    log::debug!("Unable to write to the SVN provider: {error}");
                    break;
                }
            }
            close_session(&writer_session);
        });
        let reader_session = session.clone();
        let reader = smol::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Some(line) = lines.next().await {
                let Some(line) = line.log_err() else { break };
                let Ok(mut response) = serde_json::from_str::<Value>(&line) else {
                    log::debug!("The SVN provider sent invalid JSON.");
                    continue;
                };
                let Some(id) = response["id"].as_u64() else {
                    continue;
                };
                let send = reader_session
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pending
                    .remove(&id);
                if let Some(send) = send {
                    let result = if let Some(error) = response.get("error") {
                        Err(Error {
                            kind: error["data"]["kind"].as_str().unwrap_or("provider").into(),
                            message: error["message"]
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| t!("The SVN provider failed.").to_string()),
                        })
                    } else {
                        response.get_mut("result").map(Value::take).ok_or_else(|| {
                            Error::transport(t!("Invalid SVN provider reply.").to_string())
                        })
                    };
                    if send.send(result).is_err() {
                        log::trace!("SVN request {id} ended before its reply arrived.");
                    }
                }
            }
            close_session(&reader_session);
        });
        let diagnostics = smol::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Some(line) = lines.next().await {
                let Some(line) = line.log_err() else { break };
                log::warn!("SVN provider: {line}");
            }
        });
        smol::spawn({
            let executor = executor.clone();
            let disconnected = disconnected.clone();
            async move {
                if disconnected.await.is_err() {
                    log::debug!("The SVN provider closed without a shutdown signal.");
                }
                // Closing stdin cancels all provider work before a forced shutdown can interrupt cleanup.
                writer.cancel().await;
                let status = child.status().with_timeout(SHUTDOWN_GRACE, &executor).await;
                let status = match status {
                    Ok(status) => status,
                    Err(_) => {
                        log::warn!("The SVN provider did not shut down in time. Terminating it.");
                        if let Err(error) = child.kill()
                            && !matches!(child.try_status(), Ok(Some(_)))
                        {
                            log::warn!("Unable to terminate the SVN provider: {error}");
                            return;
                        }
                        child.status().await
                    }
                };
                if let Some(status) = status.log_err()
                    && !status.success()
                {
                    log::warn!("The SVN provider exited with {status}.");
                }
                reader.cancel().await;
                if diagnostics
                    .with_timeout(SHUTDOWN_GRACE, &executor)
                    .await
                    .is_err()
                {
                    log::trace!("The SVN provider diagnostics pipe remained open after shutdown.");
                }
            }
        })
        .detach();
        Ok(Arc::new(Self {
            outgoing,
            session,
            disconnected,
            executor,
            next: AtomicU64::new(1),
        }))
    }

    pub(super) fn is_connected(&self) -> bool {
        self.session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shutdown
            .is_some()
    }

    pub(super) fn disconnected(&self) -> Shared<oneshot::Receiver<()>> {
        self.disconnected.clone()
    }

    pub fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    fn send(&self, id: Option<u64>, method: &str, params: impl Serialize) -> Result<(), Error> {
        let mut message = Zeroizing::new(Vec::new());
        let request = Request {
            jsonrpc: "2.0",
            id,
            method,
            params,
        };
        serde_json::to_writer(&mut *message, &request)
            .map_err(|error| Error::transport(error.to_string()))?;
        message.push(b'\n');
        self.outgoing
            .unbounded_send(message)
            .map_err(|_| Error::closed())
    }

    pub async fn request(&self, id: u64, method: &str, params: Value) -> Reply {
        self.request_with_credentials(id, method, params, None)
            .await
    }

    pub(super) async fn request_with_credentials(
        &self,
        id: u64,
        method: &str,
        params: Value,
        credentials: Option<&super::Credentials>,
    ) -> Reply {
        let (send, receive) = oneshot::channel();
        {
            let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
            if session.shutdown.is_none() || session.pending.contains_key(&id) {
                return Err(Error::closed());
            }
            session.pending.insert(id, send);
        }
        let mut request = PendingRequest {
            client: self,
            id,
            sent: false,
        };
        self.send(
            Some(id),
            method,
            RequestParams {
                value: params,
                auth: credentials,
            },
        )?;
        request.sent = true;
        let timeout = if method == "initialize" {
            INITIALIZE_TIMEOUT
        } else {
            REQUEST_TIMEOUT
        };
        if let Ok(reply) = receive.with_timeout(timeout, &self.executor).await {
            return reply.map_err(|_| Error::closed())?;
        }
        drop(request);
        close_session(&self.session);
        Err(Error::transport(
            t!("The SVN provider did not respond in time.").to_string(),
        ))
    }

    pub fn cancel(&self, id: u64) {
        if let Err(error) = self.send(None, "$/cancelRequest", json!({"id":id})) {
            log::trace!("Unable to cancel SVN request {id}: {}", error.message);
        }
    }
}

struct PendingRequest<'a> {
    client: &'a Client,
    id: u64,
    sent: bool,
}

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        let pending = self
            .client
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .remove(&self.id);
        if pending.is_some() && self.sent {
            self.client.cancel(self.id);
        }
    }
}

fn close_session(session: &Mutex<Session>) {
    let (shutdown, pending) = {
        let mut session = session.lock().unwrap_or_else(PoisonError::into_inner);
        (
            session.shutdown.take(),
            std::mem::take(&mut session.pending),
        )
    };
    let Some(shutdown) = shutdown else { return };
    if shutdown.send(()).is_err() {
        log::trace!("The SVN provider supervisor already stopped.");
    }
    let error = Error::closed();
    for (id, sender) in pending {
        if sender.send(Err(error.clone())).is_err() {
            log::trace!("SVN request {id} already ended before disconnect.");
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        close_session(&self.session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    fn test_client(
        cx: &TestAppContext,
    ) -> (
        Client,
        mpsc::UnboundedReceiver<Zeroizing<Vec<u8>>>,
        Shared<oneshot::Receiver<()>>,
    ) {
        let (outgoing, messages) = mpsc::unbounded();
        let (shutdown, disconnected) = oneshot::channel();
        let disconnected = disconnected.shared();
        let client = Client {
            outgoing,
            session: Arc::new(Mutex::new(Session {
                pending: HashMap::new(),
                shutdown: Some(shutdown),
            })),
            disconnected: disconnected.clone(),
            executor: cx.background_executor.clone(),
            next: AtomicU64::new(1),
        };
        (client, messages, disconnected)
    }

    #[gpui::test]
    async fn dropping_request_releases_reply_slot_and_notifies_provider(cx: &mut TestAppContext) {
        let (client, mut messages, _stopped) = test_client(cx);
        let id = client.next_id();
        let mut request = Box::pin(client.request(id, "read", json!({"operation":"history"})));
        assert!(futures::poll!(&mut request).is_pending());
        drop(request);
        assert!(client.session.lock().expect("session").pending.is_empty());
        let request = messages.try_recv().expect("queued request");
        let request: Value = serde_json::from_slice(&request).expect("request JSON");
        assert_eq!(request["id"], id);
        assert!(request["params"].get("auth").is_none());
        let cancel = messages.try_recv().expect("queued cancellation");
        let cancel: Value = serde_json::from_slice(&cancel).expect("cancellation JSON");
        assert_eq!(cancel["method"], "$/cancelRequest");
        assert_eq!(cancel["params"]["id"], id);
    }

    #[gpui::test]
    async fn request_timeout_disconnects_and_drains_session(cx: &mut TestAppContext) {
        let (client, _messages, stopped) = test_client(cx);
        let mut handshake = Box::pin(client.request(client.next_id(), "initialize", json!({})));
        let mut read = Box::pin(client.request(client.next_id(), "read", json!({})));
        assert!(futures::poll!(&mut handshake).is_pending());
        assert!(futures::poll!(&mut read).is_pending());
        cx.background_executor.advance_clock(INITIALIZE_TIMEOUT);
        assert_eq!(
            handshake.await.expect_err("handshake timed out").kind,
            "transport"
        );
        assert_eq!(
            read.await.expect_err("session disconnected").kind,
            "transport"
        );
        stopped.await.expect("shutdown signaled");
        assert!(!client.is_connected());
        assert!(client.session.lock().expect("session").pending.is_empty());
    }
}
