//! 桌面镜像：把 Codex 桌面窗口的画面经 CDP 投屏（`Page.startScreencast`）推给网页，
//! 网页的鼠标 / 滚轮 / 按键 / 文字再经 `Input.*` 发回去。效果像只投 Codex 一个窗口的远程桌面。
//!
//! - 调试端口不对外：网页只连我们已认证的 `/api/mirror`，这里替它连本机的 CDP，只转发画面和白名单内的输入。
//! - 输入法用的是网页那一端设备的：网页把「已确定的文字」发来，这里用 `Input.insertText` 写进 Codex 当前聚焦处，
//!   不经过 Mac 的输入法，中文 / 语音输入都能用；回车、退格、方向键等单独作为按键发。
//! - 画面是 JPEG 二进制帧；尺寸等元数据变化时另发一条 JSON。Chromium 出一帧就确认，往网页只发最新一帧：
//!   网络慢时丢掉没来得及发的旧帧，画面不会越积越落后。
//! - 端到端流控：网页或手机画完一帧回 `frameAck`，路上最多 [`MAX_FRAMES_IN_FLIGHT`] 帧。按确认耗时调整 JPEG 画质和尺寸。
//! - 相同画面去重，交互时提帧，空闲时降帧。手机通过 `start.lowPower` 告知系统省电状态，旧客户端可省略。
//! - 它就是桌面上那个窗口：网页上的操作桌面同步可见。
//! - 镜像期间打开 `Emulation.setFocusEmulationEnabled`：Codex 窗口失焦、被挡住、最小化时，页面仍当自己可见且有焦点，
//!   照常出画面、收键盘（Chromium 会给页面加一个「正在被捕获」的计数，不再按隐藏处理）。连接断开后 Chromium 自动撤销。
//!   万一仍然没画面（推 `visibility: false`），网页给出提示。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Bytes, Message};

use super::server::MAX_WS_MESSAGE_BYTES;

const MAX_TEXT_CHARS: usize = 20_000;
const MAX_KEY_FIELD_CHARS: usize = 32;
const MAX_FRAME_SIDE: u32 = 2560;
const MIN_FRAME_SIDE: u32 = 200;
const JPEG_QUALITY: u32 = 60;
const REVALIDATE_EVERY: Duration = Duration::from_secs(3);
const REVOKED: &str = "revoked";
/// 最后一次交互后留出滚动、动画的时间，再降低发送频率。
const ACTIVE_FOR: Duration = Duration::from_millis(1500);
/// 网页还没确认的帧最多几帧：2 帧让传输和网页解码能重叠，又不会攒出延迟。
pub const MAX_FRAMES_IN_FLIGHT: usize = 2;
/// 等网页确认的最长时间：老页面不回确认、或者确认丢了，也不至于停住。
const ACK_TIMEOUT: Duration = Duration::from_millis(800);

/// macOS 上 CDP 按键事件触发编辑命令要带 `commands`（Cmd+A 全选之类）；只放这些。
const ALLOWED_COMMANDS: &[&str] = &[
    "selectAll",
    "undo",
    "redo",
    "copy",
    "cut",
    "moveToBeginningOfLine",
    "moveToEndOfLine",
    "moveToBeginningOfLineAndModifySelection",
    "moveToEndOfLineAndModifySelection",
    "moveWordLeft",
    "moveWordRight",
    "moveWordLeftAndModifySelection",
    "moveWordRightAndModifySelection",
    "moveToBeginningOfDocument",
    "moveToEndOfDocument",
    "deleteWordBackward",
    "deleteWordForward",
    "deleteToBeginningOfLine",
];

/// 网页发来的一条输入，校验后转成 CDP 命令 `(method, params)`。不认识或越界的返回错误。
pub fn input_command(message: &Value) -> anyhow::Result<(&'static str, Value)> {
    let number = |key: &str| -> anyhow::Result<f64> {
        let value = message.get(key).and_then(Value::as_f64).with_context(|| format!("缺少 {key}"))?;
        if !value.is_finite() {
            bail!("{key} 无效");
        }
        Ok(value)
    };
    let coordinate = |key: &str| -> anyhow::Result<f64> { Ok(number(key)?.clamp(0.0, 20_000.0)) };
    let modifiers = message.get("modifiers").and_then(Value::as_u64).unwrap_or(0) & 0b1111;
    let short = |key: &str| -> anyhow::Result<Option<String>> {
        match message.get(key).and_then(Value::as_str) {
            Some(text) if text.chars().count() > MAX_KEY_FIELD_CHARS => bail!("{key} 过长"),
            Some(text) => Ok(Some(text.to_string())),
            None => Ok(None),
        }
    };
    match message.get("type").and_then(Value::as_str).unwrap_or_default() {
        "mouse" => {
            let event = match message.get("event").and_then(Value::as_str) {
                Some(event @ ("mousePressed" | "mouseReleased" | "mouseMoved")) => event,
                _ => bail!("鼠标事件类型无效"),
            };
            let button = match message.get("button").and_then(Value::as_str).unwrap_or("none") {
                button @ ("none" | "left" | "middle" | "right") => button,
                _ => bail!("鼠标按键无效"),
            };
            Ok((
                "Input.dispatchMouseEvent",
                json!({
                    "type": event,
                    "x": coordinate("x")?,
                    "y": coordinate("y")?,
                    "button": button,
                    "buttons": message.get("buttons").and_then(Value::as_u64).unwrap_or(0) & 0b111,
                    "clickCount": message.get("clickCount").and_then(Value::as_u64).unwrap_or(0).min(3),
                    "modifiers": modifiers,
                }),
            ))
        }
        "wheel" => Ok((
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseWheel",
                "x": coordinate("x")?,
                "y": coordinate("y")?,
                "deltaX": number("deltaX")?.clamp(-5000.0, 5000.0),
                "deltaY": number("deltaY")?.clamp(-5000.0, 5000.0),
                "modifiers": modifiers,
            }),
        )),
        "text" => {
            let text = message.get("text").and_then(Value::as_str).unwrap_or_default();
            if text.is_empty() {
                bail!("文字为空");
            }
            if text.chars().count() > MAX_TEXT_CHARS {
                bail!("一次最多输入 {MAX_TEXT_CHARS} 个字");
            }
            Ok(("Input.insertText", json!({ "text": text })))
        }
        "key" => {
            let event = match message.get("event").and_then(Value::as_str) {
                Some(event @ ("keyDown" | "rawKeyDown" | "keyUp")) => event,
                _ => bail!("按键事件类型无效"),
            };
            let mut params = json!({ "type": event, "modifiers": modifiers });
            for field in ["key", "code", "text"] {
                if let Some(value) = short(field)? {
                    params[field] = json!(value);
                }
            }
            if let Some(code) = message.get("keyCode").and_then(Value::as_u64) {
                params["windowsVirtualKeyCode"] = json!(code.min(255));
                params["nativeVirtualKeyCode"] = json!(code.min(255));
            }
            if let Some(commands) = message.get("commands").and_then(Value::as_array) {
                let commands: Vec<&str> = commands.iter().filter_map(Value::as_str).collect();
                if commands.iter().any(|command| !ALLOWED_COMMANDS.contains(command)) {
                    bail!("不支持的编辑命令");
                }
                params["commands"] = json!(commands);
            }
            Ok(("Input.dispatchKeyEvent", params))
        }
        other => bail!("不支持的输入：{other}"),
    }
}

/// 投屏参数：按网页画布大小要画面，限制在合理范围。
pub fn screencast_params(message: &Value) -> Value {
    let side = |key: &str, default: u32| {
        message
            .get(key)
            .and_then(Value::as_u64)
            .map(|value| (value as u32).clamp(MIN_FRAME_SIDE, MAX_FRAME_SIDE))
            .unwrap_or(default)
    };
    json!({
        "format": "jpeg",
        "quality": JPEG_QUALITY,
        "maxWidth": side("width", 1600),
        "maxHeight": side("height", 1000),
        "everyNthFrame": 1,
    })
}

/// 按 ACK 估算传输、解码和绘制总耗时。连续慢才降档，连续快才恢复，避免反复重启 CDP 投屏。
#[derive(Default)]
struct Quality {
    level: u32,
    slow: u8,
    fast: u8,
    changed_at: Option<Instant>,
}

impl Quality {
    fn observe(&mut self, elapsed: Duration, now: Instant) -> bool {
        if self.changed_at.is_some_and(|last| now - last < Duration::from_secs(3)) {
            return false;
        }
        self.slow = if elapsed >= Duration::from_millis(180) { self.slow.saturating_add(1) } else { 0 };
        self.fast = if elapsed <= Duration::from_millis(85) { self.fast.saturating_add(1) } else { 0 };
        if self.level < 2 && (self.slow >= 2 || elapsed >= ACK_TIMEOUT) {
            self.level += 1;
        } else if self.level > 0 && self.fast >= 8 {
            self.level -= 1;
        } else {
            return false;
        }
        self.changed_at = Some(now);
        self.slow = 0;
        self.fast = 0;
        true
    }

    fn params(&self, base: &Value, low_power: bool) -> Value {
        // 每次都从客户端请求的上限计算。保留 everyNthFrame=1，静止前的最后一次变化也要能收到。
        let mut params = base.clone();
        params["quality"] = json!(JPEG_QUALITY - self.level * 10 - if low_power { 8 } else { 0 });
        for key in ["maxWidth", "maxHeight"] {
            let side = base[key].as_u64().unwrap_or_default() as u32;
            params[key] = json!((side * (100 - self.level * 20) / 100).max(MIN_FRAME_SIDE));
        }
        params
    }
}

#[derive(Clone, Copy)]
struct Pace {
    active_until: Instant,
    low_power: bool,
}

impl Pace {
    fn interval(self, now: Instant) -> Duration {
        Duration::from_millis(match (now < self.active_until, self.low_power) {
            (true, false) => 16,
            (false, false) => 160,
            (true, true) => 66,
            (false, true) => 330,
        })
    }
}

/// 正在按空闲帧率等待时，输入可以提前唤醒。等完再取最新帧，不要求后续还有新帧到达。
async fn wait_for_pace(pace: &mut watch::Receiver<Pace>, last: Instant) {
    loop {
        let now = Instant::now();
        let deadline = last + pace.borrow_and_update().interval(now);
        if deadline <= now {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return,
            changed = pace.changed() => if changed.is_err() { return; },
        }
    }
}

#[derive(PartialEq)]
struct Frame {
    generation: u64,
    size: Value,
    data: String,
}

impl Frame {
    fn queue(self, frames: &watch::Sender<Option<Arc<Self>>>) {
        // 比较完整 JPEG 和尺寸，时间戳等易变元数据不参与。静止时无需再解码 base64 或唤醒 writer。
        frames.send_if_modified(|pending| {
            if pending.as_deref() == Some(&self) {
                return false;
            }
            *pending = Some(Arc::new(self));
            true
        });
    }

    fn latest(frames: &mut watch::Receiver<Option<Arc<Self>>>, previous: Option<&Self>) -> Option<Arc<Self>> {
        // A 已发，限帧期间出现 B 又回到 A，不必再发一次 A，也不能把 B 误当成最后一帧。
        let latest = frames.borrow_and_update().clone();
        latest.filter(|frame| Some(frame.as_ref()) != previous)
    }
}

/// 端到端流控：旧页面没声明 acks 时为 None。ACK 没有序号，按发送顺序记下最多两帧的时间。
#[derive(Default)]
pub struct FrameFlow {
    sent: Mutex<Option<VecDeque<Instant>>>,
    room: Notify,
    timed_out: Notify,
}

impl FrameFlow {
    pub fn reset(&self, enabled: bool) {
        *self.sent.lock().unwrap() = enabled.then(VecDeque::new);
        self.room.notify_waiters();
    }

    pub fn acked(&self) {
        let _ = self.ack_elapsed();
    }

    fn ack_elapsed(&self) -> Option<Duration> {
        let sent = self.sent.lock().unwrap().as_mut()?.pop_front()?;
        self.room.notify_waiters();
        Some(sent.elapsed())
    }

    // 等待时最新画面可能又变回上一张，真正发送时才占名额。
    async fn wait_for_capacity(&self) {
        let deadline = Instant::now() + ACK_TIMEOUT;
        loop {
            let notified = self.room.notified();
            if self.sent.lock().unwrap().as_ref().is_none_or(|sent| sent.len() < MAX_FRAMES_IN_FLIGHT) {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                if let Some(sent) = self.sent.lock().unwrap().as_mut() {
                    sent.clear();
                    self.timed_out.notify_one();
                }
                return;
            }
        }
    }

    fn record_sent(&self) {
        if let Some(sent) = self.sent.lock().unwrap().as_mut() {
            sent.push_back(Instant::now());
        }
    }

    pub async fn wait_for_room(&self) {
        self.wait_for_capacity().await;
        self.record_sent();
    }
}

/// 跑一个镜像会话，直到网页断开、Codex 页面关闭或设备被吊销。
pub async fn run<S, F>(socket: WebSocketStream<S>, debug_port: u16, still_authorized: F) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Fn() -> bool,
{
    let (sink, stream) = socket.split();
    run_channel(sink, stream, debug_port, still_authorized).await
}

/// WebSocket 与手机 QUIC 流共用的镜像会话循环。
pub async fn run_channel<O, I, E, F>(mut sink: O, mut stream: I, debug_port: u16, still_authorized: F) -> anyhow::Result<()>
where
    O: futures_util::Sink<Message> + Unpin,
    I: futures_util::Stream<Item = Result<Message, E>> + Unpin,
    F: Fn() -> bool,
{
    if !still_authorized() {
        let _ = sink.close().await;
        return Ok(());
    }
    let send = |value: Value| Message::Text(value.to_string().into());
    let target = match crate::cdp::list_targets(debug_port).await.and_then(|targets| crate::cdp::pick_injectable_codex_page_target(&targets)) {
        Ok(target) => target,
        Err(_) => {
            let _ = sink
                .send(send(json!({ "type": "error", "error": "连不上 Codex 桌面：请从 Codex++ 启动 Codex（需要它的调试端口），并保持窗口打开" })))
                .await;
            let _ = sink.close().await;
            return Ok(());
        }
    };
    let websocket_url = target.web_socket_debugger_url.context("Codex 页面没有调试地址")?;
    let mut cdp = crate::bridge::connect_cdp_websocket(&websocket_url).await?;
    let mut next_id: u64 = 1;
    let mut command = |method: &str, params: Value| {
        let id = next_id;
        next_id += 1;
        Message::Text(json!({ "id": id, "method": method, "params": params }).to_string().into())
    };
    if sink.send(send(json!({ "type": "ready", "title": target.title }))).await.is_err() {
        return Ok(());
    }
    // 窗口失焦 / 最小化也照常出画面、接收输入。
    cdp.send(command("Emulation.setFocusEmulationEnabled", json!({ "enabled": true }))).await?;
    // 读写分开：画面只留最新一帧（watch 会盖掉还没发出去的旧帧），网络慢时丢帧而不是越积越多、越来越卡。
    let (text_tx, mut text_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let (frame_tx, mut frame_rx) = watch::channel::<Option<Arc<Frame>>>(None);
    let (pace_tx, mut pace_rx) = watch::channel(Pace { active_until: Instant::now(), low_power: false });
    let flow = FrameFlow::default();
    let writer = async {
        let mut previous: Option<Arc<Frame>> = None;
        let mut last_sent = Instant::now();
        loop {
            let message = tokio::select! {
                biased;
                text = text_rx.recv() => match text {
                    Some(value) => send(value),
                    None => break,
                },
                changed = frame_rx.changed() => {
                    if changed.is_err() { break; }
                    if previous.is_some() {
                        wait_for_pace(&mut pace_rx, last_sent).await;
                    }
                    flow.wait_for_capacity().await;
                    let Some(frame) = Frame::latest(&mut frame_rx, previous.as_deref()) else { continue };
                    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&frame.data) else { continue };
                    // 尺寸跟着实际发出的那帧走，避免等待期间窗口缩放导致坐标错位。
                    if previous.as_ref().is_none_or(|old| old.generation != frame.generation || old.size != frame.size) {
                        if sink.send(send(json!({ "type": "meta", "meta": frame.size }))).await.is_err() {
                            break;
                        }
                    }
                    previous = Some(frame);
                    last_sent = Instant::now();
                    flow.record_sent();
                    Message::Binary(Bytes::from(bytes))
                },
            };
            if sink.send(message).await.is_err() {
                break;
            }
        }
    };
    let reader = async {
        let mut base = None;
        let mut generation = 0;
        let mut acks = false;
        let mut quality = Quality::default();
        let mut revalidate = tokio::time::interval(REVALIDATE_EVERY);
        loop {
            let mut restart = false;
            tokio::select! {
                _ = flow.timed_out.notified() => {
                    restart = acks && quality.observe(ACK_TIMEOUT, Instant::now());
                }
                incoming = stream.next() => {
                    let message = match incoming {
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break None,
                        Some(Ok(message)) if message.len() <= MAX_WS_MESSAGE_BYTES => message,
                        Some(Ok(_)) => break Some("客户端消息过大"),
                    };
                    let text = match message {
                        Message::Text(text) => text,
                        _ => continue,
                    };
                    let Ok(message) = serde_json::from_str::<Value>(&text) else { continue };
                    let sent = match message.get("type").and_then(Value::as_str) {
                        Some("frameAck") => {
                            if let Some(elapsed) = flow.ack_elapsed() {
                                restart = quality.observe(elapsed, Instant::now());
                            }
                            Ok(())
                        }
                        Some("start") => {
                            let enabled = message.get("acks").and_then(Value::as_bool).unwrap_or(false);
                            // 调整尺寸、省电模式和画质时，在途帧仍要等原来的 ACK。
                            if base.is_none() || enabled != acks {
                                acks = enabled;
                                flow.reset(acks);
                                quality = Quality::default();
                            }
                            generation += 1;
                            base = Some(screencast_params(&message));
                            pace_tx.send_modify(|pace| {
                                pace.low_power = message.get("lowPower").and_then(Value::as_bool).unwrap_or(false);
                                pace.active_until = Instant::now() + ACTIVE_FOR;
                            });
                            restart = true;
                            Ok(())
                        }
                        Some("stop") => {
                            base = None;
                            acks = false;
                            let _ = frame_tx.send_replace(None);
                            flow.reset(false);
                            cdp.send(command("Page.stopScreencast", json!({}))).await
                        }
                        _ => {
                            if !still_authorized() {
                                break Some(REVOKED);
                            }
                            match input_command(&message) {
                                Ok((method, params)) => {
                                    pace_tx.send_modify(|pace| pace.active_until = Instant::now() + ACTIVE_FOR);
                                    cdp.send(command(method, params)).await
                                }
                                Err(error) => {
                                    let _ = text_tx.send(json!({ "type": "warning", "error": error.to_string() }));
                                    Ok(())
                                }
                            }
                        }
                    };
                    if sent.is_err() {
                        break Some("Codex 页面关闭或刷新了");
                    }
                }
                event = cdp.next() => {
                    let text = match event {
                        Some(Ok(Message::Text(text))) => text,
                        Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break Some("Codex 页面关闭或刷新了"),
                        _ => continue,
                    };
                    let Ok(mut event) = serde_json::from_str::<Value>(&text) else { continue };
                    match event.get("method").and_then(Value::as_str) {
                        Some("Page.screencastFrame") => {
                            let Some(params) = event.get_mut("params") else { continue };
                            // 收到就确认：节奏由 Chromium 出帧决定，发不过去的旧帧在 writer 那里被新帧盖掉。
                            if let Some(session_id) = params.get("sessionId") {
                                if cdp.send(command("Page.screencastFrameAck", json!({ "sessionId": session_id }))).await.is_err() {
                                    break Some("Codex 页面关闭或刷新了");
                                }
                            }
                            if base.is_none() { continue; }
                            let Some(Value::String(data)) = params.get_mut("data").map(Value::take) else { continue };
                            let frame_meta = &params["metadata"];
                            let size = json!({
                                "deviceWidth": frame_meta.get("deviceWidth"),
                                "deviceHeight": frame_meta.get("deviceHeight"),
                                "offsetTop": frame_meta.get("offsetTop"),
                                "pageScaleFactor": frame_meta.get("pageScaleFactor"),
                            });
                            Frame { generation, size, data }.queue(&frame_tx);
                        }
                        Some("Page.screencastVisibilityChanged") => {
                            let visible = event.pointer("/params/visible").and_then(Value::as_bool).unwrap_or(true);
                            let _ = text_tx.send(json!({ "type": "visibility", "visible": visible }));
                        }
                        _ => {}
                    }
                }
                _ = revalidate.tick() => {
                    if !still_authorized() {
                        break Some(REVOKED);
                    }
                }
            }
            if restart && let Some(base) = &base {
                let params = quality.params(base, pace_tx.borrow().low_power);
                if cdp.send(command("Page.stopScreencast", json!({}))).await.is_err()
                    || cdp.send(command("Page.startScreencast", params)).await.is_err()
                {
                    break Some("Codex 页面关闭或刷新了");
                }
            }
        }
    };
    // 任一边结束（网页断开、写不出去、Codex 页面没了、设备被吊销）就收尾。
    let reason = tokio::select! {
        reason = reader => reason,
        _ = writer => None,
    };
    let _ = cdp.send(command("Page.stopScreencast", json!({}))).await;
    let _ = cdp.send(command("Emulation.setFocusEmulationEnabled", json!({ "enabled": false }))).await;
    let _ = cdp.close(None).await;
    match reason {
        Some(REVOKED) => {
            let _ = sink.send(send(json!({ "type": "revoked", "reason": "这台设备已被移除" }))).await;
        }
        Some(reason) => {
            let _ = sink.send(send(json!({ "type": "closed", "reason": reason, "reconnect": true }))).await;
        }
        None => {}
    }
    let _ = sink.close().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_quality_recovers_from_the_original_request() {
        let mut quality = Quality::default();
        let base = screencast_params(&json!({ "width": 1200, "height": 900 }));
        let now = Instant::now();
        let slow = Duration::from_millis(250);
        let fast = Duration::from_millis(40);
        assert!(!quality.observe(slow, now));
        assert!(!quality.observe(fast, now));
        assert!(!quality.observe(slow, now));
        assert!(quality.observe(slow, now));
        let reduced = quality.params(&base, false);
        assert_eq!(reduced["maxWidth"], 960);
        assert_eq!(reduced["maxHeight"], 720);
        assert_eq!(reduced["quality"], 50);
        assert_eq!(reduced["everyNthFrame"], 1);
        assert_eq!(quality.params(&base, true)["quality"], 42);
        assert!(!quality.observe(ACK_TIMEOUT, now));
        let later = now + Duration::from_secs(4);
        for _ in 0..7 {
            assert!(!quality.observe(fast, later));
        }
        assert!(quality.observe(fast, later));
        assert_eq!(quality.params(&base, false), base);
        assert!(quality.observe(ACK_TIMEOUT, later + Duration::from_secs(4)));
        assert_eq!(quality.params(&screencast_params(&json!({ "width": 200 })), true)["maxWidth"], MIN_FRAME_SIDE);
    }

    #[test]
    fn activity_boost_expires_and_power_saving_slows_both_rates() {
        let now = Instant::now();
        let pace = Pace { active_until: now + ACTIVE_FOR, low_power: false };
        let saving = Pace { low_power: true, ..pace };
        let idle = now + ACTIVE_FOR;
        assert!(pace.interval(now) < pace.interval(idle));
        assert!(saving.interval(now) < saving.interval(idle));
        assert!(pace.interval(now) < saving.interval(now));
        assert!(pace.interval(idle) < saving.interval(idle));
    }

    #[tokio::test]
    async fn newest_frame_survives_ack_wait_and_static_duplicates() {
        let (tx, mut rx) = watch::channel(None);
        let frame = |data: &str| Frame { generation: 1, size: json!({ "deviceWidth": 800 }), data: data.into() };
        let flow = FrameFlow::default();
        flow.reset(true);
        frame("a").queue(&tx);
        let first = Frame::latest(&mut rx, None).unwrap();
        frame("a").queue(&tx);
        assert!(!rx.has_changed().unwrap());
        frame("b").queue(&tx);
        frame("a").queue(&tx);
        assert!(Frame::latest(&mut rx, Some(&first)).is_none());
        assert!(flow.ack_elapsed().is_none());

        for _ in 0..MAX_FRAMES_IN_FLIGHT {
            flow.wait_for_room().await;
        }
        frame("b").queue(&tx);
        rx.changed().await.unwrap();
        tokio::join!(flow.wait_for_capacity(), async {
            frame("c").queue(&tx);
            frame("c").queue(&tx);
            assert!(flow.ack_elapsed().is_some());
        });
        let last = Frame::latest(&mut rx, Some(&first)).unwrap();
        assert_eq!(last.data, "c");
        assert!(!rx.has_changed().unwrap());
        Frame { generation: 2, ..frame("c") }.queue(&tx);
        assert!(Frame::latest(&mut rx, Some(&last)).is_some());
    }
}
