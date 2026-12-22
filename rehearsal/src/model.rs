//! A stand-in for Anthropic's API. What to do comes in the message: `SCENE run`.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use serde_json::{Value, json};

/// Listens on a port of its own, which it returns.
pub fn serve() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream).ok());
        }
    });
    port
}

fn answer(stream: TcpStream) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut stream = stream;
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let (mut length, mut chunked) = (0, false);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim().to_ascii_lowercase();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
        chunked |= line.starts_with("transfer-encoding:") && line.contains("chunked");
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            let mut size = String::new();
            reader.read_line(&mut size)?;
            let size = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
            let mut chunk = vec![0; size + 2];
            reader.read_exact(&mut chunk)?;
            if size == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..size]);
        }
    } else {
        body.resize(length, 0);
        reader.read_exact(&mut body)?;
    }

    if first.contains("/v1/models") {
        let models = json!({ "data": [
            { "type": "model", "id": "claude-stand-in", "display_name": "Stand-in", "created_at": "2026-01-01T00:00:00Z", "max_input_tokens": 200000, "max_tokens": 8000 },
            { "type": "model", "id": "claude-understudy", "display_name": "Understudy", "created_at": "2026-01-01T00:00:00Z", "max_input_tokens": 200000, "max_tokens": 8000 },
        ], "has_more": false }).to_string();
        return write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{models}",
            models.len()
        );
    }
    let request: Value = serde_json::from_slice(&body).unwrap_or_default();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
    )?;
    let (blocks, pause) = play(&request);
    let mut send = |event: Value| {
        let kind = event["type"].as_str().unwrap_or_default().to_owned();
        write!(stream, "event: {kind}\ndata: {event}\n\n").and_then(|()| stream.flush())
    };
    send(json!({ "type": "message_start", "message": {
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-stand-in",
        "content": [], "stop_reason": null, "stop_sequence": null,
        "usage": { "input_tokens": 100, "output_tokens": 1 },
    } }))?;
    let calls = blocks.iter().any(|block| block["type"] == "tool_use");
    for (index, block) in blocks.iter().enumerate() {
        let (start, deltas) = if block["type"] == "text" {
            let words: Vec<Value> = block["text"]
                .as_str()
                .unwrap_or_default()
                .split_inclusive(' ')
                .map(|word| json!({ "type": "text_delta", "text": word }))
                .collect();
            (json!({ "type": "text", "text": "" }), words)
        } else {
            let mut start = block.clone();
            start["input"] = json!({});
            let input = block["input"].to_string();
            (
                start,
                vec![json!({ "type": "input_json_delta", "partial_json": input })],
            )
        };
        send(json!({ "type": "content_block_start", "index": index, "content_block": start }))?;
        for delta in deltas {
            send(json!({ "type": "content_block_delta", "index": index, "delta": delta }))?;
            std::thread::sleep(pause);
        }
        send(json!({ "type": "content_block_stop", "index": index }))?;
    }
    let reason = if calls { "tool_use" } else { "end_turn" };
    send(json!({
        "type": "message_delta", "delta": { "stop_reason": reason, "stop_sequence": null },
        "usage": { "output_tokens": 20 },
    }))?;
    send(json!({ "type": "message_stop" }))
}

fn play(request: &Value) -> (Vec<Value>, Duration) {
    let quick = Duration::from_millis(5);
    let say = |text: &str| json!({ "type": "text", "text": text });
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let last = messages.last().map(Value::to_string).unwrap_or_default();
    if last.contains("tool_result") {
        let heard = if last.contains("from-the-terminal") {
            "The terminal answered."
        } else {
            "All done."
        };
        return (vec![say(heard)], quick);
    }
    let call = |name: &str, input: Value| {
        let id = format!("toolu_{}_{}", name, messages.len());
        json!({ "type": "tool_use", "id": id, "name": name, "input": input })
    };
    let scene = last.split("SCENE ").nth(1).unwrap_or_default();
    match scene
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default()
    {
        "hello" => (vec![say("Hello from the stand-in, word by word.")], quick),
        "run" => (
            vec![
                say("Running it."),
                call(
                    "terminal",
                    json!({ "command": "echo from-the-terminal", "cd": "project" }),
                ),
            ],
            quick,
        ),
        "edit" => (
            vec![call(
                "write_file",
                json!({ "path": "project/new.txt", "content": "Written by the agent.\n" }),
            )],
            quick,
        ),
        "ask" => (
            vec![call(
                "ask_user",
                json!({ "question": "Tea or coffee?", "options": ["Tea", "Coffee"] }),
            )],
            quick,
        ),
        "wait" => (vec![say(&"tick ".repeat(600))], Duration::from_millis(100)),
        // Zed asks for a title too.
        _ => (vec![say("A stand-in's thread")], quick),
    }
}
