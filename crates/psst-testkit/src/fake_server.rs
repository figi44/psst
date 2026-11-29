use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use psst_proto::{
    Endpoint, ErrorCode, FRAME_SAMPLES, Final, HistoryId, PROTOCOL_VERSION, ServerTimings, SessionId,
    api::{ApiError, ApiErrorCode, HistoryRow, PairRedeem, PairRedeemed, RewriteRequest, Rewritten},
    ws::{
        CancelledMsg, ClientMsg, Codec, ErrorMsg, Feature, FinalMsg, HelloMsg, ProgressMsg, ProgressState,
        ProtocolDetail, ReadyModelState, ReadyMsg, ReportMsg, ServerLimits, ServerMsg, SettingsMsg, StartMsg,
        WelcomeMsg,
    },
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, UnixListener},
    sync::{Notify, broadcast},
};
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{Request, Response},
};

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// `""` is "nothing heard".
    Final(String),
    /// A final the user should be warned about, such as one post-processing failed on.
    Warned {
        text: String,
        warning: String,
    },
    Error(ErrorCode),
    /// `progress` keeps coming.
    Hang,
}

#[derive(Debug, Clone)]
pub struct FakeServerConfig {
    pub tcp: bool,
    pub token: String,
    pub pair_code: String,
    pub max_recording_s: u32,
    pub progress_interval: Duration,
    pub final_delay: Duration,
    pub model_state: ReadyModelState,
    pub ready_delay: Duration,
}

impl Default for FakeServerConfig {
    fn default() -> Self {
        Self {
            tcp: false,
            token: "fake-token".into(),
            pair_code: "PAIRCODE".into(),
            max_recording_s: 600,
            progress_interval: Duration::from_millis(500),
            final_delay: Duration::from_millis(50),
            model_state: ReadyModelState::Loaded,
            ready_delay: Duration::ZERO,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SeenSession {
    pub id: SessionId,
    pub starts: Vec<StartMsg>,
    /// Of the latest upload or live stream, padding included.
    pub audio: Vec<i16>,
    pub stop_samples: Option<u64>,
    pub cancelled: bool,
    pub final_text: Option<String>,
}

#[derive(Debug, Clone)]
enum RegState {
    Recording,
    Running { done_at: Instant, outcome: Outcome },
    Finished(Box<FinalMsg>),
}

#[derive(Debug)]
struct Reg {
    state: RegState,
    history_id: HistoryId,
    conn: Option<u64>,
}

#[derive(Debug, Default)]
struct State {
    outcomes: VecDeque<Outcome>,
    rejections: VecDeque<ErrorCode>,
    protocol: Option<(u32, bool)>,
    stalled: bool,
    registry: HashMap<SessionId, Reg>,
    seen: Vec<SeenSession>,
    reports: Vec<ReportMsg>,
    connections: u64,
    next_history: HistoryId,
    history: Vec<HistoryRow>,
    history_requests: Vec<String>,
    rewrites: VecDeque<Result<String, ApiError>>,
    rewrites_read: usize,
    rewrite_requests: Vec<RewriteRequest>,
    hellos: Vec<HelloMsg>,
    settings: Option<serde_json::Value>,
    settings_rev: u64,
    limits: Option<(u64, ServerLimits)>,
}

impl State {
    fn seen(&mut self, id: SessionId) -> &mut SeenSession {
        if let Some(pos) = self.seen.iter().position(|s| s.id == id) {
            return &mut self.seen[pos];
        }
        self.seen.push(SeenSession {
            id,
            starts: Vec::new(),
            audio: Vec::new(),
            stop_samples: None,
            cancelled: false,
            final_text: None,
        });
        self.seen.last_mut().expect("just pushed")
    }
}

struct Inner {
    cfg: FakeServerConfig,
    state: Mutex<State>,
    disconnect: broadcast::Sender<()>,
    replaced: broadcast::Sender<(String, u64)>,
    listening: tokio::sync::watch::Sender<bool>,
    /// Whether the server's thread has its sockets bound, which lags `listening`.
    bound: (Mutex<bool>, Condvar),
    shutdown: Notify,
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_bound(&self, bound: bool) {
        let (lock, changed) = &self.bound;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = bound;
        changed.notify_all();
    }
}

pub struct FakeServer {
    inner: Arc<Inner>,
    socket: PathBuf,
    tcp: Option<SocketAddr>,
    thread: Option<thread::JoinHandle<()>>,
    _dir: Option<tempfile::TempDir>,
}

impl FakeServer {
    pub fn start(cfg: FakeServerConfig) -> FakeServer {
        let dir = tempfile::Builder::new().prefix("psst-fake-server-").tempdir().expect("temp dir");
        let mut server = Self::start_at(&dir.path().join("client.sock"), cfg);
        server._dir = Some(dir);
        server
    }

    pub fn start_at(socket: &Path, cfg: FakeServerConfig) -> FakeServer {
        let tcp = cfg.tcp.then(|| std::net::TcpListener::bind("127.0.0.1:0").expect("bind tcp"));
        let tcp_addr = tcp.as_ref().map(|l| l.local_addr().expect("tcp addr"));
        let unix = std::os::unix::net::UnixListener::bind(socket).expect("bind fake server socket");
        let (disconnect, _) = broadcast::channel(4);
        let (replaced, _) = broadcast::channel(16);
        let (listening, _) = tokio::sync::watch::channel(true);
        let inner = Arc::new(Inner {
            cfg,
            state: Mutex::default(),
            disconnect,
            replaced,
            listening,
            bound: (Mutex::new(true), Condvar::new()),
            shutdown: Notify::new(),
        });
        let thread_inner = inner.clone();
        // Its own thread and runtime, so sync and async tests use it the same way.
        let thread = thread::Builder::new()
            .name("fake-server".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
                rt.block_on(serve(thread_inner, unix, tcp));
            })
            .expect("spawn fake server");
        FakeServer { inner, socket: socket.into(), tcp: tcp_addr, thread: Some(thread), _dir: None }
    }

    pub fn endpoint(&self) -> Endpoint {
        Endpoint::Unix(self.socket.clone())
    }

    pub fn tcp_endpoint(&self) -> Option<Endpoint> {
        self.tcp.map(|addr| Endpoint::Tcp { host: addr.ip().to_string(), port: addr.port() })
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn push_outcome(&self, outcome: Outcome) {
        self.inner.state().outcomes.push_back(outcome);
    }

    pub fn reject_next(&self, code: ErrorCode) {
        self.inner.state().rejections.push_back(code);
    }

    /// Without `detail`, the refusal has no [`ProtocolDetail`], as from servers before it.
    pub fn speak_protocol(&self, protocol: u32, detail: bool) {
        self.inner.state().protocol = Some((protocol, detail));
    }

    pub fn set_stalled(&self, stalled: bool) {
        self.inner.state().stalled = stalled;
    }

    pub fn disconnect_all(&self) {
        let _ = self.inner.disconnect.send(());
    }

    pub fn set_listening(&self, listening: bool) {
        self.inner.listening.send_replace(listening);
        if !listening {
            self.disconnect_all();
        }
        // Until the server's thread rebinds its sockets, connecting is refused, and a client that
        // tries right after this returns may not try again.
        let (bound, changed) = &self.inner.bound;
        let bound = bound.lock().unwrap_or_else(|e| e.into_inner());
        let (_bound, waited) = changed
            .wait_timeout_while(bound, Duration::from_secs(10), |bound| *bound != listening)
            .unwrap_or_else(|e| e.into_inner());
        assert!(!waited.timed_out(), "the fake server never applied set_listening({listening})");
    }

    pub fn sessions(&self) -> Vec<SeenSession> {
        self.inner.state().seen.clone()
    }

    pub fn session(&self, id: SessionId) -> Option<SeenSession> {
        self.inner.state().seen.iter().find(|s| s.id == id).cloned()
    }

    pub fn reports(&self) -> Vec<ReportMsg> {
        self.inner.state().reports.clone()
    }

    /// What `GET /api/history` answers, whatever its query asks for, as from a server that
    /// predates `device`.
    pub fn set_history(&self, rows: Vec<HistoryRow>) {
        self.inner.state().history = rows;
    }

    /// The next `POST /api/rewrite`'s answer. With none queued, it answers as a server from before
    /// rewrites does.
    pub fn push_rewrite(&self, answer: Result<String, ApiError>) {
        self.inner.state().rewrites.push_back(answer);
    }

    pub fn rewrite_requests(&self) -> Vec<RewriteRequest> {
        self.inner.state().rewrite_requests.clone()
    }

    /// `POST /api/rewrite`s read in full, stalled or not: `rewrite_requests` lists one only once
    /// it is answered.
    pub fn rewrites_read(&self) -> usize {
        self.inner.state().rewrites_read
    }

    /// The path and query of every `GET /api/history`.
    pub fn history_requests(&self) -> Vec<String> {
        self.inner.state().history_requests.clone()
    }

    pub fn connections(&self) -> u64 {
        self.inner.state().connections
    }

    /// Every `hello`, oldest first.
    pub fn hellos(&self) -> Vec<HelloMsg> {
        self.inner.state().hellos.clone()
    }

    /// The device's settings, for clients that accept them: in `welcome`, and sent at once to the
    /// connected ones. `None`, the default, is a server from before settings.
    pub fn set_settings(&self, overrides: Option<serde_json::Value>) {
        let mut state = self.inner.state();
        state.settings = overrides;
        state.settings_rev += 1;
    }

    /// Sent at once to connected clients that accept limits; `welcome` keeps the config's.
    pub fn push_limits(&self, limits: ServerLimits) {
        let mut state = self.inner.state();
        let rev = state.limits.map_or(1, |(rev, _)| rev + 1);
        state.limits = Some((rev, limits));
    }

    pub fn wait_until(&self, timeout: Duration, mut check: impl FnMut(&FakeServer) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if check(self) {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.inner.shutdown.notify_one();
        self.disconnect_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

async fn serve(inner: Arc<Inner>, unix: std::os::unix::net::UnixListener, tcp: Option<std::net::TcpListener>) {
    let socket = unix.local_addr().ok().and_then(|a| a.as_pathname().map(Path::to_path_buf)).expect("socket path");
    let tcp_addr = tcp.as_ref().map(|l| l.local_addr().expect("tcp addr"));
    let mut unix = Some(unix);
    let mut tcp = tcp;
    let mut listeners: Option<(UnixListener, Option<TcpListener>)> = None;
    let mut listening = inner.listening.subscribe();
    loop {
        let listen = *listening.borrow_and_update();
        if listen {
            if listeners.is_none() {
                // Rebind after a pause: connecting fails while not listening, as with a stopped
                // server.
                let u = unix.take().unwrap_or_else(|| {
                    let _ = std::fs::remove_file(&socket);
                    std::os::unix::net::UnixListener::bind(&socket).expect("rebind socket")
                });
                u.set_nonblocking(true).expect("nonblocking");
                let t = tcp.take().or_else(|| tcp_addr.map(|a| std::net::TcpListener::bind(a).expect("rebind tcp")));
                let t = t.map(|l| {
                    l.set_nonblocking(true).expect("nonblocking");
                    TcpListener::from_std(l).expect("tcp listener")
                });
                listeners = Some((UnixListener::from_std(u).expect("unix listener"), t));
            }
        } else {
            listeners = None;
        }
        inner.set_bound(listen);
        let accept_unix = async {
            match &listeners {
                Some((u, _)) => u.accept().await.ok().map(|(s, _)| s),
                None => std::future::pending().await,
            }
        };
        let accept_tcp = async {
            match &listeners {
                Some((_, Some(t))) => t.accept().await.ok().map(|(s, _)| s),
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = inner.shutdown.notified() => return,
            _ = listening.changed() => {}
            stream = accept_unix => if let Some(stream) = stream {
                tokio::spawn(connection(inner.clone(), stream, false));
            },
            stream = accept_tcp => if let Some(stream) = stream {
                let _ = stream.set_nodelay(true);
                tokio::spawn(connection(inner.clone(), stream, true));
            },
        }
    }
}

async fn connection<S: AsyncRead + AsyncWrite + Unpin>(inner: Arc<Inner>, mut stream: S, tcp: bool) {
    // Subscribe before the handshake, then check `listening`: `set_listening(false)` turns it
    // off before it disconnects, so a connection still in its handshake sees one or the other.
    let mut disconnect = inner.disconnect.subscribe();
    if !*inner.listening.borrow() {
        return;
    }
    const PAIR: &[u8] = b"POST /api/pair/";
    const HISTORY: &[u8] = b"GET /api/history";
    const REWRITE: &[u8] = b"POST /api/rewrit";
    let mut head = [0u8; HISTORY.len()];
    let mut buffered = Vec::new();
    while buffered.len() < head.len() {
        let want = head.len() - buffered.len();
        match stream.read(&mut head[..want]).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buffered.extend_from_slice(&head[..n]),
        }
    }
    let stream = Prefixed { prefix: buffered, pos: 0, inner: stream };
    if stream.prefix.starts_with(PAIR) {
        return pair(&inner, stream).await;
    }
    if stream.prefix.starts_with(HISTORY) {
        return history(&inner, stream, tcp).await;
    }
    if stream.prefix.starts_with(REWRITE) {
        return rewrite(&inner, stream).await;
    }
    let mut auth = None;
    #[allow(clippy::result_large_err)] // the error type is tungstenite's
    let callback = |req: &Request, resp: Response| {
        auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).map(str::to_owned);
        Ok(resp)
    };
    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else { return };
    let conn_id = {
        let mut state = inner.state();
        state.connections += 1;
        state.connections
    };
    let send = |msg: &ServerMsg| Message::text(serde_json::to_string(msg).expect("serialise"));
    let hello = loop {
        match ws.next().await {
            Some(Ok(Message::Text(body))) => match serde_json::from_str::<ClientMsg>(&body) {
                Ok(ClientMsg::Hello(hello)) => break hello,
                _ => return,
            },
            Some(Ok(_)) => {}
            _ => return,
        }
    };
    // Like the server, which answers `hello` with every refusal.
    if tcp && auth.as_deref() != Some(&format!("Bearer {}", inner.cfg.token)) {
        let err = ErrorMsg::new(None, ErrorCode::Unauthorized, "unknown device token");
        let _ = ws.send(send(&ServerMsg::Error(err))).await;
        let _ = ws.close(None).await;
        return;
    }
    let (protocol, detail) = inner.state().protocol.unwrap_or((PROTOCOL_VERSION, true));
    if hello.protocol != protocol {
        let mut err = ErrorMsg::new(None, ErrorCode::Protocol, format!("the server speaks protocol {protocol}"));
        if detail {
            let detail = ProtocolDetail { protocol, server_version: "fake".into() };
            err.detail = Some(serde_json::to_value(detail).expect("serialise"));
        }
        let _ = ws.send(send(&ServerMsg::Error(err))).await;
        let _ = ws.close(None).await;
        return;
    }
    let device: String = if tcp { "fake-device".into() } else { "local:test".into() };
    let takes_settings = hello.accepts.contains(&Feature::Settings);
    let takes_limits = hello.accepts.contains(&Feature::Limits);
    let (settings, mut settings_rev, mut limits_rev) = {
        let mut state = inner.state();
        state.hellos.push(hello);
        (state.settings.clone(), state.settings_rev, state.limits.map_or(0, |(rev, _)| rev))
    };
    let welcome = WelcomeMsg {
        server_version: "fake".into(),
        device: device.clone(),
        limits: ServerLimits { max_recording_s: inner.cfg.max_recording_s },
        // Like servers before Opus, so `SeenSession::audio` is exactly what the client sent.
        codecs: vec![Codec::PcmS16le],
        settings: settings.filter(|_| takes_settings),
    };
    if ws.send(send(&ServerMsg::Welcome(welcome))).await.is_err() {
        return;
    }
    let mut replaced = inner.replaced.subscribe();
    let _ = inner.replaced.send((device.clone(), conn_id));
    let replaced_by_newer = |msg: Result<(String, u64), _>| matches!(msg, Ok((d, id)) if d == device && id > conn_id);

    let mut active: Option<(SessionId, bool)> = None; // (id, need_audio)
    let mut next_progress = tokio::time::Instant::now();
    loop {
        if inner.state().stalled {
            tokio::select! {
                _ = disconnect.recv() => break,
                msg = replaced.recv() => if replaced_by_newer(msg) { break } else { continue },
                _ = tokio::time::sleep(Duration::from_millis(10)) => continue,
            }
        }
        // Another connection may have resumed it.
        if let Some((id, _)) = active
            && !attached(&inner.state(), id, conn_id)
        {
            active = None;
        }
        let done_at = active.and_then(|(id, _)| match inner.state().registry.get(&id).map(|r| &r.state) {
            Some(RegState::Running { done_at, outcome }) if *outcome != Outcome::Hang => Some(*done_at),
            _ => None,
        });
        let mut out = Vec::new();
        {
            let state = inner.state();
            if takes_settings && state.settings_rev != settings_rev {
                settings_rev = state.settings_rev;
                let overrides = state.settings.clone().unwrap_or_else(|| serde_json::json!({}));
                out.push(ServerMsg::Settings(SettingsMsg { overrides }));
            }
            if let Some((rev, limits)) = state.limits
                && takes_limits
                && rev != limits_rev
            {
                limits_rev = rev;
                out.push(ServerMsg::Limits(limits));
            }
        }
        tokio::select! {
            // In order, so a disconnect wins over a message that arrived with it: under load this
            // task may first run after both, and after `set_listening(false)` no `start` may get in.
            biased;
            _ = disconnect.recv() => break,
            msg = replaced.recv() => if replaced_by_newer(msg) { break },
            _ = tokio::time::sleep(Duration::from_millis(10)) => {} // re-check `stalled`
            _ = tokio::time::sleep_until(next_progress), if active.is_some() => {
                next_progress += inner.cfg.progress_interval;
                let (id, _) = active.expect("checked");
                let state = inner.state();
                let (pstate, received) = match state.registry.get(&id) {
                    Some(reg) => (match reg.state {
                        RegState::Recording => ProgressState::Recording,
                        _ => ProgressState::Transcribing,
                    }, state.seen.iter().find(|s| s.id == id).map_or(0, |s| s.audio.len() as u64 / 16)),
                    None => (ProgressState::Recording, 0),
                };
                out.push(ServerMsg::Progress(ProgressMsg { session_id: id, state: pstate, received_ms: received }));
            }
            _ = tokio::time::sleep_until(done_at.map(Into::into).unwrap_or_else(tokio::time::Instant::now)), if done_at.is_some() => {
                let (id, _) = active.expect("checked");
                out.extend(finish(&inner, id));
                active = None;
            }
            msg = ws.next() => {
                let Some(Ok(msg)) = msg else { break };
                match msg {
                    Message::Binary(bytes) => {
                        if let Some((id, true)) = active {
                            let mut state = inner.state();
                            if attached(&state, id, conn_id)
                                && matches!(state.registry.get(&id).map(|r| &r.state), Some(RegState::Recording))
                            {
                                let samples = bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b));
                                state.seen(id).audio.extend(samples);
                            }
                        }
                    }
                    Message::Text(body) => {
                        let Ok(msg) = serde_json::from_str::<ClientMsg>(&body) else {
                            out.push(ServerMsg::Error(ErrorMsg::new(None, ErrorCode::BadRequest, "bad message")));
                            continue;
                        };
                        out.extend(on_client_msg(&inner, conn_id, &mut active, msg, &mut next_progress));
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
        for msg in out {
            if matches!(msg, ServerMsg::Ready(_)) && !inner.cfg.ready_delay.is_zero() {
                tokio::time::sleep(inner.cfg.ready_delay).await;
            }
            if ws.send(send(&msg)).await.is_err() {
                break;
            }
        }
    }
    if let Some((id, _)) = active
        && attached(&inner.state(), id, conn_id)
    {
        let mut state = inner.state();
        match state.registry.get_mut(&id) {
            Some(reg) if matches!(reg.state, RegState::Recording) => {
                state.registry.remove(&id);
            }
            Some(reg) => reg.conn = None,
            None => {}
        }
    }
    let _ = ws.close(None).await;
}

fn attached(state: &State, id: SessionId, conn_id: u64) -> bool {
    state.registry.get(&id).is_some_and(|reg| reg.conn == Some(conn_id))
}

fn on_client_msg(
    inner: &Inner,
    conn_id: u64,
    active: &mut Option<(SessionId, bool)>,
    msg: ClientMsg,
    next_progress: &mut tokio::time::Instant,
) -> Vec<ServerMsg> {
    let mut state = inner.state();
    match msg {
        ClientMsg::Start(start) => {
            let id = start.session_id;
            state.seen(id).starts.push(start.clone());
            if active.is_some() {
                return vec![ServerMsg::Error(ErrorMsg::new(Some(id), ErrorCode::BadRequest, "a session is active"))];
            }
            if let Some(code) = state.rejections.pop_front() {
                return vec![ServerMsg::Error(ErrorMsg::new(Some(id), code, format!("rejected: {code:?}")))];
            }
            let existing = state.registry.get(&id).map(|r| r.state.clone());
            if !start.resume && existing.is_some() {
                return vec![ServerMsg::Error(ErrorMsg::new(Some(id), ErrorCode::BadRequest, "session id reused"))];
            }
            *next_progress = tokio::time::Instant::now() + inner.cfg.progress_interval;
            let ready = |resumed, need_audio| {
                ServerMsg::Ready(ReadyMsg { session_id: id, model_state: inner.cfg.model_state, resumed, need_audio })
            };
            match existing {
                Some(RegState::Finished(fin)) if start.resume => {
                    vec![ready(true, false), ServerMsg::Final(fin)]
                }
                Some(RegState::Running { .. }) if start.resume => {
                    state.registry.get_mut(&id).expect("exists").conn = Some(conn_id);
                    *active = Some((id, false));
                    vec![ready(true, false)]
                }
                _ => {
                    let history_id = state.next_history + 1;
                    state.next_history = history_id;
                    state.registry.insert(id, Reg { state: RegState::Recording, history_id, conn: Some(conn_id) });
                    state.seen(id).audio.clear();
                    *active = Some((id, true));
                    vec![ready(false, true)]
                }
            }
        }
        ClientMsg::Stop(stop) => {
            let id = stop.session_id;
            if active.map(|(a, _)| a) != Some(id) {
                return vec![];
            }
            let received = state.seen(id).audio.len() as u64;
            state.seen(id).stop_samples = Some(stop.samples);
            if !(stop.samples <= received && received < stop.samples + FRAME_SAMPLES as u64) {
                state.registry.remove(&id);
                *active = None;
                let msg = format!("stop says {} samples, received {received}", stop.samples);
                return vec![ServerMsg::Error(ErrorMsg::new(Some(id), ErrorCode::BadAudio, msg))];
            }
            let outcome =
                state.outcomes.pop_front().unwrap_or_else(|| Outcome::Final(format!("heard {} ms", stop.samples / 16)));
            let done_at = Instant::now() + inner.cfg.final_delay;
            if let Some(reg) = state.registry.get_mut(&id) {
                reg.state = RegState::Running { done_at, outcome };
            }
            vec![]
        }
        ClientMsg::Cancel(cancel) => {
            let id = cancel.session_id;
            if active.map(|(a, _)| a) != Some(id) {
                return vec![];
            }
            state.registry.remove(&id);
            state.seen(id).cancelled = true;
            *active = None;
            vec![ServerMsg::Cancelled(CancelledMsg { session_id: id })]
        }
        ClientMsg::Report(report) => {
            state.reports.push(report);
            vec![]
        }
        ClientMsg::Hello(_) => vec![],
    }
}

fn finish(inner: &Inner, id: SessionId) -> Option<ServerMsg> {
    let mut state = inner.state();
    let reg = state.registry.get_mut(&id)?;
    let RegState::Running { outcome, .. } = reg.state.clone() else { return None };
    let (text, warning) = match outcome {
        Outcome::Final(text) => (text, None),
        Outcome::Warned { text, warning } => (text, Some(warning)),
        Outcome::Error(code) => {
            state.registry.remove(&id);
            return Some(ServerMsg::Error(ErrorMsg::new(Some(id), code, format!("failed: {code:?}"))));
        }
        Outcome::Hang => return None,
    };
    let fin = Box::new(FinalMsg {
        session_id: id,
        history_id: reg.history_id,
        r#final: Final { text: text.clone(), raw_text: text.trim().into(), edits: vec![], language: "en".into() },
        timings: ServerTimings { attempts: 1, ..ServerTimings::default() },
        trace: None,
        warning,
    });
    reg.state = RegState::Finished(fin.clone());
    reg.conn = None;
    state.seen(id).final_text = Some(text);
    Some(ServerMsg::Final(fin))
}

async fn read_request<S: AsyncRead + Unpin>(stream: &mut S) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
        let len = header(&head, "content-length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
        if buf.len() >= end + 4 + len {
            return Some((head, buf[end + 4..end + 4 + len].to_vec()));
        }
    }
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

async fn respond<S: AsyncWrite + Unpin>(mut stream: S, status: &str, json: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{json}",
        json.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn history<S: AsyncRead + AsyncWrite + Unpin>(inner: &Inner, mut stream: S, tcp: bool) {
    let Some((head, _)) = read_request(&mut stream).await else { return };
    while inner.state().stalled {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let path = head.split_whitespace().nth(1).unwrap_or_default().to_owned();
    let authorised = !tcp || header(&head, "authorization") == Some(&format!("Bearer {}", inner.cfg.token));
    let (status, json) = {
        let mut state = inner.state();
        state.history_requests.push(path);
        if authorised {
            ("200 OK", serde_json::to_string(&state.history))
        } else {
            let error = ApiError { code: ApiErrorCode::Unauthorized, message: "unknown device token".into() };
            ("401 Unauthorized", serde_json::to_string(&error))
        }
    };
    respond(stream, status, &json.expect("serialise")).await;
}

async fn rewrite<S: AsyncRead + AsyncWrite + Unpin>(inner: &Inner, mut stream: S) {
    let Some((_, body)) = read_request(&mut stream).await else { return };
    inner.state().rewrites_read += 1;
    while inner.state().stalled {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (status, json) = {
        let mut state = inner.state();
        if let Ok(request) = serde_json::from_slice::<RewriteRequest>(&body) {
            state.rewrite_requests.push(request);
        }
        match state.rewrites.pop_front() {
            Some(Ok(text)) => ("200 OK", serde_json::to_string(&Rewritten { text })),
            Some(Err(error)) => ("400 Bad Request", serde_json::to_string(&error)),
            None => (
                "404 Not Found",
                serde_json::to_string(&ApiError { code: ApiErrorCode::NotFound, message: "no such route".into() }),
            ),
        }
    };
    respond(stream, status, &json.expect("serialise")).await;
}

async fn pair<S: AsyncRead + AsyncWrite + Unpin>(inner: &Inner, mut stream: S) {
    let Some((head, body)) = read_request(&mut stream).await else { return };
    let auto = head.starts_with("POST /api/pair/auto ");
    let (status, json) = match serde_json::from_slice::<PairRedeem>(&body) {
        // Like a server whose auto_pair lists this machine.
        _ if auto => (
            "200 OK",
            serde_json::to_string(&PairRedeemed {
                device_id: "fake-device".into(),
                token: psst_proto::Token::new(inner.cfg.token.clone()),
            }),
        ),
        Ok(req) if req.code == inner.cfg.pair_code => (
            "200 OK",
            serde_json::to_string(&PairRedeemed {
                device_id: "fake-device".into(),
                token: psst_proto::Token::new(inner.cfg.token.clone()),
            }),
        ),
        Ok(_) => (
            "403 Forbidden",
            serde_json::to_string(&ApiError { code: ApiErrorCode::Forbidden, message: "wrong code".into() }),
        ),
        Err(_) => (
            "400 Bad Request",
            serde_json::to_string(&ApiError { code: ApiErrorCode::BadRequest, message: "bad body".into() }),
        ),
    };
    respond(stream, status, &json.expect("serialise")).await;
}

struct Prefixed<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for Prefixed<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.pos < self.prefix.len() {
            let n = (self.prefix.len() - self.pos).min(buf.remaining());
            let start = self.pos;
            buf.put_slice(&self.prefix[start..start + n]);
            self.pos += n;
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Prefixed<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
