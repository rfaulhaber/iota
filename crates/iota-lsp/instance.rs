//! One running language server: the actor pair and its lifecycle
//! (L-1, `docs/lsp.org` §4).
//!
//! A [`ServerInstance`] is a pair of tokio tasks around a [`Transport`]:
//! the writer drains an outbound channel (serialization happens there,
//! off the interactive thread; this is L-4's split), the reader parses inbound
//! frames, pushes them onto a crossbeam channel, and rings the doorbell.
//! The lifecycle machine (`starting → ready → dead`) advances only on
//! the owning thread, inside [`ServerInstance::pump`]. The tasks carry
//! bytes and never state, so there is nothing to lock.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use iota_core::textstore::TextStore;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Child;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};

use crate::Error;
use crate::codec::{self, FrameDecoder};
use crate::message::{INTERNAL_ERROR, METHOD_NOT_FOUND, Message, RequestId, ResponseError};
use crate::transport::Transport;

/// The doorbell rung after each inbound push, so an otherwise-idle serve
/// loop learns that traffic is waiting (as with the `syntax_jobs` waker).
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// Caller-minted token that identifies who asked for a request (a parked
/// command, in later slices). [`ServerInstance::pump`] returns it with the
/// correlated response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestToken(pub u64);

/// §4's lifecycle states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    Starting,
    Ready,
    Dead,
}

/// Synthesized error code for requests orphaned by a server that died
/// before responding. This is the crash-mid-request path (§11): the parked
/// command resumes with an error instead of hanging.
pub const SERVER_DIED: i64 = -32099;

/// What [`ServerInstance::pump`] surfaces to the owner.
#[derive(Debug)]
pub enum Event {
    /// The initialize handshake completed: capabilities are stored and
    /// the instance is `Ready`.
    Initialized,
    /// The server rejected `initialize`, or its result was unreadable.
    /// The instance is `Dead`; the process (if any) dies when the
    /// instance drops.
    InitializeFailed(ResponseError),
    /// A correlated reply to [`ServerInstance::send_request`].
    Response {
        token: RequestToken,
        result: Result<Value, ResponseError>,
    },
    /// Server-pushed traffic: `publishDiagnostics`, `$/progress`, logs.
    Notification { method: String, params: Value },
    /// A server-initiated request; answer via [`ServerInstance::respond`].
    ServerRequest {
        id: RequestId,
        method: String,
        params: Value,
    },
    /// EOF from the server (a crash or a clean exit). The instance is `Dead`.
    Exited,
}

/// How [`ServerInstance::shutdown`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownOutcome {
    /// The server exited by itself, or had already exited.
    Clean,
    /// It was still running when the wait ran out.
    Killed,
}

enum Inbound {
    Message(Message),
    Eof,
}

enum Pending {
    Initialize,
    User(RequestToken),
}

/// What is sent on the outbound channel. Plain messages are already
/// built; document-sync items carry a [`TextStore`] snapshot instead of
/// text, so that the rendering from rope to `String` to JSON runs on the
/// writer task, off the interactive thread. This is L-4's split: the
/// main-thread cost of a flush is the `clone_box` and this channel send.
pub(crate) enum Outgoing {
    Message(Message),
    DidOpen {
        uri: String,
        language_id: String,
        version: i32,
        text: Box<dyn TextStore>,
    },
    DidChange {
        uri: String,
        version: i32,
        text: Box<dyn TextStore>,
    },
}

impl Outgoing {
    /// Render into the wire message. Call this only on the writer task.
    fn into_message(self) -> Message {
        fn full_text(store: &dyn TextStore) -> String {
            store.slice(0..store.len_bytes())
        }
        match self {
            Outgoing::Message(message) => message,
            Outgoing::DidOpen {
                uri,
                language_id,
                version,
                text,
            } => Message::Notification {
                method: "textDocument/didOpen".into(),
                params: serde_json::json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": language_id,
                        "version": version,
                        "text": full_text(text.as_ref()),
                    }
                }),
            },
            Outgoing::DidChange { uri, version, text } => Message::Notification {
                method: "textDocument/didChange".into(),
                params: serde_json::json!({
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": [{ "text": full_text(text.as_ref()) }],
                }),
            },
        }
    }
}

pub struct ServerInstance {
    state: Lifecycle,
    /// `None` once `exit` is queued. Dropping the sender makes the writer
    /// task drain the channel and close the server's stdin.
    outbound: Option<mpsc::UnboundedSender<Outgoing>>,
    inbound: Receiver<Inbound>,
    /// Signaled with every push onto `inbound`, for the one reader that
    /// waits for traffic instead of pumping it: [`Self::shutdown`].
    arrived: Arc<Notify>,
    pending: HashMap<RequestId, Pending>,
    next_id: i64,
    capabilities: Option<lsp_types::ServerCapabilities>,
    server_info: Option<lsp_types::ServerInfo>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
    process: Option<Child>,
}

impl ServerInstance {
    /// Spawn the task pair on `handle` and open the `initialize`
    /// handshake. `initialize_params` is caller policy (the LS-2 ensure
    /// path builds it); the instance is `Starting` until the reply is
    /// pumped. Requests sent meanwhile queue in the writer channel
    /// behind `initialize`, so channel ordering alone sends `initialize`
    /// first (§4).
    pub fn start(
        transport: Box<dyn Transport>,
        handle: &tokio::runtime::Handle,
        waker: Waker,
        initialize_params: Value,
    ) -> ServerInstance {
        let parts = transport.into_parts();
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = unbounded();

        let writer = handle.spawn(write_loop(parts.writer, out_rx));
        let arrived = Arc::new(Notify::new());
        let ring: Waker = {
            let arrived = Arc::clone(&arrived);
            Arc::new(move || {
                arrived.notify_one();
                waker();
            })
        };
        let reader = handle.spawn(read_loop(parts.reader, in_tx, ring));

        let mut instance = ServerInstance {
            state: Lifecycle::Starting,
            outbound: Some(out_tx),
            inbound: in_rx,
            arrived,
            pending: HashMap::new(),
            next_id: 0,
            capabilities: None,
            server_info: None,
            reader,
            writer,
            process: parts.process,
        };
        let id = instance.mint_id();
        instance.pending.insert(id.clone(), Pending::Initialize);
        instance.enqueue(Message::Request {
            id,
            method: "initialize".into(),
            params: initialize_params,
        });
        instance
    }

    pub fn state(&self) -> Lifecycle {
        self.state
    }

    /// Capabilities from the initialize handshake; `None` until `Ready`.
    /// Feature shims consult these to fail fast as `unsupported` without
    /// a wire round trip (§4).
    pub fn capabilities(&self) -> Option<&lsp_types::ServerCapabilities> {
        self.capabilities.as_ref()
    }

    pub fn server_info(&self) -> Option<&lsp_types::ServerInfo> {
        self.server_info.as_ref()
    }

    /// Whether the server accepted the utf-8 position-encoding offer (L-5).
    /// Absent or anything else means the spec-default UTF-16, whose
    /// conversion cost is confined to the consumers of this flag.
    pub fn utf8_positions(&self) -> bool {
        self.capabilities
            .as_ref()
            .and_then(|c| c.position_encoding.as_ref())
            .is_some_and(|kind| kind.as_str() == "utf-8")
    }

    /// Whether the initialize capabilities declare support for `method`.
    ///
    /// This is the feature shims' fail-fast probe (§4: an unsupported request
    /// returns `nil, unsupported` without a wire round trip). It is keyed by
    /// the wire method so `lsp_types` stays confined to this crate. Unknown
    /// methods and a still-`Starting` instance are reported as unsupported.
    pub fn supports(&self, method: &str) -> bool {
        fn provided<T>(cap: &Option<lsp_types::OneOf<bool, T>>) -> bool {
            matches!(
                cap,
                Some(lsp_types::OneOf::Left(true)) | Some(lsp_types::OneOf::Right(_))
            )
        }
        let Some(caps) = &self.capabilities else {
            return false;
        };
        match method {
            "textDocument/hover" => match &caps.hover_provider {
                Some(lsp_types::HoverProviderCapability::Simple(enabled)) => *enabled,
                Some(_) => true,
                None => false,
            },
            "textDocument/definition" => provided(&caps.definition_provider),
            "textDocument/references" => provided(&caps.references_provider),
            "textDocument/signatureHelp" => caps.signature_help_provider.is_some(),
            "textDocument/formatting" => provided(&caps.document_formatting_provider),
            "textDocument/rename" => match &caps.rename_provider {
                Some(lsp_types::OneOf::Left(enabled)) => *enabled,
                Some(lsp_types::OneOf::Right(_)) => true,
                None => false,
            },
            "textDocument/codeAction" => match &caps.code_action_provider {
                Some(lsp_types::CodeActionProviderCapability::Simple(enabled)) => *enabled,
                Some(lsp_types::CodeActionProviderCapability::Options(_)) => true,
                None => false,
            },
            // Resolve support is a *flag on* the code-action options, not a
            // provider of its own. Plain `codeActionProvider: true` means
            // actions arrive fully formed and resolve must not be sent.
            "codeAction/resolve" => matches!(
                &caps.code_action_provider,
                Some(lsp_types::CodeActionProviderCapability::Options(o))
                    if o.resolve_provider == Some(true)
            ),
            "workspace/executeCommand" => caps.execute_command_provider.is_some(),
            "workspace/symbol" => provided(&caps.workspace_symbol_provider),
            "textDocument/completion" => caps.completion_provider.is_some(),
            // Like codeAction/resolve: a flag *on* the provider options, not
            // a provider of its own. When it is absent, items arrive fully
            // formed.
            "completionItem/resolve" => matches!(
                &caps.completion_provider,
                Some(options) if options.resolve_provider == Some(true)
            ),
            _ => false,
        }
    }

    /// The advertised completion trigger characters (empty when none, or
    /// before `Ready`). They are the Lua source's registration metadata
    /// (docs/completion.org CS-3), returned as strings so `lsp_types`
    /// stays confined to this crate.
    pub fn completion_trigger_characters(&self) -> Vec<String> {
        self.capabilities
            .as_ref()
            .and_then(|caps| caps.completion_provider.as_ref())
            .and_then(|provider| provider.trigger_characters.clone())
            .unwrap_or_default()
    }

    /// Send `method` with `params`, correlated to `token`; the reply
    /// arrives as [`Event::Response`]. Fails immediately against a
    /// `Dead` instance, and the caller surfaces `nil, lsp_down` (L-10).
    pub fn send_request(
        &mut self,
        method: &str,
        params: Value,
        token: RequestToken,
    ) -> Result<RequestId, Error> {
        if self.state == Lifecycle::Dead {
            return Err(Error::ServerDown);
        }
        let id = self.mint_id();
        self.pending.insert(id.clone(), Pending::User(token));
        self.enqueue(Message::Request {
            id: id.clone(),
            method: method.into(),
            params,
        });
        Ok(id)
    }

    /// Send a fire-and-forget notification.
    pub fn send_notification(&mut self, method: &str, params: Value) -> Result<(), Error> {
        if self.state == Lifecycle::Dead {
            return Err(Error::ServerDown);
        }
        self.enqueue(Message::Notification {
            method: method.into(),
            params,
        });
        Ok(())
    }

    /// Announce a document with its full text (`textDocument/didOpen`).
    /// `text` is a store snapshot; rendering it to a string happens on
    /// the writer task, not here (L-4).
    pub fn did_open(
        &mut self,
        uri: &str,
        language_id: &str,
        version: i32,
        text: Box<dyn TextStore>,
    ) -> Result<(), Error> {
        if self.state == Lifecycle::Dead {
            return Err(Error::ServerDown);
        }
        self.enqueue_outgoing(Outgoing::DidOpen {
            uri: uri.into(),
            language_id: language_id.into(),
            version,
            text,
        });
        Ok(())
    }

    /// Full-text document sync (`textDocument/didChange`, sync kind
    /// Full). Same off-thread rendering as [`Self::did_open`].
    pub fn did_change(
        &mut self,
        uri: &str,
        version: i32,
        text: Box<dyn TextStore>,
    ) -> Result<(), Error> {
        if self.state == Lifecycle::Dead {
            return Err(Error::ServerDown);
        }
        self.enqueue_outgoing(Outgoing::DidChange {
            uri: uri.into(),
            version,
            text,
        });
        Ok(())
    }

    /// Answer a server-initiated request ([`Event::ServerRequest`]).
    /// Silently dropped against a dead server, since there is no one left to
    /// answer.
    pub fn respond(&mut self, id: RequestId, result: Result<Value, ResponseError>) {
        if self.state == Lifecycle::Dead {
            return;
        }
        self.enqueue(Message::Response { id, result });
    }

    /// Drain inbound traffic and advance the lifecycle. Called by the
    /// owner on each doorbell wake; never blocks.
    pub fn pump(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(inbound) = self.inbound.try_recv() {
            match inbound {
                Inbound::Eof => self.on_eof(&mut events),
                Inbound::Message(Message::Response { id, result }) => {
                    self.on_response(id, result, &mut events);
                }
                Inbound::Message(Message::Request { id, method, params }) => {
                    events.push(Event::ServerRequest { id, method, params });
                }
                Inbound::Message(Message::Notification { method, params }) => {
                    events.push(Event::Notification { method, params });
                }
            }
        }
        events
    }

    /// The bounded L-10 teardown: the `shutdown` request, its response,
    /// the `exit` notification, then the end of the process. Whatever has
    /// not happened within `grace` is not waited for, and a process still
    /// running then is killed. At most half of `grace` goes to the
    /// response, so a server that never answers is still told to exit and
    /// has time to.
    ///
    /// Only a `Ready` server gets the request: the protocol allows none
    /// before `initialize` is answered, but does allow `exit`.
    pub async fn shutdown(mut self, grace: Duration) -> ShutdownOutcome {
        let exited = match &mut self.process {
            Some(process) => matches!(process.try_wait(), Ok(Some(_))),
            None => false,
        };
        if exited || self.reader.is_finished() {
            return ShutdownOutcome::Clean;
        }
        let begun = Instant::now();
        if self.state == Lifecycle::Ready {
            let id = self.mint_id();
            self.enqueue(Message::Request {
                id: id.clone(),
                method: "shutdown".into(),
                params: Value::Null,
            });
            let _ = timeout_at(begun + grace / 2, self.response_to(&id)).await;
        }
        self.enqueue(Message::Notification {
            method: "exit".into(),
            params: Value::Null,
        });
        self.outbound = None;
        // Wait for the process, not for the end of its output: a helper it
        // started can hold the inherited stdout open after the server has
        // gone.
        let gone = async {
            match &mut self.process {
                Some(process) => {
                    let _ = process.wait().await;
                }
                None => {
                    let _ = (&mut self.reader).await;
                }
            }
        };
        match timeout_at(begun + grace, gone).await {
            Ok(()) => ShutdownOutcome::Clean,
            // The drop below kills the process and aborts the tasks.
            Err(_) => ShutdownOutcome::Killed,
        }
    }

    /// Wait for the response to `id`, or for the server to hang up. The
    /// owner is gone, so everything else that arrives is discarded, except
    /// that a request is declined: a server may hold its own response back
    /// until it is answered.
    async fn response_to(&mut self, id: &RequestId) {
        loop {
            while let Ok(inbound) = self.inbound.try_recv() {
                match inbound {
                    Inbound::Eof => return,
                    Inbound::Message(Message::Response { id: answered, .. }) if answered == *id => {
                        return;
                    }
                    Inbound::Message(Message::Request { id, .. }) => self.respond(
                        id,
                        Err(ResponseError {
                            code: METHOD_NOT_FOUND,
                            message: "the editor is shutting this server down".into(),
                            data: None,
                        }),
                    ),
                    Inbound::Message(_) => {}
                }
            }
            self.arrived.notified().await;
        }
    }

    fn on_eof(&mut self, events: &mut Vec<Event>) {
        self.state = Lifecycle::Dead;
        // Orphaned requests fail rather than hang (§11 crash-mid-
        // request); sorted so the emission order is deterministic.
        let mut orphans: Vec<RequestToken> = self
            .pending
            .drain()
            .filter_map(|(_, pending)| match pending {
                Pending::User(token) => Some(token),
                Pending::Initialize => None,
            })
            .collect();
        orphans.sort_unstable();
        for token in orphans {
            events.push(Event::Response {
                token,
                result: Err(ResponseError {
                    code: SERVER_DIED,
                    message: "language server exited".into(),
                    data: None,
                }),
            });
        }
        events.push(Event::Exited);
    }

    fn on_response(
        &mut self,
        id: RequestId,
        result: Result<Value, ResponseError>,
        events: &mut Vec<Event>,
    ) {
        match self.pending.remove(&id) {
            Some(Pending::User(token)) => events.push(Event::Response { token, result }),
            Some(Pending::Initialize) => self.on_initialize_reply(result, events),
            None => log::warn!("lsp: dropping response with unknown id {id:?}"),
        }
    }

    fn on_initialize_reply(
        &mut self,
        result: Result<Value, ResponseError>,
        events: &mut Vec<Event>,
    ) {
        match result {
            Ok(value) => match serde_json::from_value::<lsp_types::InitializeResult>(value) {
                Ok(init) => {
                    self.capabilities = Some(init.capabilities);
                    self.server_info = init.server_info;
                    self.state = Lifecycle::Ready;
                    self.enqueue(Message::Notification {
                        method: "initialized".into(),
                        params: Value::Object(serde_json::Map::new()),
                    });
                    events.push(Event::Initialized);
                }
                Err(err) => self.initialize_failed(
                    ResponseError {
                        code: INTERNAL_ERROR,
                        message: format!("unreadable initialize result: {err}"),
                        data: None,
                    },
                    events,
                ),
            },
            Err(err) => self.initialize_failed(err, events),
        }
    }

    fn initialize_failed(&mut self, err: ResponseError, events: &mut Vec<Event>) {
        self.state = Lifecycle::Dead;
        events.push(Event::InitializeFailed(err));
    }

    fn enqueue(&mut self, message: Message) {
        self.enqueue_outgoing(Outgoing::Message(message));
    }

    fn enqueue_outgoing(&mut self, outgoing: Outgoing) {
        if let Some(outbound) = &self.outbound {
            let _ = outbound.send(outgoing);
        }
    }

    fn mint_id(&mut self) -> RequestId {
        self.next_id += 1;
        RequestId::Number(self.next_id)
    }
}

/// Dropping an instance hard-stops it: the tasks abort and the process is
/// killed (killing one that already exited is an error, which is ignored;
/// tokio reaps the process). The graceful path is
/// [`ServerInstance::shutdown`], which consumes the instance and relies on
/// this drop to escalate. Losing an instance therefore never leaks a live
/// server.
impl Drop for ServerInstance {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
        if let Some(process) = &mut self.process {
            let _ = process.start_kill();
        }
    }
}

async fn write_loop(
    mut writer: Box<dyn AsyncWrite + Send + Unpin>,
    mut rx: mpsc::UnboundedReceiver<Outgoing>,
) {
    while let Some(outgoing) = rx.recv().await {
        let payload = match serde_json::to_vec(&outgoing.into_message().into_json()) {
            Ok(payload) => payload,
            Err(err) => {
                log::warn!("lsp: dropping unserializable outbound message: {err}");
                continue;
            }
        };
        if writer.write_all(&codec::encode(&payload)).await.is_err() {
            break;
        }
        if writer.flush().await.is_err() {
            break;
        }
    }
    // Channel closed (shutdown) or the pipe broke: closing our half gives
    // the server EOF on stdin, telling it to exit.
    let _ = writer.shutdown().await;
}

async fn read_loop(
    mut reader: Box<dyn AsyncRead + Send + Unpin>,
    tx: Sender<Inbound>,
    waker: Waker,
) {
    let mut decoder = FrameDecoder::new();
    let mut chunk = vec![0u8; 16 * 1024];
    'read: loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break 'read,
            Ok(n) => n,
        };
        decoder.feed(&chunk[..n]);
        loop {
            match decoder.next_frame() {
                Ok(Some(payload)) => {
                    let value = match serde_json::from_slice::<Value>(&payload) {
                        Ok(value) => value,
                        Err(err) => {
                            log::warn!("lsp: dropping frame with invalid JSON: {err}");
                            continue;
                        }
                    };
                    match Message::from_json(value) {
                        Ok(message) => {
                            if tx.send(Inbound::Message(message)).is_err() {
                                break 'read;
                            }
                            waker();
                        }
                        Err(err) => log::warn!("lsp: dropping unclassifiable message: {err}"),
                    }
                }
                Ok(None) => break,
                Err(err) => log::warn!("lsp: recovered from malformed frame: {err}"),
            }
        }
    }
    let _ = tx.send(Inbound::Eof);
    waker();
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use crate::transport::{ScriptedPeer, scripted_pair};

    fn noop_waker() -> Waker {
        Arc::new(|| {})
    }

    fn start_instance(waker: Waker) -> (ServerInstance, ScriptedPeer) {
        let (transport, peer) = scripted_pair();
        let instance = ServerInstance::start(
            Box::new(transport),
            &tokio::runtime::Handle::current(),
            waker,
            json!({"processId": null, "capabilities": {}}),
        );
        (instance, peer)
    }

    /// Pump until at least `want` events have arrived, with a ceiling.
    /// Inbound traffic crosses two tasks, so tests poll rather than
    /// assume a single pump sees everything.
    async fn pump_until(instance: &mut ServerInstance, want: usize) -> Vec<Event> {
        let mut events = Vec::new();
        for _ in 0..400 {
            events.extend(instance.pump());
            if events.len() >= want {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for {want} events; got {events:?}");
    }

    /// Answer the initialize handshake and drive the instance to Ready.
    async fn ready_instance(waker: Waker) -> (ServerInstance, ScriptedPeer) {
        let (mut instance, mut peer) = start_instance(waker);
        let Some(Message::Request { id, method, .. }) = peer.recv().await else {
            panic!("expected the initialize request");
        };
        assert_eq!(method, "initialize");
        peer.send(Message::Response {
            id,
            result: Ok(json!({
                "capabilities": {"hoverProvider": true},
                "serverInfo": {"name": "scripted", "version": "1"},
            })),
        })
        .await
        .unwrap();
        let events = pump_until(&mut instance, 1).await;
        assert!(matches!(events[0], Event::Initialized));
        (instance, peer)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handshake_reaches_ready_and_stores_capabilities() {
        let (instance, mut peer) = ready_instance(noop_waker()).await;
        assert_eq!(instance.state(), Lifecycle::Ready);
        assert!(matches!(
            instance.capabilities().unwrap().hover_provider,
            Some(lsp_types::HoverProviderCapability::Simple(true))
        ));
        assert_eq!(instance.server_info().unwrap().name, "scripted");
        // The spec-mandated `initialized` notification follows the reply.
        let Some(Message::Notification { method, .. }) = peer.recv().await else {
            panic!("expected the initialized notification");
        };
        assert_eq!(method, "initialized");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn supports_reads_the_capability_shapes() {
        let (mut instance, mut peer) = start_instance(noop_waker());
        let Some(Message::Request { id, .. }) = peer.recv().await else {
            panic!("expected the initialize request");
        };
        peer.send(Message::Response {
            id,
            result: Ok(json!({
                "capabilities": {
                    "hoverProvider": false,
                    "definitionProvider": true,
                    "referencesProvider": { "workDoneProgress": true },
                    "signatureHelpProvider": { "triggerCharacters": ["("] },
                    "documentFormattingProvider": true,
                    "renameProvider": { "prepareProvider": true },
                    "codeActionProvider": { "resolveProvider": true },
                    "executeCommandProvider": { "commands": ["x"] },
                    "workspaceSymbolProvider": true,
                    "completionProvider": {
                        "triggerCharacters": [".", "::"],
                        "resolveProvider": true,
                    },
                }
            })),
        })
        .await
        .unwrap();
        pump_until(&mut instance, 1).await;
        // `false` and absent both count as unsupported; bool-true, options
        // objects, and provider options all count as supported.
        assert!(!instance.supports("textDocument/hover"));
        assert!(instance.supports("textDocument/definition"));
        assert!(instance.supports("textDocument/references"));
        assert!(instance.supports("textDocument/signatureHelp"));
        assert!(instance.supports("textDocument/formatting"));
        assert!(instance.supports("textDocument/rename"));
        assert!(instance.supports("textDocument/codeAction"));
        assert!(instance.supports("codeAction/resolve"));
        assert!(instance.supports("workspace/executeCommand"));
        assert!(instance.supports("workspace/symbol"));
        assert!(instance.supports("textDocument/completion"));
        assert!(instance.supports("completionItem/resolve"));
        assert!(!instance.supports("textDocument/unknown"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_completion_provider_without_resolve_reads_as_no_resolve() {
        let (mut instance, mut peer) = start_instance(noop_waker());
        let Some(Message::Request { id, .. }) = peer.recv().await else {
            panic!("expected the initialize request");
        };
        peer.send(Message::Response {
            id,
            result: Ok(json!({
                "capabilities": { "completionProvider": {} }
            })),
        })
        .await
        .unwrap();
        pump_until(&mut instance, 1).await;
        assert!(instance.supports("textDocument/completion"));
        assert!(!instance.supports("completionItem/resolve"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bare_code_action_provider_reads_as_no_resolve() {
        let (mut instance, mut peer) = start_instance(noop_waker());
        let Some(Message::Request { id, .. }) = peer.recv().await else {
            panic!("expected the initialize request");
        };
        peer.send(Message::Response {
            id,
            result: Ok(json!({
                "capabilities": { "codeActionProvider": true }
            })),
        })
        .await
        .unwrap();
        pump_until(&mut instance, 1).await;
        assert!(instance.supports("textDocument/codeAction"));
        assert!(!instance.supports("codeAction/resolve"));
        assert!(!instance.supports("workspace/executeCommand"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn request_ids_round_trip_out_of_order() {
        let (mut instance, mut peer) = ready_instance(noop_waker()).await;
        peer.recv().await.unwrap(); // initialized

        instance
            .send_request("textDocument/hover", json!({"a": 1}), RequestToken(7))
            .unwrap();
        instance
            .send_request("textDocument/definition", json!({"b": 2}), RequestToken(8))
            .unwrap();
        let Some(Message::Request { id: hover_id, .. }) = peer.recv().await else {
            panic!("expected the hover request");
        };
        let Some(Message::Request { id: def_id, .. }) = peer.recv().await else {
            panic!("expected the definition request");
        };
        // Answer in reverse order: correlation must go by id, not arrival.
        peer.send(Message::Response {
            id: def_id,
            result: Ok(json!("def")),
        })
        .await
        .unwrap();
        peer.send(Message::Response {
            id: hover_id,
            result: Ok(json!("hover")),
        })
        .await
        .unwrap();

        let events = pump_until(&mut instance, 2).await;
        let tokens: Vec<_> = events
            .iter()
            .map(|event| match event {
                Event::Response { token, result } => (*token, result.clone().unwrap()),
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        assert_eq!(
            tokens,
            vec![
                (RequestToken(8), json!("def")),
                (RequestToken(7), json!("hover")),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn requests_queue_behind_initialize() {
        let (mut instance, mut peer) = start_instance(noop_waker());
        instance
            .send_request("early/request", Value::Null, RequestToken(1))
            .unwrap();
        // The writer channel preserves order: initialize first (§4).
        let Some(Message::Request { method: first, .. }) = peer.recv().await else {
            panic!("expected a request");
        };
        let Some(Message::Request { method: second, .. }) = peer.recv().await else {
            panic!("expected a request");
        };
        assert_eq!(
            (first.as_str(), second.as_str()),
            ("initialize", "early/request")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_response_ids_are_dropped() {
        let (mut instance, mut peer) = ready_instance(noop_waker()).await;
        peer.send(Message::Response {
            id: RequestId::Number(999),
            result: Ok(json!("stray")),
        })
        .await
        .unwrap();
        peer.send(Message::Notification {
            method: "window/logMessage".into(),
            params: json!({"message": "still alive"}),
        })
        .await
        .unwrap();
        let events = pump_until(&mut instance, 1).await;
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            Event::Notification { method, .. } if method == "window/logMessage"
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn malformed_frames_recover_and_later_traffic_flows() {
        let (mut instance, mut peer) = ready_instance(noop_waker()).await;
        // A frame with a broken header, then one with invalid JSON, then
        // a healthy notification: only the last one is emitted.
        peer.send_raw(b"Garbage: header\r\n\r\n").await.unwrap();
        peer.send_raw(&codec::encode(b"{not json")).await.unwrap();
        peer.send(Message::Notification {
            method: "healthy".into(),
            params: Value::Null,
        })
        .await
        .unwrap();
        let events = pump_until(&mut instance, 1).await;
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            Event::Notification { method, .. } if method == "healthy"
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn eof_flips_dead_and_fails_pending_requests() {
        let (mut instance, peer) = ready_instance(noop_waker()).await;
        instance
            .send_request("textDocument/hover", Value::Null, RequestToken(3))
            .unwrap();
        peer.close();
        let events = pump_until(&mut instance, 2).await;
        let Event::Response { token, result } = &events[0] else {
            panic!("expected the orphaned response, got {events:?}");
        };
        assert_eq!(*token, RequestToken(3));
        assert_eq!(result.as_ref().unwrap_err().code, SERVER_DIED);
        assert!(matches!(events[1], Event::Exited));
        assert_eq!(instance.state(), Lifecycle::Dead);
        assert!(matches!(
            instance.send_request("late", Value::Null, RequestToken(4)),
            Err(Error::ServerDown)
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn initialize_error_reply_fails_the_instance() {
        let (mut instance, mut peer) = start_instance(noop_waker());
        let Some(Message::Request { id, .. }) = peer.recv().await else {
            panic!("expected the initialize request");
        };
        peer.send(Message::Response {
            id,
            result: Err(ResponseError {
                code: -32002,
                message: "not today".into(),
                data: None,
            }),
        })
        .await
        .unwrap();
        let events = pump_until(&mut instance, 1).await;
        assert!(matches!(
            &events[0],
            Event::InitializeFailed(err) if err.code == -32002
        ));
        assert_eq!(instance.state(), Lifecycle::Dead);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_is_clean_when_the_server_hangs_up() {
        let (instance, mut peer) = ready_instance(noop_waker()).await;
        peer.recv().await.unwrap(); // initialized
        let handle = tokio::spawn(instance.shutdown(Duration::from_secs(5)));

        let Some(Message::Request { id, method, .. }) = peer.recv().await else {
            panic!("expected the shutdown request");
        };
        assert_eq!(method, "shutdown");
        peer.send(Message::Response {
            id,
            result: Ok(Value::Null),
        })
        .await
        .unwrap();
        let Some(Message::Notification { method, .. }) = peer.recv().await else {
            panic!("expected the exit notification");
        };
        assert_eq!(method, "exit");
        // Stdin EOF follows once the queue is drained, and a compliant server
        // exits.
        assert!(peer.recv().await.is_none());
        peer.close();

        assert_eq!(handle.await.unwrap(), ShutdownOutcome::Clean);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_kills_an_unresponsive_server_at_the_deadline() {
        let (instance, peer) = ready_instance(noop_waker()).await;
        // The peer neither answers nor hangs up. Hold it open so the
        // reader never sees EOF.
        let outcome = instance.shutdown(Duration::from_millis(100)).await;
        assert_eq!(outcome, ShutdownOutcome::Killed);
        drop(peer);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn exit_waits_for_the_answer_to_shutdown() {
        let (instance, mut peer) = ready_instance(noop_waker()).await;
        peer.recv().await.unwrap(); // initialized
        let handle = tokio::spawn(instance.shutdown(Duration::from_secs(10)));
        let Some(Message::Request { id, .. }) = peer.recv().await else {
            panic!("expected the shutdown request");
        };
        // A request of the server's own is declined, not left hanging, and
        // does not count as the answer to ours.
        peer.send(Message::Request {
            id: RequestId::Number(41),
            method: "workspace/configuration".into(),
            params: Value::Null,
        })
        .await
        .unwrap();
        let Some(Message::Response { id: declined, .. }) = peer.recv().await else {
            panic!("expected the server's request to be declined");
        };
        assert_eq!(declined, RequestId::Number(41));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv())
                .await
                .is_err(),
            "nothing follows an unanswered shutdown"
        );
        peer.send(Message::Response {
            id,
            result: Ok(Value::Null),
        })
        .await
        .unwrap();
        let Some(Message::Notification { method, .. }) = peer.recv().await else {
            panic!("expected the exit notification");
        };
        assert_eq!(method, "exit");
        peer.close();
        assert_eq!(handle.await.unwrap(), ShutdownOutcome::Clean);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_server_is_still_told_to_exit() {
        let (instance, mut peer) = ready_instance(noop_waker()).await;
        peer.recv().await.unwrap(); // initialized
        let handle = tokio::spawn(instance.shutdown(Duration::from_secs(1)));
        for expected in ["shutdown", "exit"] {
            let method = match peer.recv().await {
                Some(Message::Request { method, .. } | Message::Notification { method, .. }) => {
                    method
                }
                other => panic!("expected {expected}, got {other:?}"),
            };
            assert_eq!(method, expected);
        }
        peer.close();
        assert_eq!(handle.await.unwrap(), ShutdownOutcome::Clean);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_still_starting_gets_exit_and_no_request() {
        let (instance, mut peer) = start_instance(noop_waker());
        peer.recv().await.unwrap(); // initialize
        let handle = tokio::spawn(instance.shutdown(Duration::from_secs(5)));
        let Some(Message::Notification { method, .. }) = peer.recv().await else {
            panic!("expected the exit notification");
        };
        assert_eq!(method, "exit");
        assert!(peer.recv().await.is_none());
        peer.close();
        assert_eq!(handle.await.unwrap(), ShutdownOutcome::Clean);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pipe_nobody_reads_does_not_hold_up_the_shutdown() {
        let (mut instance, peer) = ready_instance(noop_waker()).await;
        let text = "x".repeat(4 * 1024 * 1024);
        let store = iota_core::textstore::RopeyStore::from_text(&text);
        instance
            .did_open("file:///t/a.rs", "rust", 1, Box::new(store))
            .unwrap();
        let begun = std::time::Instant::now();
        let outcome = instance.shutdown(Duration::from_millis(200)).await;
        assert_eq!(outcome, ShutdownOutcome::Killed);
        assert!(begun.elapsed() < Duration::from_secs(2));
        drop(peer);
    }

    /// Start a real process: `script` run by `sh`.
    #[cfg(unix)]
    fn start_script(script: &str) -> ServerInstance {
        let dir = camino::Utf8Path::new("/");
        let args = ["-c".to_owned(), script.to_owned()];
        let transport = crate::transport::ChildTransport::spawn("sh", &args, dir).unwrap();
        ServerInstance::start(
            Box::new(transport),
            &tokio::runtime::Handle::current(),
            noop_waker(),
            json!({}),
        )
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_process_that_ignores_exit_is_killed() {
        let instance = start_script("exec sleep 60");
        let pid = instance.process.as_ref().unwrap().id().unwrap();
        let alive = || {
            std::process::Command::new("sh")
                .args(["-c", &format!("kill -0 {pid} 2>/dev/null")])
                .status()
                .unwrap()
                .success()
        };
        assert!(alive());
        let outcome = instance.shutdown(Duration::from_millis(100)).await;
        assert_eq!(outcome, ShutdownOutcome::Killed);
        for _ in 0..400 {
            if !alive() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("process {pid} outlived its shutdown");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_helper_holding_stdout_does_not_hold_up_the_shutdown() {
        let instance = start_script("sleep 5 & cat >/dev/null");
        let begun = std::time::Instant::now();
        let outcome = instance.shutdown(Duration::from_secs(4)).await;
        assert_eq!(outcome, ShutdownOutcome::Clean);
        assert!(begun.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn document_sync_renders_snapshots_on_the_writer_task() {
        let (mut instance, mut peer) = ready_instance(noop_waker()).await;
        peer.recv().await.unwrap(); // initialized

        let store = iota_core::textstore::RopeyStore::from_text("fn main() {}\n");
        instance
            .did_open("file:///t/a.rs", "rust", 1, Box::new(store))
            .unwrap();
        let Some(Message::Notification { method, params }) = peer.recv().await else {
            panic!("expected didOpen");
        };
        assert_eq!(method, "textDocument/didOpen");
        assert_eq!(params["textDocument"]["uri"], "file:///t/a.rs");
        assert_eq!(params["textDocument"]["languageId"], "rust");
        assert_eq!(params["textDocument"]["version"], 1);
        assert_eq!(params["textDocument"]["text"], "fn main() {}\n");

        let store = iota_core::textstore::RopeyStore::from_text("fn main() { edited }\n");
        instance
            .did_change("file:///t/a.rs", 2, Box::new(store))
            .unwrap();
        let Some(Message::Notification { method, params }) = peer.recv().await else {
            panic!("expected didChange");
        };
        assert_eq!(method, "textDocument/didChange");
        assert_eq!(params["textDocument"]["version"], 2);
        assert_eq!(
            params["contentChanges"][0]["text"],
            "fn main() { edited }\n"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn doorbell_rings_on_inbound_traffic() {
        let rings = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&rings);
        let waker: Waker = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let (_instance, _peer) = ready_instance(waker).await;
        assert!(rings.load(Ordering::SeqCst) >= 1);
    }
}
