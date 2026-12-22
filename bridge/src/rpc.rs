//! JSON-RPC over lines of stdin and stdout.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};
use std::rc::Rc;

use futures::channel::oneshot;
use serde_json::{Value, json};

pub enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

#[derive(Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub const AUTH_REQUIRED: i64 = -32000;
    pub const INVALID_PARAMS: i64 = -32602;

    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<anyhow::Error> for RpcError {
    fn from(error: anyhow::Error) -> Self {
        Self::new(-32603, format!("{error:#}"))
    }
}

/// The client's end. Lives on the main thread; a thread of its own does the writing.
#[derive(Clone)]
pub struct Peer(Rc<Inner>);

struct Inner {
    lines: std::sync::mpsc::Sender<String>,
    next: Cell<i64>,
    waiting: RefCell<HashMap<i64, oneshot::Sender<Option<Value>>>>,
}

/// What `connect` hands to the main thread.
pub struct Lines {
    pub incoming: async_channel::Receiver<Value>,
}

pub fn connect() -> (std::sync::mpsc::Sender<String>, Lines) {
    let (lines, written) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut out = std::io::stdout();
        for line in written {
            if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
                break;
            }
        }
    });
    let (sender, incoming) = async_channel::unbounded();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str(&line) {
                Ok(message) => {
                    if sender.send_blocking(message).is_err() {
                        break;
                    }
                }
                Err(error) => log::warn!("skipped a line that isn't JSON: {error}"),
            }
        }
    });
    (lines, Lines { incoming })
}

impl Peer {
    pub fn new(lines: std::sync::mpsc::Sender<String>) -> Self {
        Self(Rc::new(Inner {
            lines,
            next: Cell::new(1),
            waiting: RefCell::default(),
        }))
    }

    /// Sorts out a message: an answer goes to who asked, the rest comes back.
    pub fn read(&self, mut message: Value) -> Option<Incoming> {
        let id = message.get("id").cloned().filter(|id| !id.is_null());
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            let answer = id
                .and_then(|id| id.as_i64())
                .and_then(|id| self.0.waiting.borrow_mut().remove(&id));
            if let Some(answer) = answer {
                // An error means no answer: whoever asked treats it as cancelled.
                answer.send(message.get_mut("result").map(Value::take)).ok();
            }
            return None;
        };
        let method = method.to_owned();
        let params = message
            .get_mut("params")
            .map(Value::take)
            .unwrap_or_default();
        Some(match id {
            Some(id) => Incoming::Request { id, method, params },
            None => Incoming::Notification { method, params },
        })
    }

    pub fn respond(&self, id: Value, result: Result<Value, RpcError>) {
        self.send(match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": error.code, "message": error.message },
            }),
        });
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// Asks the client something. `None` when it couldn't answer.
    pub fn request(&self, method: &str, params: Value) -> oneshot::Receiver<Option<Value>> {
        let id = self.0.next.replace(self.0.next.get() + 1);
        let (sender, receiver) = oneshot::channel();
        self.0.waiting.borrow_mut().insert(id, sender);
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        receiver
    }

    fn send(&self, message: Value) {
        self.0.lines.send(message.to_string()).ok();
    }
}
