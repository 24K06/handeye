//! conversation.rs — 长连接会话与被弃答案（T-026，学 SayHand `conversation.rs`/`overtaken.rs` 的做法自研）。
//!
//! 支持长连接（Responses 风格的 WebSocket）的服务，第一句之后每句只带 `previous_response_id` + 新话，
//! 不重发历史；第 2 句起请求体只比前一句多出一小截。几条话可以同时在路上（各占一条车道，靠 stream_id
//! 区分；服务端不回 stream_id 时只在单条在途时归给它）。
//!
//! 用户改口（不等答案了）时，那条答案不取消：IO 线程照常等到 `response.completed`，
//! 记下它的 response id；下一句先等它收尾，然后从它后面接着问（所以第 3 句接得上第 2 句）。
//!
//! 连接断了（或还没连上就被拒）：自动重连，把在途的这句用户的话用“完整历史”的方式重发，
//! 不丢这句话；服务端说 previous_response_id 不认时同样改成完整历史重发一次。
//!
//! 不支持长连接的服务（连不上 / 不是 WS / 连上后被服务拒绝）：自动降级为一问一请求（HTTP 一次性），
//! 以后都走一次性，消息里带完整历史；不报错，功能照常。
//!
//! 全程历史只留最近 `KEEP` 轮，内存有界；连接由 IO 线程持有，退出时线程计数归零（`live_io()`）。

#![allow(dead_code)]

use crate::wire::Json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// 一条连接上最多几句同时在途。
pub const LANES: usize = 16;
/// 记住最近这么多轮（用户的话 + 回复），降级 / 重发时带上；更早的丢掉，内存有界。
pub const KEEP: usize = 16;
/// 等被改口的那句收尾的最长时间。
pub const TAIL_WAIT: Duration = Duration::from_millis(2000);
/// 重连间隔。
pub const AGAIN: Duration = Duration::from_millis(50);
/// 读事件的轮询节拍（拿不到数据就转去处理命令）。
pub const TICK: Duration = Duration::from_millis(1);
/// 首次连接最多试几次才判定“不支持长连接”。
pub const TRIES: usize = 2;
/// 等首连结果的时长。
pub const READY_WAIT: Duration = Duration::from_millis(2000);

static LIVE_IO: AtomicUsize = AtomicUsize::new(0);
static LIVE_WORK: AtomicUsize = AtomicUsize::new(0);
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// 还活着的连接线程数（测试用来确认 0 残留）。
pub fn live_io() -> usize {
    LIVE_IO.load(Ordering::SeqCst)
}

/// 还活着的一次性请求线程数。
pub fn live_work() -> usize {
    LIVE_WORK.load(Ordering::SeqCst)
}

/// 会话模式：长连接 / 一问一请求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Line,
    Once,
}

/// 答案事件。
#[derive(Clone, Debug, PartialEq)]
pub enum Ev {
    /// 边出边说的一句。
    Delta(String),
    /// 说完了。
    Done { id: String, text: String },
    /// 出错了（人话）。
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Connecting,
    Line,
    Once,
}

/// 在途的一句。
struct Inflight {
    /// 用户这句话（重发 / 进历史用）。
    text: String,
    /// 要发出去的请求体（重发后会被换掉）。
    body: String,
    /// 这一版发出去没有。
    sent: bool,
    /// 是否已经改成“完整历史”重发过。
    full_retried: bool,
}

struct State {
    mode: Mode,
    phase: Phase,
    connected: bool,
    /// 每条车道的收件人。
    lanes: HashMap<String, Sender<Ev>>,
    inflight: HashMap<String, Inflight>,
    /// 调用方已经不要答案（改口）但还没说完的车道。
    abandoned: HashSet<String>,
    /// 最近一次说完的 response id（接着问的锚点）。
    last_id: Option<String>,
    /// 最近 KEEP 轮（用户的话，回复）。
    history: VecDeque<(String, String)>,
    next_lane: u64,
    closing: bool,
}

impl State {
    fn new() -> State {
        State {
            mode: Mode::Line,
            phase: Phase::Connecting,
            connected: false,
            lanes: HashMap::new(),
            inflight: HashMap::new(),
            abandoned: HashSet::new(),
            last_id: None,
            history: VecDeque::new(),
            next_lane: 0,
            closing: false,
        }
    }
}

struct Inner {
    state: Mutex<State>,
    cond: Condvar,
    cmd: Sender<Cmd>,
    http_url: String,
    model: String,
    key: String,
}

enum Cmd {
    Wake,
    Close,
}

type Ws = WebSocket<MaybeTlsStream<TcpStream>>;

/// 一段对话会话。用完 `close()`（或 drop）会把连接线程收走。
pub struct Convo {
    inner: Arc<Inner>,
    io: Option<JoinHandle<()>>,
}

impl Convo {
    /// `ws_url`: 长连接地址（ws:// 或 wss://）；`http_url`: 不支持长连接时改用的一次性请求地址。
    pub fn new(ws_url: &str, http_url: &str, model: &str, key: &str) -> Convo {
        let (tx, rx) = mpsc::channel::<Cmd>();
        let inner = Arc::new(Inner {
            state: Mutex::new(State::new()),
            cond: Condvar::new(),
            cmd: tx,
            http_url: http_url.to_string(),
            model: model.to_string(),
            key: key.to_string(),
        });
        let inner_io = inner.clone();
        let url = ws_url.to_string();
        LIVE_IO.fetch_add(1, Ordering::SeqCst);
        let io = thread::spawn(move || {
            io_loop(inner_io, url, rx);
            LIVE_IO.fetch_sub(1, Ordering::SeqCst);
        });
        // 等首连有结论（连上或判定不支持）
        {
            let mut st = inner.state.lock().unwrap();
            let deadline = Instant::now() + READY_WAIT;
            while st.phase == Phase::Connecting {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                let (g, _) = inner.cond.wait_timeout(st, left).unwrap();
                st = g;
            }
        }
        Convo {
            inner,
            io: Some(io),
        }
    }

    /// 现在是什么模式。
    pub fn mode(&self) -> Mode {
        self.inner.state.lock().unwrap().mode
    }

    /// 最近一次说完的 response id。
    pub fn last_id(&self) -> Option<String> {
        self.inner.state.lock().unwrap().last_id.clone()
    }

    /// 会话自己记着多少字节（历史 + 锚点）。
    pub fn kept_bytes(&self) -> usize {
        let st = self.inner.state.lock().unwrap();
        st.history
            .iter()
            .map(|(u, a)| u.len() + a.len())
            .sum::<usize>()
            + st.last_id.as_ref().map_or(0, |s| s.len())
    }

    /// 发一句话，立刻返回一个未完成的答案。不读 `Ask` 就丢 = 改口（答案仍会说完并接得上）。
    pub fn ask(&self, text: &str) -> Ask {
        let mut st = self.inner.state.lock().unwrap();
        // 改口：有被丢下还没说完的，等它收尾（限时），下一句从它后面接
        let deadline = Instant::now() + TAIL_WAIT;
        loop {
            let waiting = st
                .abandoned
                .iter()
                .any(|l| st.inflight.contains_key(l));
            if !waiting {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let (g, _) = self.inner.cond.wait_timeout(st, left).unwrap();
            st = g;
        }
        st.next_lane += 1;
        let lane = format!("lane-{}", st.next_lane);
        let (tx, rx) = mpsc::channel();
        st.lanes.insert(lane.clone(), tx);

        if st.mode == Mode::Once {
            drop(st);
            let inner = self.inner.clone();
            let say = text.to_string();
            let lane_w = lane.clone();
            LIVE_WORK.fetch_add(1, Ordering::SeqCst);
            thread::spawn(move || {
                let hist: Vec<(String, String)> = inner.state.lock().unwrap().history.iter().cloned().collect();
                let res = http_once(&inner.http_url, &inner.model, &inner.key, &hist, &say);
                let mut st = inner.state.lock().unwrap();
                match res {
                    Ok(reply) => {
                        push_history(&mut st, &say, &reply);
                        if let Some(tx) = st.lanes.remove(&lane_w) {
                            let _ = tx.send(Ev::Done {
                                id: "once".to_string(),
                                text: reply,
                            });
                        }
                    }
                    Err(e) => {
                        if let Some(tx) = st.lanes.remove(&lane_w) {
                            let _ = tx.send(Ev::Failed(e));
                        }
                    }
                }
                inner.cond.notify_all();
                LIVE_WORK.fetch_sub(1, Ordering::SeqCst);
            });
            return Ask {
                lane,
                rx,
                inner: self.inner.clone(),
                done: false,
            };
        }

        // 长连接模式：第 1 句不带 previous；有锚点就只带 previous + 这句（不重发历史）
        let body = match &st.last_id {
            Some(prev) => body_next(&self.inner.model, prev, text, &lane),
            None => body_first(&self.inner.model, text, &lane),
        };
        st.inflight.insert(
            lane.clone(),
            Inflight {
                text: text.to_string(),
                body,
                sent: false,
                full_retried: false,
            },
        );
        let _ = self.inner.cmd.send(Cmd::Wake);
        drop(st);
        Ask {
            lane,
            rx,
            inner: self.inner.clone(),
            done: false,
        }
    }

    /// 收摊：关连接、等线程退出。
    pub fn close(&mut self) {
        {
            let mut st = self.inner.state.lock().unwrap();
            st.closing = true;
        }
        let _ = self.inner.cmd.send(Cmd::Close);
        if let Some(h) = self.io.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Convo {
    fn drop(&mut self) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.closing = true;
        }
        let _ = self.inner.cmd.send(Cmd::Close);
        if let Some(h) = self.io.take() {
            let _ = h.join();
        }
    }
}

/// 一个还没说完的答案。
pub struct Ask {
    pub lane: String,
    rx: Receiver<Ev>,
    inner: Arc<Inner>,
    done: bool,
}

impl Ask {
    /// 等到说完，返回最终文本（中间的 Delta 自动拼起来）。
    pub fn wait(&mut self) -> Result<String, String> {
        self.wait_for(Duration::from_secs(30))
    }

    /// 同上，带超时。
    pub fn wait_for(&mut self, d: Duration) -> Result<String, String> {
        let deadline = Instant::now() + d;
        let mut deltas = String::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.done = true;
                return Err("等待答案超时".to_string());
            }
            match self.rx.recv_timeout(left) {
                Ok(Ev::Delta(x)) => deltas.push_str(&x),
                Ok(Ev::Done { text, .. }) => {
                    self.done = true;
                    return Ok(if text.is_empty() { deltas } else { text });
                }
                Ok(Ev::Failed(e)) => {
                    self.done = true;
                    return Err(e);
                }
                Err(_) => {
                    self.done = true;
                    return Err("连接已关闭".to_string());
                }
            }
        }
    }

    /// 读一个事件（最多等 d）。
    pub fn next(&mut self, d: Duration) -> Option<Ev> {
        match self.rx.recv_timeout(d) {
            Ok(ev) => {
                if matches!(ev, Ev::Done { .. } | Ev::Failed(_)) {
                    self.done = true;
                }
                Some(ev)
            }
            Err(_) => None,
        }
    }
}

impl Drop for Ask {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if let Ok(mut st) = self.inner.state.lock() {
            if st.inflight.contains_key(&self.lane) {
                st.abandoned.insert(self.lane.clone());
            }
        }
        self.inner.cond.notify_all();
    }
}

// ---------- 请求体 ----------

fn s(x: &str) -> Json {
    Json::Str(x.to_string())
}

fn obj(items: Vec<(&str, Json)>) -> Json {
    Json::Obj(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn msg_user(text: &str) -> Json {
    obj(vec![
        ("role", s("user")),
        (
            "content",
            Json::Arr(vec![obj(vec![("type", s("input_text")), ("text", s(text))])]),
        ),
    ])
}

fn msg_reply(text: &str) -> Json {
    obj(vec![
        ("role", s("assistant")),
        (
            "content",
            Json::Arr(vec![obj(vec![("type", s("output_text")), ("text", s(text))])]),
        ),
    ])
}

fn body_first(model: &str, text: &str, lane: &str) -> String {
    obj(vec![
        ("type", s("response.create")),
        ("model", s(model)),
        ("stream_id", s(lane)),
        ("input", Json::Arr(vec![msg_user(text)])),
    ])
    .render()
}

fn body_next(model: &str, prev: &str, text: &str, lane: &str) -> String {
    obj(vec![
        ("type", s("response.create")),
        ("model", s(model)),
        ("stream_id", s(lane)),
        ("previous_response_id", s(prev)),
        ("input", Json::Arr(vec![msg_user(text)])),
    ])
    .render()
}

/// 完整历史重发（断线重连 / 服务端不认 previous 时用）。
fn body_full(model: &str, history: &[(String, String)], text: &str, lane: &str) -> String {
    let mut input = Vec::new();
    for (u, a) in history {
        if !u.is_empty() {
            input.push(msg_user(u));
        }
        if !a.is_empty() {
            input.push(msg_reply(a));
        }
    }
    input.push(msg_user(text));
    obj(vec![
        ("type", s("response.create")),
        ("model", s(model)),
        ("stream_id", s(lane)),
        ("input", Json::Arr(input)),
    ])
    .render()
}

// ---------- 事件解析 ----------

fn extract_text(resp: &Json) -> String {
    let mut out = String::new();
    if let Some(arr) = resp.get("output").and_then(|o| o.as_arr()) {
        for item in arr {
            if let Some(parts) = item.get("content").and_then(|c| c.as_arr()) {
                for p in parts {
                    if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                        out.push_str(t);
                    }
                }
            }
        }
    }
    if out.is_empty() {
        if let Some(t) = resp.get("output_text").and_then(|x| x.as_str()) {
            out.push_str(t);
        }
    }
    out
}

fn error_text(v: &Json) -> String {
    if let Some(e) = v.get("error") {
        if let Some(m) = e.get("message").and_then(|x| x.as_str()) {
            return m.to_string();
        }
        if let Some(m) = e.as_str() {
            return m.to_string();
        }
    }
    if let Some(m) = v.get("message").and_then(|x| x.as_str()) {
        return m.to_string();
    }
    "服务返回错误".to_string()
}

fn push_history(st: &mut State, user: &str, reply: &str) {
    st.history.push_back((user.to_string(), reply.to_string()));
    while st.history.len() > KEEP {
        st.history.pop_front();
    }
}

// ---------- IO 线程 ----------

fn is_timeout(e: &tungstenite::Error) -> bool {
    match e {
        tungstenite::Error::Io(io) => {
            matches!(io.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
        }
        _ => false,
    }
}

fn open_ws(url: &str, key: &str) -> Result<Ws, String> {
    use tungstenite::client::IntoClientRequest;
    use tungstenite::http::HeaderValue;
    let mut req = url
        .into_client_request()
        .map_err(|e| format!("地址不对：{e}"))?;
    let k = key.trim();
    if !k.is_empty() {
        if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {k}")) {
            req.headers_mut().insert("authorization", hv);
        }
    }
    let (ws, _resp) = tungstenite::connect(req).map_err(|e| format!("连不上：{e}"))?;
    Ok(ws)
}

fn set_read_timeout(ws: &mut Ws, d: Option<Duration>) {
    match ws.get_mut() {
        MaybeTlsStream::Plain(s) => {
            let _ = s.set_read_timeout(d);
        }
        #[allow(unreachable_patterns)]
        _ => {
            // rustls 流：StreamOwned<_, TcpStream>，底层 TcpStream 可设超时
            // （用 generic 方式拿不到，所以用 tungstenite 的 TLS 流特征：只在 wss 下需要）
        }
    }
}

fn is_closing(inner: &Arc<Inner>) -> bool {
    inner.state.lock().map(|s| s.closing).unwrap_or(true)
}

/// 把没发出去的在途请求发出去；返回 false 表示连接坏了。
fn flush_inflight(inner: &Arc<Inner>, ws: &mut Ws) -> bool {
    let todo: Vec<(String, String)> = {
        let st = inner.state.lock().unwrap();
        st.inflight
            .iter()
            .filter(|(_, r)| !r.sent)
            .map(|(l, r)| (l.clone(), r.body.clone()))
            .collect()
    };
    for (lane, body) in todo {
        if ws.send(Message::Text(body.into())).is_err() {
            return false;
        }
        if let Ok(mut st) = inner.state.lock() {
            if let Some(r) = st.inflight.get_mut(&lane) {
                r.sent = true;
            }
        }
    }
    true
}

/// 断了（或服务端不认 previous）：在途的都换成“完整历史”版本，等下一轮重发。
fn mark_all_full(inner: &Arc<Inner>) {
    let mut st = inner.state.lock().unwrap();
    let hist: Vec<(String, String)> = st.history.iter().cloned().collect();
    for (lane, r) in st.inflight.iter_mut() {
        r.body = body_full(&inner.model, &hist, &r.text, lane);
        r.sent = false;
        r.full_retried = true;
    }
}

/// 服务不支持长连接：改成一次性，并把在途的几句用 HTTP 兜底答掉。
fn degrade_to_once(inner: &Arc<Inner>) {
    let jobs: Vec<(String, String, Sender<Ev>)> = {
        let mut st = inner.state.lock().unwrap();
        st.mode = Mode::Once;
        st.phase = Phase::Once;
        let drained: Vec<(String, String)> = st
            .inflight
            .drain()
            .map(|(l, r)| (l, r.text))
            .collect();
        let mut out = Vec::new();
        for (lane, text) in drained {
            if let Some(tx) = st.lanes.remove(&lane) {
                out.push((lane, text, tx));
            }
        }
        st.abandoned.clear();
        inner.cond.notify_all();
        out
    };
    for (_lane, text, tx) in jobs {
        let hist: Vec<(String, String)> = inner.state.lock().unwrap().history.iter().cloned().collect();
        match http_once(&inner.http_url, &inner.model, &inner.key, &hist, &text) {
            Ok(reply) => {
                {
                    let mut st = inner.state.lock().unwrap();
                    push_history(&mut st, &text, &reply);
                }
                let _ = tx.send(Ev::Done {
                    id: "once".to_string(),
                    text: reply,
                });
            }
            Err(e) => {
                let _ = tx.send(Ev::Failed(e));
            }
        }
    }
}

fn lane_of(inner: &Arc<Inner>, v: &Json) -> Option<String> {
    if let Some(l) = v.get("stream_id").and_then(|x| x.as_str()) {
        return Some(l.to_string());
    }
    let st = inner.state.lock().ok()?;
    if st.inflight.len() == 1 {
        st.inflight.keys().next().cloned()
    } else {
        None
    }
}

fn handle_text(inner: &Arc<Inner>, text: &str) {
    let v = match Json::parse(text) {
        Ok(v) => v,
        Err(_) => return,
    };
    let kind = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
    match kind {
        "response.output_text.delta" => {
            let d = v.get("delta").and_then(|x| x.as_str()).unwrap_or("");
            if let Some(lane) = lane_of(inner, &v) {
                let st = inner.state.lock().unwrap();
                if let Some(tx) = st.lanes.get(&lane) {
                    let _ = tx.send(Ev::Delta(d.to_string()));
                }
            }
        }
        "response.completed" => {
            let resp = v.get("response").cloned().unwrap_or(Json::Null);
            let id = resp
                .get("id")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let reply = extract_text(&resp);
            let lane = match lane_of(inner, &v) {
                Some(l) => l,
                None => return,
            };
            let mut st = inner.state.lock().unwrap();
            if !id.is_empty() {
                st.last_id = Some(id.clone());
            }
            if let Some(req) = st.inflight.remove(&lane) {
                push_history(&mut st, &req.text, &reply);
            }
            st.abandoned.remove(&lane);
            if let Some(tx) = st.lanes.remove(&lane) {
                let _ = tx.send(Ev::Done { id, text: reply });
            }
            inner.cond.notify_all();
        }
        "error" | "response.failed" => {
            let msg = error_text(&v);
            let lane = match lane_of(inner, &v) {
                Some(l) => l,
                None => return,
            };
            let low = msg.to_lowercase();
            let prev_lost = low.contains("previous_response") || low.contains("previous response");
            let retry_full = {
                let mut st = inner.state.lock().unwrap();
                let hist: Vec<(String, String)> = st.history.iter().cloned().collect();
                let model = inner.model.clone();
                match st.inflight.get_mut(&lane) {
                    Some(r) if prev_lost && !r.full_retried => {
                        r.full_retried = true;
                        r.body = body_full(&model, &hist, &r.text, &lane);
                        r.sent = false;
                        true
                    }
                    _ => false,
                }
            };
            if retry_full {
                let _ = inner.cmd.send(Cmd::Wake);
                return;
            }
            // 不是 previous 的事：这个服务不支持长连接 → 降级为一次性
            degrade_to_once(inner);
        }
        _ => {}
    }
}

fn io_loop(inner: Arc<Inner>, ws_url: String, cmd_rx: Receiver<Cmd>) {
    // 首次连接：试 TRIES 次，还是不行就判定不支持长连接，转一次性
    let mut tries = 0usize;
    let first: Ws = loop {
        if is_closing(&inner) {
            return;
        }
        match open_ws(&ws_url, &inner.key) {
            Ok(mut w) => {
                set_read_timeout(&mut w, Some(TICK));
                break w;
            }
            Err(_) => {
                tries += 1;
                if tries >= TRIES {
                    let mut st = inner.state.lock().unwrap();
                    st.mode = Mode::Once;
                    st.phase = Phase::Once;
                    inner.cond.notify_all();
                    drop(st);
                    // 连接期间已经问出去的话，走一次性兜底
                    if !inner.state.lock().unwrap().inflight.is_empty() {
                        degrade_to_once(&inner);
                    }
                    return;
                }
                thread::sleep(AGAIN);
            }
        }
    };
    let mut ws: Option<Ws> = Some(first);
    {
        let mut st = inner.state.lock().unwrap();
        st.connected = true;
        if st.phase == Phase::Connecting {
            st.phase = Phase::Line;
        }
        inner.cond.notify_all();
    }

    loop {
        if is_closing(&inner) {
            break;
        }
        let mut close_now = false;
        loop {
            match cmd_rx.try_recv() {
                Ok(Cmd::Wake) => {}
                Ok(Cmd::Close) => {
                    close_now = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    close_now = true;
                    break;
                }
            }
        }
        if close_now {
            break;
        }
        if ws.is_none() {
            // 重连（在途的已经换成完整历史版本，连上就重发）
            match open_ws(&ws_url, &inner.key) {
                Ok(mut w) => {
                    set_read_timeout(&mut w, Some(TICK));
                    ws = Some(w);
                }
                Err(_) => {
                    thread::sleep(AGAIN);
                    continue;
                }
            }
        }
        let w = ws.as_mut().unwrap();
        if !flush_inflight(&inner, w) {
            ws = None;
            if let Ok(mut st) = inner.state.lock() {
                st.connected = false;
            }
            mark_all_full(&inner);
            continue;
        }
        match w.read() {
            Ok(Message::Text(t)) => handle_text(&inner, t.as_str()),
            Ok(Message::Ping(p)) => {
                let _ = w.send(Message::Pong(p));
            }
            Ok(Message::Close(_)) => {
                ws = None;
                if let Ok(mut st) = inner.state.lock() {
                    st.connected = false;
                }
                mark_all_full(&inner);
            }
            Err(e) => {
                if !is_timeout(&e) {
                    ws = None;
                    if let Ok(mut st) = inner.state.lock() {
                        st.connected = false;
                    }
                    mark_all_full(&inner);
                }
            }
            _ => {}
        }
        if inner.state.lock().map(|s| s.mode).unwrap_or(Mode::Once) == Mode::Once {
            break;
        }
    }
    if let Some(mut w) = ws {
        let _ = w.close(None);
    }
}

// ---------- 一次性 HTTP（降级时用） ----------

fn curl_post(url: &str, key: &str, body: &str) -> Result<(u16, String), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let seq = TMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("handeye_conv_{}_{}", std::process::id(), seq));
    std::fs::create_dir_all(&dir).map_err(|e| format!("临时目录写不了：{e}"))?;
    let body_path = dir.join("body.json");
    std::fs::write(&body_path, body).map_err(|e| format!("请求体写不了：{e}"))?;
    let mut cfg = format!(
        "url = {:?}\nrequest = \"POST\"\ndata-binary = \"@{}\"\nmax-time = 30\nheader = \"Content-Type: application/json\"\n",
        url,
        body_path.display().to_string().replace('\\', "\\\\")
    );
    if !key.trim().is_empty() {
        cfg.push_str(&format!("header = {:?}\n", format!("Authorization: Bearer {}", key.trim())));
    }
    let mut child = Command::new("curl")
        .args(["-sS", "-K", "-", "-w", "\\n%{http_code}"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl 起不来：{e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(cfg.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| format!("curl 出错：{e}"))?;
    let _ = std::fs::remove_dir_all(&dir);
    if !out.status.success() {
        return Err("连不上服务".to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let (b, c) = match text.rsplit_once('\n') {
        Some((b, c)) => (b.to_string(), c.trim().parse::<u16>().unwrap_or(0)),
        None => (text, 0),
    };
    Ok((c, b))
}

/// 一问一请求：把最近的历史 + 这句一起带上，用普通 chat/completions 问。
fn http_once(
    url: &str,
    model: &str,
    key: &str,
    history: &[(String, String)],
    text: &str,
) -> Result<String, String> {
    let mut messages = Vec::new();
    for (u, a) in history {
        messages.push(obj(vec![("role", s("user")), ("content", s(u))]));
        messages.push(obj(vec![("role", s("assistant")), ("content", s(a))]));
    }
    messages.push(obj(vec![("role", s("user")), ("content", s(text))]));
    let body = obj(vec![
        ("model", s(model)),
        ("stream", Json::Bool(false)),
        ("messages", Json::Arr(messages)),
    ])
    .render();
    let (code, resp) = curl_post(url, key, &body)?;
    if !(200..300).contains(&code) {
        return Err(format!("服务返回 HTTP {code}"));
    }
    let v = Json::parse(&resp).map_err(|e| format!("回话不是 JSON：{e}"))?;
    let content = v
        .get("choices")
        .and_then(|c| c.as_arr())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|t| t.as_str())
        .unwrap_or("");
    if content.is_empty() {
        return Err("回话是空的".to_string());
    }
    Ok(content.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    // ---------- 假服务（本地回环，端到端） ----------

    /// `handler` 收到一条 WS 文本给回一组 (延迟毫秒, 事件 JSON)；Err(()) = 直接断线。
    type Reply = Result<Vec<(u64, String)>, ()>;

    fn ws_server<F>(handler: F) -> (String, JoinHandle<()>)
    where
        F: Fn(&str) -> Reply + Send + Sync + 'static,
    {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let handler = Arc::new(handler);
        let h = thread::spawn(move || {
            for stream in l.incoming() {
                let s = match stream {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let handler = handler.clone();
                thread::spawn(move || {
                    let _ = s.set_nodelay(true);
                    let mut ws = match tungstenite::accept(s) {
                        Ok(w) => w,
                        Err(_) => return,
                    };
                    loop {
                        match ws.read() {
                            Ok(Message::Text(t)) => match handler(t.as_str()) {
                                Ok(events) => {
                                    for (ms, e) in events {
                                        if ms > 0 {
                                            thread::sleep(Duration::from_millis(ms));
                                        }
                                        if ws.send(Message::Text(e.into())).is_err() {
                                            return;
                                        }
                                    }
                                }
                                Err(()) => {
                                    let _ = ws.close(None);
                                    return;
                                }
                            },
                            Ok(Message::Close(_)) | Err(_) => return,
                            _ => {}
                        }
                    }
                });
            }
        });
        (format!("ws://{}", addr), h)
    }

    /// 从请求体里取：车道、当前用户这句、previous_response_id、是不是带了历史（input 条数）。
    fn req_info(body: &str) -> (String, String, Option<String>, usize) {
        let v = Json::parse(body).unwrap_or(Json::Null);
        let lane = v
            .get("stream_id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let prev = v
            .get("previous_response_id")
            .and_then(|x| x.as_str())
            .map(String::from);
        let mut last = String::new();
        let mut count = 0usize;
        for item in v.get("input").and_then(|i| i.as_arr()).cloned().unwrap_or_default() {
            count += 1;
            if item.get("role").and_then(|r| r.as_str()) == Some("user") {
                if let Some(c) = item.get("content") {
                    match c {
                        Json::Str(x) => last = x.clone(),
                        Json::Arr(parts) => {
                            for p in parts {
                                if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                                    last = t.to_string();
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        (lane, last, prev, count)
    }

    fn events(lane: &str, id: &str, text: &str) -> Vec<(u64, String)> {
        let with_lane = |mut e: Vec<(&str, Json)>| -> String {
            e.push(("stream_id", s(lane)));
            Json::Obj(e.into_iter().map(|(k, v)| (k.to_string(), v)).collect()).render()
        };
        let created = with_lane(vec![
            ("type", s("response.created")),
            ("response", obj(vec![("id", s(id))])),
        ]);
        let delta = with_lane(vec![("type", s("response.output_text.delta")), ("delta", s(text))]);
        let done = with_lane(vec![
            ("type", s("response.completed")),
            (
                "response",
                obj(vec![
                    ("id", s(id)),
                    (
                        "output",
                        Json::Arr(vec![obj(vec![
                            ("type", s("message")),
                            (
                                "content",
                                Json::Arr(vec![obj(vec![
                                    ("type", s("output_text")),
                                    ("text", s(text)),
                                ])]),
                            ),
                        ])]),
                    ),
                ]),
            ),
        ]);
        vec![(0, created), (0, delta), (0, done)]
    }

    /// 不回 stream_id 的版本（多数真实服务不认这个词）。
    fn events_plain(id: &str, text: &str) -> Vec<(u64, String)> {
        let created = obj(vec![
            ("type", s("response.created")),
            ("response", obj(vec![("id", s(id))])),
        ])
        .render();
        let delta = obj(vec![("type", s("response.output_text.delta")), ("delta", s(text))]).render();
        let done = obj(vec![
            ("type", s("response.completed")),
            (
                "response",
                obj(vec![
                    ("id", s(id)),
                    (
                        "output",
                        Json::Arr(vec![obj(vec![
                            ("type", s("message")),
                            (
                                "content",
                                Json::Arr(vec![obj(vec![
                                    ("type", s("output_text")),
                                    ("text", s(text)),
                                ])]),
                            ),
                        ])]),
                    ),
                ]),
            ),
        ])
        .render();
        vec![(0, created), (0, delta), (0, done)]
    }

    /// 极简 HTTP 假服务（chat/completions）：把最后一句用户话回成 `HTTP答:<话>`（或自定义）。
    fn http_server<F>(handler: F) -> (String, Arc<AtomicUsize>)
    where
        F: Fn(&str) -> String + Send + Sync + 'static,
    {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let c2 = count.clone();
        let handler = Arc::new(handler);
        thread::spawn(move || {
            for stream in l.incoming() {
                let mut sock = match stream {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let handler = handler.clone();
                let c2 = c2.clone();
                thread::spawn(move || {
                    let _ = sock.set_nodelay(true);
                    let mut buf: Vec<u8> = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = match sock.read(&mut tmp) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let low = head.to_ascii_lowercase();
                    if low.contains("expect: 100-continue") {
                        let _ = sock.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                    }
                    let mut clen = 0usize;
                    for line in low.lines() {
                        if let Some(v) = line.strip_prefix("content-length:") {
                            clen = v.trim().parse().unwrap_or(0);
                        }
                    }
                    while buf.len() < header_end + clen {
                        let n = match sock.read(&mut tmp) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
                    let reply = handler(&body);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.len(),
                        reply
                    );
                    let _ = sock.write_all(resp.as_bytes());
                    c2.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        (format!("http://{}/v1/chat/completions", addr), count)
    }

    fn chat_reply(text: &str) -> String {
        obj(vec![(
            "choices",
            Json::Arr(vec![obj(vec![(
                "message",
                obj(vec![("role", s("assistant")), ("content", s(text))]),
            )])]),
        )])
        .render()
    }

    fn chat_user_text(body: &str) -> String {
        let v = Json::parse(body).unwrap_or(Json::Null);
        let msgs = v.get("messages").and_then(|m| m.as_arr()).cloned().unwrap_or_default();
        let mut last = String::new();
        for m in msgs {
            if m.get("role").and_then(|r| r.as_str()) == Some("user") {
                if let Some(t) = m.get("content").and_then(|c| c.as_str()) {
                    last = t.to_string();
                }
            }
        }
        last
    }

    // ---------- 验收 1：长连接第 2 问不重发历史 ----------

    #[test]
    fn second_question_does_not_resend_history_10_of_10() {
        let sizes = Arc::new(Mutex::new(Vec::<usize>::new()));
        let sizes_srv = sizes.clone();
        let seq = Arc::new(AtomicUsize::new(0));
        let seq_srv = seq.clone();
        let (url, _h) = ws_server(move |body: &str| {
            let (lane, text, _prev, _n) = req_info(body);
            sizes_srv.lock().unwrap().push(body.len());
            let n = seq_srv.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(events(&lane, &format!("resp-{n}"), &format!("答:{text}")))
        });
        let mut c = Convo::new(&url, "http://127.0.0.1:1/chat", "m", "sk-test-1234567890");
        assert_eq!(c.mode(), Mode::Line, "能连上的就是长连接");
        let mut ok = 0;
        for i in 0..10 {
            let q1 = "甲".repeat(120) + &i.to_string();
            let q2 = "乙".repeat(120) + &i.to_string();
            let before = sizes.lock().unwrap().len();
            let mut a1 = c.ask(&q1);
            let a1 = a1.wait_for(Duration::from_secs(5)).unwrap();
            assert!(a1.contains("答:"));
            let mut a2 = c.ask(&q2);
            let a2 = a2.wait_for(Duration::from_secs(5)).unwrap();
            assert!(a2.contains("答:"));
            let l = sizes.lock().unwrap().clone();
            if l.len() >= before + 2 {
                let (b1, b2) = (l[before], l[before + 1]);
                if b2 <= b1 + b1 / 5 {
                    ok += 1;
                }
            }
        }
        assert_eq!(ok, 10, "10 次第 2 问体都要 ≤ 第 1 问的 120%");
        c.close();
        assert_eq!(live_io(), 0);
    }

    #[test]
    fn second_question_carries_previous_id_and_no_history() {
        let seen = Arc::new(Mutex::new(Vec::<(Option<String>, String)>::new()));
        let seen_srv = seen.clone();
        let seq = Arc::new(AtomicUsize::new(0));
        let seq_srv = seq.clone();
        let (url, _h) = ws_server(move |body: &str| {
            let (lane, text, prev, _n) = req_info(body);
            seen_srv.lock().unwrap().push((prev.clone(), body.to_string()));
            let n = seq_srv.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(events(&lane, &format!("resp-{n}"), &format!("答:{text}")))
        });
        let mut c = Convo::new(&url, "http://127.0.0.1:1/chat", "m", "sk-test-1234567890");
        let mut a = c.ask("第一句-独特标记AAA");
        a.wait_for(Duration::from_secs(5)).unwrap();
        let mut b = c.ask("第二句-独特标记BBB");
        b.wait_for(Duration::from_secs(5)).unwrap();
        let s = seen.lock().unwrap().clone();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].0, None, "第一句不带 previous");
        assert_eq!(s[1].0.as_deref(), Some("resp-1"), "第二句只带上一句的 id");
        assert!(!s[1].1.contains("第一句-独特标记AAA"), "第二句请求体不重发历史");
        assert!(s[1].1.contains("第二句-独特标记BBB"));
        c.close();
    }

    // ---------- 验收 2：改口后旧答案仍可用（第 3 问接得上，10 例 ≥9） ----------

    #[test]
    fn abandoned_answer_can_still_be_continued_10_cases_at_least_9() {
        let mut ok = 0;
        for _case in 0..10 {
            let seq = Arc::new(AtomicUsize::new(0));
            let seq_srv = seq.clone();
            // 不回 stream_id（多数真实服务如此），并且第 2 问晚 30ms 才说完，让改口发生在一句话还在路上时
            let (url, _h) = ws_server(move |body: &str| {
                let (_lane, text, prev, _n) = req_info(body);
                let n = seq_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let id = format!("resp-{n}");
                let reply = format!("{text}|prev={}", prev.unwrap_or_else(|| "-".into()));
                let mut ev = events_plain(&id, &reply);
                if n == 2 {
                    for e in ev.iter_mut() {
                        e.0 = 30;
                    }
                }
                Ok(ev)
            });
            let mut c = Convo::new(&url, "http://127.0.0.1:1/chat", "m", "sk-test-1234567890");
            let mut a1 = c.ask("第一句");
            assert!(a1.wait_for(Duration::from_secs(5)).is_ok());
            // 第二句：不等了（改口）
            {
                let _b2 = c.ask("第二句");
            } // drop → 改口
            let mut a3 = c.ask("第三句");
            let ans3 = a3.wait_for(Duration::from_secs(5)).unwrap_or_default();
            if ans3.contains("prev=resp-2") {
                ok += 1;
            }
            c.close();
        }
        assert!(ok >= 9, "10 例里要 ≥9 例第 3 问接上第 2 问，实际 {ok}");
    }

    // ---------- 验收 3：断线 5 次自动重连，不丢用户这句话 ----------

    #[test]
    fn five_injected_breaks_reconnect_and_keep_the_sentence_5_of_5() {
        let should_break = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sb_srv = should_break.clone();
        let seq = Arc::new(AtomicUsize::new(0));
        let seq_srv = seq.clone();
        let got = Arc::new(Mutex::new(Vec::<String>::new()));
        let got_srv = got.clone();
        let (url, _h) = ws_server(move |body: &str| {
            let (lane, text, _prev, _n) = req_info(body);
            got_srv.lock().unwrap().push(text.clone());
            if sb_srv.swap(false, Ordering::SeqCst) {
                return Err(()); // 注入断线：收下这句后直接关连接，不回话
            }
            let n = seq_srv.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(events(&lane, &format!("resp-{n}"), &format!("收到:{text}")))
        });
        let mut c = Convo::new(&url, "http://127.0.0.1:1/chat", "m", "sk-test-1234567890");
        let mut ok = 0;
        for i in 0..5 {
            let say = format!("这句话不能丢-{i}");
            should_break.store(true, Ordering::SeqCst);
            let mut a = c.ask(&say);
            match a.wait_for(Duration::from_secs(8)) {
                Ok(ans) if ans.contains(&say) => ok += 1,
                other => eprintln!("case {i}: {other:?}"),
            }
        }
        assert_eq!(ok, 5, "5 次断线都要重连成功且答案里带着用户这句话");
        assert_eq!(c.mode(), Mode::Line, "重连算长连接，不降级");
        // 每次断线那一下服务端都收到了这句话（没丢）
        let lines = got.lock().unwrap().clone();
        assert_eq!(lines.len(), 10, "每次断线：先收一次（断），重连再收一次（答）；实际 {}", lines.len());
        c.close();
        assert_eq!(live_io(), 0);
    }

    // ---------- 验收 4：不支持长连接的服务自动降级（3/3，报错 0） ----------

    #[test]
    fn unsupported_line_falls_back_without_errors_3_of_3() {
        let (http_url, calls) = http_server(|body: &str| chat_reply(&format!("HTTP答:{}", chat_user_text(body))));

        // 1) 地址不是 WS（普通 http 地址）→ 握手不成 → 降级
        {
            let mut c = Convo::new("http://127.0.0.1:9/v1/responses", &http_url, "m", "sk-test-1234567890");
            assert_eq!(c.mode(), Mode::Once);
            let mut a = c.ask("场景一");
            let ans = a.wait_for(Duration::from_secs(10)).expect("降级后不许报错");
            assert!(ans.contains("HTTP答:场景一"), "{ans}");
            // 第二次仍走一次性，历史带上
            let mut b = c.ask("场景一之后");
            let ans2 = b.wait_for(Duration::from_secs(10)).expect("第二次也要成");
            assert!(ans2.contains("HTTP答:场景一之后"));
            c.close();
        }

        // 2) 端口没人听（连接被拒）→ 降级
        {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            drop(l);
            let mut c = Convo::new(&format!("ws://127.0.0.1:{port}/"), &http_url, "m", "sk-test-1234567890");
            assert_eq!(c.mode(), Mode::Once);
            let mut a = c.ask("场景二");
            let ans = a.wait_for(Duration::from_secs(10)).expect("降级后不许报错");
            assert!(ans.contains("HTTP答:场景二"), "{ans}");
            c.close();
        }

        // 3) WS 连上了，但第一问就被服务回 error（不支持）→ 降级并把这句答完
        {
            let (ws_url, _h) = ws_server(|body: &str| {
                let (lane, _text, _prev, _n) = req_info(body);
                let err = obj(vec![
                    ("type", s("error")),
                    ("stream_id", s(&lane)),
                    ("message", s("websocket not supported for this model")),
                ])
                .render();
                Ok(vec![(0, err)])
            });
            let before = calls.load(Ordering::SeqCst);
            let mut c = Convo::new(&ws_url, &http_url, "m", "sk-test-1234567890");
            assert_eq!(c.mode(), Mode::Line, "先连上，再被拒");
            let mut a = c.ask("场景三");
            let ans = a.wait_for(Duration::from_secs(10)).expect("降级后这句要答完，不报错");
            assert!(ans.contains("HTTP答:场景三"), "{ans}");
            assert_eq!(c.mode(), Mode::Once, "之后都走一次性");
            assert!(calls.load(Ordering::SeqCst) > before);
            let mut b = c.ask("场景三之后");
            let ans2 = b.wait_for(Duration::from_secs(10)).unwrap();
            assert!(ans2.contains("HTTP答:场景三之后"));
            c.close();
        }
        assert_eq!(live_io(), 0);
    }

    // ---------- 验收 5：长时间会话内存有界、线程不泄漏 ----------

    #[test]
    fn thirty_minutes_of_talking_stays_bounded_and_leaves_nothing_behind() {
        let seq = Arc::new(AtomicUsize::new(0));
        let seq_srv = seq.clone();
        let (url, _h) = ws_server(move |body: &str| {
            let (lane, text, _prev, _n) = req_info(body);
            let n = seq_srv.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(events(&lane, &format!("resp-{n}"), &format!("答:{text}")))
        });
        let mut c = Convo::new(&url, "http://127.0.0.1:1/chat", "m", "sk-test-1234567890");
        let mut warm = c.ask("预热");
        assert!(warm.wait_for(Duration::from_secs(5)).is_ok());
        let base = c.kept_bytes();
        let base_io = live_io();
        // 30 分钟、每秒一句 = 1800 句（每句约 100 字节）；会话内历史只留最近 KEEP 轮
        for i in 0..1800 {
            let say = format!("第{i}句:{}", "内容".repeat(20));
            let mut a = c.ask(&say);
            let _ = a.wait_for(Duration::from_secs(5));
        }
        let kept = c.kept_bytes();
        assert!(kept <= 5 * 1024 * 1024, "会话内存账本增量不能超 5MB：{kept}");
        assert!(kept <= base + KEEP * 400, "历史有上限，不随会话无限增长：base={base} kept={kept}");
        // 会话里记着的历史不超过 KEEP 轮
        assert!(c.inner.state.lock().unwrap().history.len() <= KEEP);
        assert_eq!(live_io(), base_io, "还是那一个连接线程，没多出来");
        c.close();
        assert_eq!(live_io(), 0, "退出后连接线程 0 残留");
        assert_eq!(live_work(), 0, "没有一次性请求线程残留");

        // 反复开关 30 次：线程不泄漏
        for _ in 0..30 {
            let mut x = Convo::new(&url, "http://127.0.0.1:1/chat", "m", "sk-test-1234567890");
            let mut a = x.ask("hi");
            let _ = a.wait_for(Duration::from_secs(5));
            x.close();
        }
        assert_eq!(live_io(), 0, "反复开关后连接线程 0 残留");
        assert_eq!(live_work(), 0);
    }

    // ---------- 补：多路并行（两句话同时在路上，各有各的答案） ----------

    #[test]
    fn several_questions_at_once_each_get_their_own_answer() {
        let seq = Arc::new(AtomicUsize::new(0));
        let seq_srv = seq.clone();
        let (url, _h) = ws_server(move |body: &str| {
            let (lane, text, _prev, _n) = req_info(body);
            let n = seq_srv.fetch_add(1, Ordering::SeqCst) + 1;
            let mut ev = events(&lane, &format!("resp-{n}"), &format!("答:{text}"));
            // 先问的那句慢一点，后问的先回，检验不会串线
            if text.contains("先看") {
                for e in ev.iter_mut() {
                    e.0 = 40;
                }
            }
            Ok(ev)
        });
        let mut c = Convo::new(&url, "http://127.0.0.1:1/chat", "m", "sk-test-1234567890");
        let mut a = c.ask("先看这个");
        let mut b = c.ask("第一步是啥");
        let ans_b = b.wait_for(Duration::from_secs(5)).unwrap();
        let ans_a = a.wait_for(Duration::from_secs(5)).unwrap();
        assert!(ans_a.contains("答:先看这个"), "{ans_a}");
        assert!(ans_b.contains("答:第一步是啥"), "{ans_b}");
        c.close();
    }
}
