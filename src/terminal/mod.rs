// terminal/mod.rs — Feature-gated PTY / ConPTY interactive WebSSH session engine.
//
// Enabled via `#[cfg(feature = "terminal")]`. Excluded from the default core.
//
// Aligns with Komari 1.6.2 / Go agent 1.6.20 + Snapshot control protocol:
//   - Binary WS frames: raw PTY input/output in both directions.
//   - Text WS frames with JSON `"type"`:
//       * `"ready"`     — browser re-attached; clear detached retention timer
//       * `"resize"`    — resize PTY (`cols`, `rows` checked against u16/i16)
//       * `"input"`     — legacy JSON input frame; decoded via shared JSON parser
//       * `"heartbeat"` — echo `{"type":"heartbeat","id":"<id>"}` for non-empty string id
//       * `"abort"`     — browser disconnected; keep WS open and start fixed 5m retention deadline
//       * `"terminate"` / `"close"` — terminal end state; close PTY and never reconnect
//       * any other non-empty `"type"` — ignored for forward compatibility (never written to PTY)
//   - Non-JSON text or JSON without non-empty `"type"`: written verbatim to PTY (legacy input).
//   - Transport keepalive: active RFC 6455 Ping every 30s, 75s transport read deadline;
//     keepalive frames refresh transport liveness but NOT the 30-minute user-idle timeout.
//   - Fixed 5-minute retention window: across WS drops or repeated `abort`, the original
//     PTY stays alive up to the fixed deadline so the same `request_id` reattaches to the
//     same shell without extending the deadline.

use std::fmt;
use std::time::{Duration, Instant};

use crate::json::{decode_json_string, object_field};
use crate::ws::{WsConnection, WsErr, WsMessage};

// ── TerminalErr ─────────────────────────────────────────────────────────────

/// Errors that can occur during terminal operations.
#[allow(dead_code)]
#[derive(Debug)]
pub enum TerminalErr {
    /// Underlying I/O error (PTY fd or pipe read/write).
    Io(std::io::Error),
    /// PTY / ConPTY master could not be opened or configured.
    PtyOpen(&'static str),
    /// fork() system call failed (Unix).
    Fork(&'static str),
    /// execvp / CreateProcessW failed.
    Exec(&'static str),
    /// Window resize ioctl / ResizePseudoConsole failed.
    Resize(&'static str),
    /// WebSocket connection, handshake, or frame error.
    WebSocket(String),
}

impl fmt::Display for TerminalErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "terminal I/O error: {e}"),
            Self::PtyOpen(s) => write!(f, "PTY open error: {s}"),
            Self::Fork(s) => write!(f, "fork error: {s}"),
            Self::Exec(s) => write!(f, "exec error: {s}"),
            Self::Resize(s) => write!(f, "resize error: {s}"),
            Self::WebSocket(s) => write!(f, "WebSocket error: {s}"),
        }
    }
}

impl From<std::io::Error> for TerminalErr {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<WsErr> for TerminalErr {
    fn from(e: WsErr) -> Self {
        Self::WebSocket(e.to_string())
    }
}

impl std::error::Error for TerminalErr {}

// ── Terminal trait ──────────────────────────────────────────────────────────

/// Platform-agnostic terminal trait.
pub trait Terminal: Send {
    /// Read output from the terminal into `buf`.
    /// Returns the number of bytes read (0 means EOF).
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, TerminalErr>;

    /// Write input to the terminal.
    /// Returns the number of bytes written.
    fn write(&mut self, data: &[u8]) -> Result<usize, TerminalErr>;

    /// Resize the terminal window in character cells.
    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalErr>;

    /// Close the terminal and terminate the child process.
    fn close(&mut self) -> Result<(), TerminalErr>;
}

/// Minimal WS transport abstraction so the terminal copy loop and protocol
/// state machine can be tested deterministically without real TLS sockets.
trait TerminalWs {
    // Script transport time in tests without changing the shipped clock.
    #[cfg(test)]
    fn simulated_now(&self) -> Option<Instant> {
        None
    }
    fn set_poll_timeout(&self, timeout: Duration);
    fn read_message(&mut self) -> Result<Option<WsMessage>, WsErr>;
    fn send_text(&mut self, data: &[u8]) -> Result<(), WsErr>;
    fn send_binary(&mut self, data: &[u8]) -> Result<(), WsErr>;
    fn send_ping(&mut self) -> Result<(), WsErr>;
    fn send_pong(&mut self, data: &[u8]) -> Result<(), WsErr>;
    fn close(&mut self) -> Result<(), WsErr>;
}

impl TerminalWs for WsConnection {
    fn set_poll_timeout(&self, timeout: Duration) {
        let _ = self.get_ref().set_read_timeout(Some(timeout));
    }

    fn read_message(&mut self) -> Result<Option<WsMessage>, WsErr> {
        WsConnection::read_message(self)
    }

    fn send_text(&mut self, data: &[u8]) -> Result<(), WsErr> {
        WsConnection::send_text(self, data)
    }

    fn send_binary(&mut self, data: &[u8]) -> Result<(), WsErr> {
        WsConnection::send_binary(self, data)
    }

    fn send_ping(&mut self) -> Result<(), WsErr> {
        WsConnection::send_ping(self)
    }

    fn send_pong(&mut self, data: &[u8]) -> Result<(), WsErr> {
        WsConnection::send_pong(self, data)
    }

    fn close(&mut self) -> Result<(), WsErr> {
        WsConnection::close(self)
    }
}

// ── Platform modules ────────────────────────────────────────────────────────

#[cfg(target_family = "unix")]
mod unix;
#[cfg(target_family = "unix")]
use unix::UnixTerminal;

#[cfg(target_family = "windows")]
mod windows;
#[cfg(target_family = "windows")]
use windows::WindowsTerminal;

// ── Timings ─────────────────────────────────────────────────────────────────

/// WebSocket read poll timeout during the terminal copy loop.
const WS_POLL_TIMEOUT: Duration = Duration::from_millis(50);

/// Default blocking read timeout restored on the WS socket once the session ends.
const WS_RESTORE_TIMEOUT: Duration = Duration::from_secs(30);

/// Idle timeout for an interactive session with no real user/PTY activity.
/// Keepalives (WS Ping/Pong and JSON heartbeat) do NOT refresh this timer.
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Fixed retention window for a detached/disconnected terminal session (matches
/// Komari server & Go agent Snapshot `disconnectedRetention = 5m`).
pub(crate) const DISCONNECTED_RETENTION: Duration = Duration::from_secs(5 * 60);

/// Active WS Ping interval on the terminal bridge.
const TERMINAL_PING_INTERVAL: Duration = Duration::from_secs(30);

/// Transport liveness deadline: if no frame (data, Ping, or Pong) arrives for
/// 75 seconds, treat the WS connection as half-open and detach for reconnect.
const TERMINAL_READ_WAIT: Duration = Duration::from_secs(75);

/// Canonical terminate control frame sent when refusing or ending a session.
pub(crate) const TERMINATE_FRAME: &[u8] = br#"{"type":"terminate"}"#;

#[derive(Clone, Copy)]
struct SessionTimings {
    poll_timeout: Duration,
    idle_timeout: Duration,
    retention: Duration,
    ping_interval: Duration,
    read_wait: Duration,
}

impl Default for SessionTimings {
    fn default() -> Self {
        Self {
            poll_timeout: WS_POLL_TIMEOUT,
            idle_timeout: SESSION_IDLE_TIMEOUT,
            retention: DISCONNECTED_RETENTION,
            ping_interval: TERMINAL_PING_INTERVAL,
            read_wait: TERMINAL_READ_WAIT,
        }
    }
}

/// Outcome of running one WebSocket attachment against a live PTY.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttachOutcome {
    /// Terminal end state (server `terminate`/`close`, PTY exited, idle
    /// timeout, or retention window expired). Caller must close PTY and NOT reconnect.
    Terminated,
    /// Transport dropped/timed out while PTY is still alive. Caller may retain
    /// the PTY and redial with the same `request_id` until `retention_deadline`.
    Detached {
        /// Fixed retention deadline (if already set before drop, preserved as-is).
        retention_deadline: Instant,
    },
}

/// Persistent state of a single interactive terminal session (PTY + fixed
/// retention deadline) owned by one worker thread for the lifetime of a `request_id`.
pub(crate) struct TerminalSession {
    term: Box<dyn Terminal>,
    last_user_activity: Instant,
    /// Set when the browser sent `abort` or the WS dropped; never extended by
    /// repeated `abort` or reconnect failures. Cleared only when the browser
    /// becomes active again (`ready`, `resize`, `heartbeat`, or input).
    retention_deadline: Option<Instant>,
    timings: SessionTimings,
}

impl TerminalSession {
    /// Spawn a new platform PTY session.
    pub(crate) fn spawn() -> Result<Self, TerminalErr> {
        #[cfg(target_family = "unix")]
        let term: Box<dyn Terminal> = Box::new(UnixTerminal::spawn("/bin/sh")?);
        #[cfg(target_family = "windows")]
        let term: Box<dyn Terminal> = Box::new(WindowsTerminal::spawn("cmd.exe")?);

        Ok(Self::from_terminal(term, SessionTimings::default()))
    }

    fn from_terminal(term: Box<dyn Terminal>, timings: SessionTimings) -> Self {
        Self {
            term,
            last_user_activity: Instant::now(),
            retention_deadline: None,
            timings,
        }
    }

    /// Current fixed retention deadline, if detached/aborted.
    #[cfg(test)]
    pub(crate) fn retention_deadline(&self) -> Option<Instant> {
        self.retention_deadline
    }

    /// Earliest hard expiry for this session (min of user-idle deadline and
    /// active detached retention deadline). Used by the reconnect loop to bound
    /// synchronous dial/handshake timeouts.
    pub(crate) fn expiry_deadline(&self) -> Instant {
        let idle_deadline = self.last_user_activity + self.timings.idle_timeout;
        match self.retention_deadline {
            Some(ret) => ret.min(idle_deadline),
            None => idle_deadline,
        }
    }

    /// True if the session has exceeded either its 30-minute user-idle budget
    /// or its fixed 5-minute detached retention deadline.
    pub(crate) fn is_expired(&self) -> bool {
        Instant::now() >= self.expiry_deadline()
    }

    /// Drain any pending PTY output while detached so the child process does
    /// not block on a full PTY buffer; returns `false` if the child exited.
    pub(crate) fn poll_detached_alive(&mut self) -> bool {
        if self.is_expired() {
            return false;
        }
        let mut discard = [0u8; 4096];
        match self.term.read(&mut discard) {
            Ok(0) => false,
            Ok(_) => true,
            Err(TerminalErr::Io(ref e)) if e.kind() == std::io::ErrorKind::WouldBlock => true,
            Err(TerminalErr::Io(ref e))
                if e.kind() == std::io::ErrorKind::NotConnected
                    || e.kind() == std::io::ErrorKind::BrokenPipe =>
            {
                false
            }
            Err(_) => false,
        }
    }

    /// Attach a freshly connected WebSocket to this existing PTY.
    pub(crate) fn attach(&mut self, ws: &mut WsConnection) -> Result<AttachOutcome, TerminalErr> {
        self.attach_transport(ws)
    }

    fn attach_transport<W: TerminalWs>(
        &mut self,
        ws: &mut W,
    ) -> Result<AttachOutcome, TerminalErr> {
        ws.set_poll_timeout(self.timings.poll_timeout);
        let result = self.copy_loop_inner(ws);
        ws.set_poll_timeout(WS_RESTORE_TIMEOUT);
        result
    }

    /// Explicitly close the underlying PTY.
    pub(crate) fn close(&mut self) {
        let _ = self.term.close();
    }

    fn start_retention(&mut self, now: Instant) -> Instant {
        // Fixed retention deadline: never extend an already-running deadline.
        *self
            .retention_deadline
            .get_or_insert_with(|| now + self.timings.retention)
    }

    fn clear_retention(&mut self) {
        self.retention_deadline = None;
    }

    fn copy_loop_inner<W: TerminalWs>(&mut self, ws: &mut W) -> Result<AttachOutcome, TerminalErr> {
        let mut pty_out = [0u8; 4096];
        let mut last_transport_rx = Instant::now();
        let mut last_ping_tx = Instant::now();
        #[cfg(test)]
        if let Some(now) = ws.simulated_now() {
            last_transport_rx = now;
            last_ping_tx = now;
        }

        loop {
            let now = Instant::now();
            #[cfg(test)]
            let now = ws.simulated_now().unwrap_or(now);
            // 1. Check 30-minute user/PTY idle timeout (not refreshed by keepalives).
            if now.saturating_duration_since(self.last_user_activity) >= self.timings.idle_timeout {
                let _ = ws.send_text(TERMINATE_FRAME);
                let _ = ws.close();
                return Ok(AttachOutcome::Terminated);
            }

            // 2. Check fixed detached retention deadline (set by `abort` or prior drop).
            if let Some(deadline) = self.retention_deadline
                && now >= deadline
            {
                let _ = ws.send_text(TERMINATE_FRAME);
                let _ = ws.close();
                return Ok(AttachOutcome::Terminated);
            }

            // 3. Check 75s transport read liveness deadline (half-open detection).
            if now.saturating_duration_since(last_transport_rx) >= self.timings.read_wait {
                let deadline = self.start_retention(now);
                let _ = ws.close();
                return Ok(AttachOutcome::Detached {
                    retention_deadline: deadline,
                });
            }

            // 4. Send periodic 30s RFC 6455 Ping.
            if now.saturating_duration_since(last_ping_tx) >= self.timings.ping_interval {
                if ws.send_ping().is_err() {
                    let deadline = self.start_retention(now);
                    let _ = ws.close();
                    return Ok(AttachOutcome::Detached {
                        retention_deadline: deadline,
                    });
                }
                last_ping_tx = now;
            }

            // ── WS → PTY (polled with short timeout) ────────────────────────
            match ws.read_message() {
                Ok(Some(WsMessage::Text(data))) => {
                    last_transport_rx = Instant::now();
                    match parse_terminal_message(&data) {
                        ParsedFrame::Control(cmd) => match cmd {
                            TerminalCommand::Ready => {
                                // Browser reattached: cancel retention window.
                                self.clear_retention();
                            }
                            TerminalCommand::Input(bytes) => {
                                self.clear_retention();
                                self.last_user_activity = Instant::now();
                                if !bytes.is_empty() {
                                    write_all_to_pty(&mut *self.term, &bytes)?;
                                }
                            }
                            TerminalCommand::Resize { cols, rows } => {
                                self.clear_retention();
                                self.last_user_activity = Instant::now();
                                if cols > 0 && rows > 0 {
                                    let _ = self.term.resize(cols, rows);
                                }
                            }
                            TerminalCommand::Heartbeat { id } => {
                                // Application heartbeat confirms browser is attached,
                                // so cancel retention — but do NOT refresh the 30-min
                                // user-idle timeout.
                                self.clear_retention();
                                if !id.is_empty() {
                                    let reply = build_heartbeat_reply(&id);
                                    if ws.send_text(&reply).is_err() {
                                        let deadline = self.start_retention(Instant::now());
                                        let _ = ws.close();
                                        return Ok(AttachOutcome::Detached {
                                            retention_deadline: deadline,
                                        });
                                    }
                                }
                            }
                            TerminalCommand::Abort => {
                                // Browser disconnected: keep WS alive waiting for
                                // recovery or server `terminate`, bounded by a fixed
                                // 5-minute retention deadline.
                                self.start_retention(Instant::now());
                            }
                            TerminalCommand::Terminate => {
                                let _ = ws.close();
                                return Ok(AttachOutcome::Terminated);
                            }
                            TerminalCommand::Unknown => {
                                // Forward-compatible ignore: NEVER write to PTY.
                            }
                        },
                        ParsedFrame::RawInput => {
                            self.clear_retention();
                            self.last_user_activity = Instant::now();
                            write_all_to_pty(&mut *self.term, &data)?;
                        }
                    }
                }
                Ok(Some(WsMessage::Binary(data))) => {
                    last_transport_rx = Instant::now();
                    self.clear_retention();
                    self.last_user_activity = Instant::now();
                    write_all_to_pty(&mut *self.term, &data)?;
                }
                Ok(Some(WsMessage::Ping(payload))) => {
                    last_transport_rx = Instant::now();
                    if ws.send_pong(&payload).is_err() {
                        let deadline = self.start_retention(Instant::now());
                        let _ = ws.close();
                        return Ok(AttachOutcome::Detached {
                            retention_deadline: deadline,
                        });
                    }
                }
                Ok(Some(WsMessage::Pong(_))) => {
                    last_transport_rx = Instant::now();
                }
                Ok(Some(WsMessage::Close)) | Ok(None) => {
                    // Unexpected transport EOF/Close without `terminate`: detach
                    // and retain the PTY within the fixed retention window.
                    let deadline = self.start_retention(Instant::now());
                    let _ = ws.close();
                    return Ok(AttachOutcome::Detached {
                        retention_deadline: deadline,
                    });
                }
                Err(e) if is_ws_timeout(&e) => {
                    // Normal poll tick — fall through to drain PTY.
                }
                Err(_) => {
                    let deadline = self.start_retention(Instant::now());
                    let _ = ws.close();
                    return Ok(AttachOutcome::Detached {
                        retention_deadline: deadline,
                    });
                }
            }

            // ── PTY → WS ────────────────────────────────────────────────────
            match self.term.read(&mut pty_out) {
                Ok(0) => {
                    // PTY exited cleanly: notify peer with `terminate`.
                    let _ = ws.send_text(TERMINATE_FRAME);
                    let _ = ws.close();
                    return Ok(AttachOutcome::Terminated);
                }
                Ok(n) => {
                    self.last_user_activity = Instant::now();
                    if ws.send_binary(&pty_out[..n]).is_err() {
                        let deadline = self.start_retention(Instant::now());
                        let _ = ws.close();
                        return Ok(AttachOutcome::Detached {
                            retention_deadline: deadline,
                        });
                    }
                }
                Err(TerminalErr::Io(ref e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(TerminalErr::Io(ref e))
                    if e.kind() == std::io::ErrorKind::NotConnected
                        || e.kind() == std::io::ErrorKind::BrokenPipe =>
                {
                    let _ = ws.send_text(TERMINATE_FRAME);
                    let _ = ws.close();
                    return Ok(AttachOutcome::Terminated);
                }
                Err(e) => {
                    let _ = ws.send_text(TERMINATE_FRAME);
                    let _ = ws.close();
                    return Err(e);
                }
            }
        }
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.close();
    }
}

/// Send the canonical `{"type":"terminate"}` frame and close the WS.
pub(crate) fn notify_terminate(ws: &mut WsConnection) {
    let _ = ws.send_text(TERMINATE_FRAME);
    let _ = ws.close();
}

/// Build `{"type":"heartbeat","id":"<escaped>"}`.
fn build_heartbeat_reply(id: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(id.len() + 32);
    out.extend_from_slice(b"{\"type\":\"heartbeat\",\"id\":");
    crate::json::write_json_string(&mut out, id);
    out.push(b'}');
    out
}

/// Write `data` to the PTY, retrying on partial writes.
fn write_all_to_pty(term: &mut dyn Terminal, mut data: &[u8]) -> Result<(), TerminalErr> {
    while !data.is_empty() {
        let n = term.write(data)?;
        if n == 0 {
            return Err(TerminalErr::Io(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "PTY wrote zero bytes",
            )));
        }
        data = &data[n..];
    }
    Ok(())
}

// ── Control frame parser (uses shared strict JSON scanner) ──────────────────

#[derive(Debug, PartialEq, Eq)]
enum ParsedFrame {
    Control(TerminalCommand),
    RawInput,
}

#[derive(Debug, PartialEq, Eq)]
enum TerminalCommand {
    Ready,
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Heartbeat { id: String },
    Abort,
    Terminate,
    Unknown,
}

/// Parse a WS text message according to the Komari 1.6.2+ terminal control protocol.
///
/// Mirrors Go `terminal/control.go:parseControl`:
/// - Any valid JSON object carrying a non-empty string `"type"` is a control frame.
/// - Non-JSON text or JSON objects without a non-empty string `"type"` fall back
///   to `RawInput` (legacy plain-text PTY input).
/// - Unknown non-empty `"type"` returns `Control(Unknown)` and is ignored (never
///   written to the PTY).
fn parse_terminal_message(data: &[u8]) -> ParsedFrame {
    let Some(raw_type) = object_field(data, "type") else {
        return ParsedFrame::RawInput;
    };
    let Some(kind) = decode_json_string(raw_type) else {
        return ParsedFrame::RawInput;
    };
    if kind.is_empty() {
        return ParsedFrame::RawInput;
    }

    let cmd = match kind.as_str() {
        "ready" => TerminalCommand::Ready,
        "input" => {
            let input = object_field(data, "input")
                .and_then(decode_json_string)
                .unwrap_or_default();
            TerminalCommand::Input(input.into_bytes())
        }
        "resize" => {
            let cols = parse_dimension(object_field(data, "cols"));
            let rows = parse_dimension(object_field(data, "rows"));
            match (cols, rows) {
                (Some(cols), Some(rows)) => TerminalCommand::Resize { cols, rows },
                // Valid control frame with out-of-range/missing dimensions:
                // ignore rather than dumping JSON into the shell.
                _ => TerminalCommand::Unknown,
            }
        }
        "heartbeat" => {
            let id = object_field(data, "id")
                .and_then(decode_json_string)
                .unwrap_or_default();
            TerminalCommand::Heartbeat { id }
        }
        "abort" => TerminalCommand::Abort,
        "terminate" | "close" => TerminalCommand::Terminate,
        _ => TerminalCommand::Unknown,
    };
    ParsedFrame::Control(cmd)
}

/// Parse a terminal dimension with checked `u16` conversion (no silent truncation).
fn parse_dimension(raw: Option<&[u8]>) -> Option<u16> {
    let raw = raw?;
    let text = std::str::from_utf8(raw).ok()?;
    let val: u64 = text.parse().ok()?;
    u16::try_from(val).ok().filter(|&v| v > 0)
}

/// Detect WS read timeouts (mirrors server/reconnection.rs :: is_timeout).
fn is_ws_timeout(e: &WsErr) -> bool {
    matches!(e, WsErr::Io(s) if {
        let s = s.to_lowercase();
        s.contains("timed out")
            || s.contains("would block")
            || s.contains("temporarily unavailable")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct MockPtyState {
        written: Vec<u8>,
        resizes: Vec<(u16, u16)>,
        outputs: VecDeque<Result<Vec<u8>, io::ErrorKind>>,
        closed: bool,
    }

    struct MockPty(Arc<Mutex<MockPtyState>>);

    impl Terminal for MockPty {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, TerminalErr> {
            let mut st = self.0.lock().unwrap();
            match st.outputs.pop_front() {
                Some(Ok(bytes)) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Some(Err(kind)) => Err(TerminalErr::Io(io::Error::new(kind, "mock"))),
                None => Err(TerminalErr::Io(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "empty",
                ))),
            }
        }

        fn write(&mut self, data: &[u8]) -> Result<usize, TerminalErr> {
            let mut st = self.0.lock().unwrap();
            st.written.extend_from_slice(data);
            Ok(data.len())
        }

        fn resize(&mut self, cols: u16, rows: u16) -> Result<(), TerminalErr> {
            self.0.lock().unwrap().resizes.push((cols, rows));
            Ok(())
        }

        fn close(&mut self) -> Result<(), TerminalErr> {
            self.0.lock().unwrap().closed = true;
            Ok(())
        }
    }

    struct MockWs {
        incoming: VecDeque<Result<Option<WsMessage>, WsErr>>,
        sent_text: Vec<String>,
        sent_binary: Vec<Vec<u8>>,
        sent_pings: Vec<Instant>,
        sent_pongs: Vec<Vec<u8>>,
        scripted_time: Option<(Instant, VecDeque<Duration>)>,
        closed: bool,
    }

    impl MockWs {
        fn new(incoming: Vec<Result<Option<WsMessage>, WsErr>>) -> Self {
            Self {
                incoming: incoming.into(),
                sent_text: Vec::new(),
                sent_binary: Vec::new(),
                sent_pings: Vec::new(),
                sent_pongs: Vec::new(),
                scripted_time: None,
                closed: false,
            }
        }

        fn with_poll_advances(steps_ms: &[u64]) -> (Self, Instant) {
            let start = Instant::now();
            let deltas = steps_ms
                .iter()
                .copied()
                .map(Duration::from_millis)
                .collect();
            (
                Self {
                    scripted_time: Some((start, deltas)),
                    ..Self::new(Vec::new())
                },
                start,
            )
        }
    }

    impl TerminalWs for MockWs {
        fn simulated_now(&self) -> Option<Instant> {
            self.scripted_time.as_ref().map(|(now, _)| *now)
        }

        fn set_poll_timeout(&self, _timeout: Duration) {}

        fn read_message(&mut self) -> Result<Option<WsMessage>, WsErr> {
            if let Some((now, deltas)) = self.scripted_time.as_mut() {
                return match deltas.pop_front() {
                    Some(delta) => {
                        *now += delta;
                        Err(WsErr::Io("timed out".into()))
                    }
                    None => Ok(None),
                };
            }
            match self.incoming.pop_front() {
                Some(item) => item,
                None => {
                    std::thread::sleep(Duration::from_millis(5));
                    Err(WsErr::Io("timed out".into()))
                }
            }
        }

        fn send_text(&mut self, data: &[u8]) -> Result<(), WsErr> {
            self.sent_text
                .push(String::from_utf8_lossy(data).into_owned());
            Ok(())
        }

        fn send_binary(&mut self, data: &[u8]) -> Result<(), WsErr> {
            self.sent_binary.push(data.to_vec());
            Ok(())
        }

        fn send_ping(&mut self) -> Result<(), WsErr> {
            let now = self.simulated_now().unwrap_or_else(Instant::now);
            self.sent_pings.push(now);
            Ok(())
        }

        fn send_pong(&mut self, data: &[u8]) -> Result<(), WsErr> {
            self.sent_pongs.push(data.to_vec());
            Ok(())
        }

        fn close(&mut self) -> Result<(), WsErr> {
            self.closed = true;
            Ok(())
        }
    }

    #[test]
    fn parse_control_frames_unicode_and_checked_dimensions() {
        // Direct UTF-8 emoji and surrogate-pair escape must both decode cleanly.
        assert_eq!(
            parse_terminal_message(r#"{"type":"input","input":"hi 😀\n"}"#.as_bytes()),
            ParsedFrame::Control(TerminalCommand::Input("hi 😀\n".as_bytes().to_vec()))
        );
        let surrogate = concat!(
            r#"{"type":"input","input":"hi "#,
            r"\uD83D",
            r"\uDE00",
            r#"\n"}"#
        );
        assert_eq!(
            parse_terminal_message(surrogate.as_bytes()),
            ParsedFrame::Control(TerminalCommand::Input("hi 😀\n".as_bytes().to_vec()))
        );
        // Oversized dimensions must not silently wrap u16 (65537 -> 1).
        assert_eq!(
            parse_terminal_message(br#"{"type":"resize","cols":65537,"rows":24}"#),
            ParsedFrame::Control(TerminalCommand::Unknown)
        );
        assert_eq!(
            parse_terminal_message(br#"{"type":"resize","cols":120,"rows":40}"#),
            ParsedFrame::Control(TerminalCommand::Resize {
                cols: 120,
                rows: 40
            })
        );
        assert_eq!(
            parse_terminal_message(br#"{"type":"heartbeat","id":"hb-1"}"#),
            ParsedFrame::Control(TerminalCommand::Heartbeat { id: "hb-1".into() })
        );
        assert_eq!(
            parse_terminal_message(br#"{"type":"heartbeat"}"#),
            ParsedFrame::Control(TerminalCommand::Heartbeat { id: String::new() })
        );
        assert_eq!(
            parse_terminal_message(br#"{"type":"abort"}"#),
            ParsedFrame::Control(TerminalCommand::Abort)
        );
        assert_eq!(
            parse_terminal_message(br#"{"type":"terminate"}"#),
            ParsedFrame::Control(TerminalCommand::Terminate)
        );
        assert_eq!(
            parse_terminal_message(br#"{"type":"close"}"#),
            ParsedFrame::Control(TerminalCommand::Terminate)
        );
        assert_eq!(
            parse_terminal_message(br#"{"type":"ready"}"#),
            ParsedFrame::Control(TerminalCommand::Ready)
        );
        assert_eq!(
            parse_terminal_message(br#"{"type":"future_control_v9","payload":123}"#),
            ParsedFrame::Control(TerminalCommand::Unknown)
        );
        // Plain text and JSON without non-empty string type remain RawInput.
        assert_eq!(parse_terminal_message(b"ls -la\n"), ParsedFrame::RawInput);
        assert_eq!(
            parse_terminal_message(br#"{"type":"","foo":"bar"}"#),
            ParsedFrame::RawInput
        );
        assert_eq!(
            parse_terminal_message(br#"{"foo":"bar"}"#),
            ParsedFrame::RawInput
        );
    }

    #[test]
    fn control_frames_never_leak_to_pty_and_heartbeat_echoes_exact_id() {
        let pty_state = Arc::new(Mutex::new(MockPtyState::default()));
        let mut session = TerminalSession::from_terminal(
            Box::new(MockPty(Arc::clone(&pty_state))),
            SessionTimings::default(),
        );
        let mut ws = MockWs::new(vec![
            Ok(Some(WsMessage::Text(
                br#"{"type":"assigned","request_id":"r1"}"#.to_vec(),
            ))),
            Ok(Some(WsMessage::Text(br#"{"type":"ready"}"#.to_vec()))),
            Ok(Some(WsMessage::Text(
                br#"{"type":"heartbeat","id":"hb-\"42\""}"#.to_vec(),
            ))),
            Ok(Some(WsMessage::Text(br#"{"type":"heartbeat"}"#.to_vec()))),
            Ok(Some(WsMessage::Text(
                br#"{"type":"resize","cols":100,"rows":30}"#.to_vec(),
            ))),
            Ok(Some(WsMessage::Text(br#"{"type":"future_cmd"}"#.to_vec()))),
            Ok(Some(WsMessage::Binary(b"echo hi\n".to_vec()))),
            Ok(Some(WsMessage::Text(b"plain\n".to_vec()))),
            Ok(Some(WsMessage::Text(br#"{"type":"terminate"}"#.to_vec()))),
        ]);

        let outcome = session.attach_transport(&mut ws).unwrap();
        assert_eq!(outcome, AttachOutcome::Terminated);
        let st = pty_state.lock().unwrap();
        assert_eq!(st.written, b"echo hi\nplain\n");
        assert_eq!(st.resizes, vec![(100, 30)]);
        assert_eq!(
            ws.sent_text,
            vec![r#"{"type":"heartbeat","id":"hb-\"42\""}"#]
        );
        assert!(ws.closed);
    }

    #[test]
    fn pty_exit_sends_terminate_and_ends_session() {
        let pty_state = Arc::new(Mutex::new(MockPtyState::default()));
        pty_state
            .lock()
            .unwrap()
            .outputs
            .push_back(Ok(b"bye".to_vec()));
        pty_state.lock().unwrap().outputs.push_back(Ok(Vec::new())); // EOF
        let mut session = TerminalSession::from_terminal(
            Box::new(MockPty(Arc::clone(&pty_state))),
            SessionTimings::default(),
        );
        let mut ws = MockWs::new(vec![
            Err(WsErr::Io("timed out".into())),
            Err(WsErr::Io("timed out".into())),
        ]);

        let outcome = session.attach_transport(&mut ws).unwrap();
        assert_eq!(outcome, AttachOutcome::Terminated);
        assert_eq!(ws.sent_binary, vec![b"bye".to_vec()]);
        assert_eq!(ws.sent_text, vec![r#"{"type":"terminate"}"#]);
    }

    #[test]
    fn repeated_abort_does_not_extend_fixed_retention_deadline_and_reattach_preserves_pty() {
        let pty_state = Arc::new(Mutex::new(MockPtyState::default()));
        let mut session = TerminalSession::from_terminal(
            Box::new(MockPty(Arc::clone(&pty_state))),
            SessionTimings::default(),
        );

        // First connection receives `abort`, then drops unexpectedly.
        let mut ws1 = MockWs::new(vec![
            Ok(Some(WsMessage::Text(br#"{"type":"abort"}"#.to_vec()))),
            Ok(Some(WsMessage::Close)),
        ]);
        let first_deadline = match session.attach_transport(&mut ws1).unwrap() {
            AttachOutcome::Detached { retention_deadline } => retention_deadline,
            other => panic!("expected Detached, got {other:?}"),
        };

        // A freshly computed deadline would now differ even within the same clock tick.
        // Reattaching and receiving another abort must preserve the first one.
        session.timings.retention += Duration::from_secs(60);
        let mut ws2 = MockWs::new(vec![
            Ok(Some(WsMessage::Text(br#"{"type":"abort"}"#.to_vec()))),
            Ok(Some(WsMessage::Close)),
        ]);
        let second_deadline = match session.attach_transport(&mut ws2).unwrap() {
            AttachOutcome::Detached { retention_deadline } => retention_deadline,
            other => panic!("expected Detached, got {other:?}"),
        };
        assert_eq!(first_deadline, second_deadline);

        // Third connection recovers with `ready`, clearing retention, then writes to SAME PTY.
        let mut ws3 = MockWs::new(vec![
            Ok(Some(WsMessage::Text(br#"{"type":"ready"}"#.to_vec()))),
            Ok(Some(WsMessage::Binary(b"still-same-shell\n".to_vec()))),
            Ok(Some(WsMessage::Text(br#"{"type":"close"}"#.to_vec()))),
        ]);
        assert_eq!(
            session.attach_transport(&mut ws3).unwrap(),
            AttachOutcome::Terminated
        );
        assert!(session.retention_deadline().is_none());
        assert_eq!(pty_state.lock().unwrap().written, b"still-same-shell\n");
    }

    #[test]
    fn keepalives_cannot_bypass_user_idle_timeout() {
        let pty_state = Arc::new(Mutex::new(MockPtyState::default()));
        let timings = SessionTimings {
            poll_timeout: Duration::from_millis(5),
            idle_timeout: Duration::from_millis(80),
            retention: Duration::from_secs(5),
            ping_interval: Duration::from_millis(20),
            read_wait: Duration::from_secs(5),
        };
        let mut session =
            TerminalSession::from_terminal(Box::new(MockPty(Arc::clone(&pty_state))), timings);
        // Deliver Ping and JSON heartbeat frames *before* idle_timeout elapses,
        // then time out on subsequent reads so keepalives are genuinely handled
        // while the original idle deadline still expires on schedule.
        let mut ws = MockWs::new(vec![
            Ok(Some(WsMessage::Ping(b"p1".to_vec()))),
            Ok(Some(WsMessage::Text(
                br#"{"type":"heartbeat","id":"h1"}"#.to_vec(),
            ))),
            Err(WsErr::Io("timed out".into())),
            Ok(Some(WsMessage::Ping(b"p2".to_vec()))),
            Ok(Some(WsMessage::Text(
                br#"{"type":"heartbeat","id":"h2"}"#.to_vec(),
            ))),
        ]);
        let start = Instant::now();
        let outcome = session.attach_transport(&mut ws).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(outcome, AttachOutcome::Terminated);
        assert!(
            elapsed >= Duration::from_millis(70),
            "terminated too early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "idle timeout was extended: {elapsed:?}"
        );
        assert_eq!(ws.sent_pongs, vec![b"p1".to_vec(), b"p2".to_vec()]);
        assert_eq!(
            ws.sent_text,
            vec![
                r#"{"type":"heartbeat","id":"h1"}"#,
                r#"{"type":"heartbeat","id":"h2"}"#,
                r#"{"type":"terminate"}"#,
            ]
        );
    }

    fn transport_test_session() -> TerminalSession {
        let timings = SessionTimings {
            poll_timeout: Duration::from_millis(5),
            idle_timeout: Duration::from_secs(60),
            retention: Duration::from_secs(60),
            ping_interval: Duration::from_millis(10),
            read_wait: Duration::from_millis(35),
        };
        TerminalSession::from_terminal(Box::new(MockPty(Arc::default())), timings)
    }

    #[test]
    fn transport_sends_ping_at_each_interval_not_before() {
        let mut session = transport_test_session();
        let (mut ws, start) = MockWs::with_poll_advances(&[9, 1, 9, 1]);
        session.attach_transport(&mut ws).unwrap();
        assert_eq!(
            ws.sent_pings,
            [
                start + Duration::from_millis(10),
                start + Duration::from_millis(20)
            ]
        );
    }

    #[test]
    fn transport_read_wait_triggers_half_open_detach() {
        let schedules: &[&[u64]] = &[&[34, 1, 1], &[35, 1]];
        for advances in schedules {
            let mut session = transport_test_session();
            let (mut ws, start) = MockWs::with_poll_advances(advances);
            let expected = start + session.timings.read_wait + session.timings.retention;
            let outcome = session.attach_transport(&mut ws).unwrap();
            assert!(matches!(
                outcome,
                AttachOutcome::Detached { retention_deadline } if retention_deadline == expected
            ));
            assert!(ws.closed);
            // The final step must remain unused: neither early detach nor EOF.
            assert_eq!(ws.scripted_time.as_ref().unwrap().1.len(), 1);
            if advances[0] == 35 {
                // Both deadlines are due after an overrun. Detach, do not ping.
                assert!(ws.sent_pings.is_empty());
            }
        }
    }
}
