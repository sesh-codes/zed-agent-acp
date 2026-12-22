//! Puts `zed-agent-acp` through a conversation, as a client would, with a stand-in model and an
//! empty home. Usage: rehearsal PROGRAM [--log], or `rehearsal serve` for the model alone.

mod model;

use std::collections::VecDeque;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Client {
    child: Child,
    input: ChildStdin,
    lines: Receiver<Value>,
    next: i64,
    updates: VecDeque<Value>,
    /// The permissions and forms it asked for, all answered yes.
    asked: Vec<Value>,
    log: bool,
}

impl Client {
    fn start(program: &Path, home: &Path, key: bool, log: bool) -> Self {
        let mut command = Command::new(program);
        command.env_clear();
        command.envs([
            ("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"),
            ("SHELL", "/bin/bash"),
            ("RUST_LOG", "warn"),
        ]);
        command.env("HOME", home).current_dir(home);
        if key {
            command.env("ANTHROPIC_API_KEY", "stand-in");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the program starts");
        let output = BufReader::new(child.stdout.take().unwrap());
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                let message = serde_json::from_str(&line)
                    .unwrap_or_else(|_| panic!("not JSON on stdout: {line}"));
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let input = child.stdin.take().unwrap();
        let mut client = Self {
            child,
            input,
            lines,
            log,
            next: 0,
            updates: VecDeque::new(),
            asked: Vec::new(),
        };
        let hello = client.ask(
            "initialize",
            json!({
                "protocolVersion": 1, "clientCapabilities": { "elicitation": { "form": {} } },
            }),
        );
        assert_eq!(hello["result"]["agentInfo"]["name"], "zed-agent-acp");
        client
    }

    fn write(&mut self, message: Value) {
        if self.log {
            eprintln!("> {message}");
        }
        writeln!(self.input, "{message}").expect("it's still there");
    }

    fn send(&mut self, method: &str, params: Value) -> i64 {
        self.next += 1;
        let id = self.next;
        self.write(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.answer(id)
    }

    fn answer(&mut self, id: i64) -> Value {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let message = self
                .hear(end)
                .unwrap_or_else(|| panic!("no answer to request {id}"));
            if message["method"].is_null() && message["id"] == id {
                return message;
            }
        }
    }

    /// The next message. Updates are kept, and questions answered.
    fn hear(&mut self, end: Instant) -> Option<Value> {
        let message = self
            .lines
            .recv_timeout(end.saturating_duration_since(Instant::now()))
            .ok()?;
        if self.log {
            eprintln!("< {message}");
        }
        match message["method"].as_str() {
            Some("session/update") => self.updates.push_back(message["params"]["update"].clone()),
            Some("session/request_permission") => {
                let options = message["params"]["options"].as_array().unwrap().clone();
                for option in &options {
                    let id = option["optionId"].as_str().unwrap();
                    assert!(
                        !id.starts_with("always_") && id != "allow_always",
                        "offers to change settings: {id}"
                    );
                }
                let allow = options
                    .iter()
                    .find(|option| option["kind"] == "allow_once")
                    .unwrap();
                self.asked.push(message["params"].clone());
                self.write(json!({ "jsonrpc": "2.0", "id": message["id"], "result": {
                    "outcome": { "outcome": "selected", "optionId": allow["optionId"] },
                } }));
            }
            Some("elicitation/create") => {
                self.asked.push(message["params"].clone());
                let field = message["params"]["requestedSchema"]["properties"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .next()
                    .unwrap()
                    .clone();
                self.write(json!({ "jsonrpc": "2.0", "id": message["id"], "result": {
                    "action": "accept", "content": { field: "Tea" },
                } }));
            }
            _ => {}
        }
        Some(message)
    }

    fn prompt(&mut self, session: &str, scene: &str) -> (Value, Vec<Value>) {
        self.updates.clear();
        self.asked.clear();
        let answer = self.ask("session/prompt", json!({
            "sessionId": session, "prompt": [{ "type": "text", "text": format!("SCENE {scene}") }],
        }));
        (answer, self.updates.drain(..).collect())
    }

    /// Closes its input, as a client that quits does, and waits for it to leave.
    fn leave(mut self) {
        drop(self.input);
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if self.child.try_wait().unwrap().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.child.kill().ok();
        panic!("it didn't leave");
    }
}

fn text(updates: &[Value], kind: &str) -> String {
    updates
        .iter()
        .filter(|update| update["sessionUpdate"] == kind)
        .filter_map(|update| update["content"]["text"].as_str())
        .collect()
}

/// The last state of the tool call that was made.
fn tool(updates: &[Value]) -> &Value {
    updates
        .iter()
        .rfind(|update| {
            update["sessionUpdate"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("tool_call"))
        })
        .expect("a tool call")
}

fn option<'a>(options: &'a Value, id: &str) -> &'a Value {
    options
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["id"] == id)
        .unwrap_or_else(|| panic!("no {id} in {options}"))
}

fn done(what: &str) {
    println!("✓ {what}");
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let program = arguments.next().expect("usage: rehearsal PROGRAM [--log]");
    if program == "serve" {
        println!("http://127.0.0.1:{}", model::serve());
        loop {
            std::thread::park();
        }
    }
    let program = PathBuf::from(program)
        .canonicalize()
        .expect("the program is there");
    let log = arguments.next().as_deref() == Some("--log");
    let home = std::env::temp_dir().join(format!("zed-agent-acp-rehearsal-{}", std::process::id()));
    std::fs::create_dir_all(home.join("project")).unwrap();
    // A Mac's temporary folder is behind a link.
    let home = home.canonicalize().unwrap();
    let project = home.join("project");
    std::fs::write(project.join("README.md"), "# Project\n").unwrap();

    let mut client = Client::start(&program, &home, false, log);
    let new = json!({ "cwd": project, "mcpServers": [] });
    assert_eq!(
        client.ask("session/list", json!({}))["result"]["sessions"],
        json!([])
    );
    let refused = client.ask("session/new", new.clone());
    assert_eq!(refused["error"]["code"], -32000, "{refused}");
    client.leave();
    done("without a key, says so");

    let port = model::serve();
    let settings = format!(
        "// Mine, with a comment.\n{}",
        json!({
            "language_models": { "anthropic": { "api_url": format!("http://127.0.0.1:{port}") } },
            "agent": { "default_model": { "provider": "anthropic", "model": "claude-stand-in" } },
        })
    );
    let settings_file = home.join(".config/zed/settings.json");
    std::fs::create_dir_all(settings_file.parent().unwrap()).unwrap();
    std::fs::write(&settings_file, &settings).unwrap();

    let mut client = Client::start(&program, &home, true, log);
    let created = client.ask("session/new", new.clone());
    let session = created["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{created}"))
        .to_owned();
    let options = &created["result"]["configOptions"];
    assert_eq!(option(options, "mode")["currentValue"], "write");
    assert_eq!(
        option(options, "model")["currentValue"],
        "anthropic/claude-stand-in"
    );
    done("a session, with its profile and model");

    let (answer, updates) = client.prompt(&session, "hello");
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert_eq!(
        text(&updates, "agent_message_chunk"),
        "Hello from the stand-in, word by word."
    );
    assert!(
        updates
            .iter()
            .all(|update| update["sessionUpdate"] != "user_message_chunk")
    );
    done("an answer");

    let (answer, updates) = client.prompt(&session, "run");
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    let call = tool(&updates);
    assert_eq!(
        (&call["kind"], &call["status"]),
        (&json!("execute"), &json!("completed")),
        "{call}"
    );
    assert!(
        call["content"].to_string().contains("from-the-terminal"),
        "{call}"
    );
    assert!(text(&updates, "agent_message_chunk").ends_with("The terminal answered."));
    println!("  asked {} time(s)", client.asked.len());
    done("a command");

    let (answer, updates) = client.prompt(&session, "edit");
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    let call = tool(&updates);
    let diff = &call["content"][0];
    assert_eq!(call["status"], "completed", "{call}");
    assert_eq!(diff["type"], "diff", "{call}");
    assert_eq!(diff["path"], json!(project.join("new.txt")));
    assert_eq!(
        diff["newText"].as_str().unwrap().trim_end(),
        "Written by the agent."
    );
    assert_eq!(
        std::fs::read_to_string(project.join("new.txt")).unwrap(),
        "Written by the agent.\n"
    );
    done("a new file, as a diff");

    let (answer, _) = client.prompt(&session, "ask");
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    if client.asked.is_empty() {
        println!("  (this Zed doesn't offer its question tool)");
    } else {
        done("a question with a form");
    }

    let changed = client.ask(
        "session/set_config_option",
        json!({
            "sessionId": session, "configId": "model", "value": "anthropic/claude-understudy",
        }),
    );
    assert_eq!(
        option(&changed["result"]["configOptions"], "model")["currentValue"],
        "anthropic/claude-understudy",
        "{changed}"
    );
    done("another model");

    let waiting = client.send(
        "session/prompt",
        json!({
            "sessionId": session, "prompt": [{ "type": "text", "text": "SCENE wait" }],
        }),
    );
    let end = Instant::now() + Duration::from_secs(20);
    client.updates.clear();
    while !client
        .updates
        .iter()
        .any(|update| update["sessionUpdate"] == "agent_message_chunk")
    {
        client.hear(end).expect("the reply starts");
    }
    client.write(
        json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": session } }),
    );
    let answer = client.answer(waiting);
    assert_eq!(answer["result"]["stopReason"], "cancelled", "{answer}");
    done("stops when told");
    client.leave();

    let mut client = Client::start(&program, &home, true, log);
    let listed = client.ask("session/list", json!({ "cwd": project }));
    let threads = listed["result"]["sessions"].as_array().unwrap().clone();
    assert_eq!(threads.len(), 1, "{listed}");
    assert_eq!(
        (&threads[0]["sessionId"], &threads[0]["cwd"]),
        (&json!(session), &json!(project))
    );
    done("its threads are listed");

    let copy = client.ask(
        "session/fork",
        json!({ "sessionId": session, "cwd": project }),
    );
    let copy = copy["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{copy}"))
        .to_owned();
    assert_ne!(copy, session);
    client.updates.clear();
    let loaded = client.ask(
        "session/load",
        json!({ "sessionId": copy, "cwd": project, "mcpServers": [] }),
    );
    assert_eq!(loaded["error"], Value::Null, "{loaded}");
    let replayed: Vec<Value> = client.updates.drain(..).collect();
    assert!(text(&replayed, "user_message_chunk").starts_with("SCENE hello"));
    assert!(text(&replayed, "agent_message_chunk").starts_with("Hello from the stand-in"));
    let (answer, _) = client.prompt(&copy, "hello");
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    client.leave();
    done("a copy goes on where it left off");

    // Two of them on one thread, as Zed and this can be.
    let load = json!({ "sessionId": session, "cwd": project, "mcpServers": [] });
    let mut idle = Client::start(&program, &home, true, log);
    assert_eq!(idle.ask("session/load", load.clone())["error"], Value::Null);
    let mut busy = Client::start(&program, &home, true, log);
    assert_eq!(
        busy.ask("session/resume", load.clone())["error"],
        Value::Null
    );
    assert!(
        text(busy.updates.make_contiguous(), "agent_message_chunk").is_empty(),
        "resume replays"
    );
    let (answer, _) = busy.prompt(&session, "hello");
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    busy.leave();
    let (answer, _) = idle.prompt(&session, "hello");
    assert!(
        answer["error"]["message"]
            .to_string()
            .contains("went on in Zed"),
        "{answer}"
    );
    idle.leave();
    let mut client = Client::start(&program, &home, true, log);
    client.ask("session/load", load);
    let heard = text(client.updates.make_contiguous(), "user_message_chunk");
    assert_eq!(heard.matches("SCENE hello").count(), 2, "{heard}");
    client.leave();
    done("what another added to a thread is kept");

    assert_eq!(
        std::fs::read_to_string(&settings_file).unwrap(),
        settings,
        "settings.json changed"
    );
    done("settings.json is as it was");
    std::fs::remove_dir_all(&home).ok();
}
