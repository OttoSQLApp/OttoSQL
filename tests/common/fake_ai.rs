//! An AI provider on this computer, which answers with canned replies and keeps what it
//! was sent.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use ottosql::ai::{self, Api, ApiKeys, Provider, Service};
use serde_json::{Value, json};

use super::WorkspaceApp;

/// A provider's API on a local port: each request gets the next answer, as
/// Anthropic's Messages API would send it; requests are kept.
pub struct FakeApi {
    pub url: String,
    pub seen: Arc<Mutex<Vec<String>>>,
}

pub fn fake_api(answers: Vec<Value>) -> FakeApi {
    fake_api_after(std::time::Duration::ZERO, answers)
}

/// The same, taking this long over each answer.
pub fn fake_api_after(delay: std::time::Duration, answers: Vec<Value>) -> FakeApi {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&seen);
    std::thread::spawn(move || {
        for answer in answers {
            let Ok((mut socket, _)) = listener.accept() else { return };
            let mut request = Vec::new();
            let mut buf = [0u8; 16384];
            loop {
                let n = socket.read(&mut buf).unwrap_or(0);
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request).into_owned();
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().to_owned())
                        })
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            kept.lock().unwrap().push(String::from_utf8_lossy(&request).into_owned());
            std::thread::sleep(delay);
            let body = answer.to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes());
        }
    });
    FakeApi { url, seen }
}

/// Claude's answer holding `text`.
pub fn claude(text: &str) -> Value {
    json!({"content": [{"type": "thinking", "thinking": "", "signature": "sig"}, {"type": "text", "text": text}], "stop_reason": "end_turn"})
}

/// The JSON body of the `n`th request.
pub fn body(api: &FakeApi, n: usize) -> Value {
    let seen = api.seen.lock().unwrap();
    let request = &seen[n];
    serde_json::from_str(&request[request.find("\r\n\r\n").unwrap() + 4..]).unwrap()
}

/// The AI set up with an Anthropic key, talking to `api`.
pub fn set_up(app: &mut WorkspaceApp, api: &FakeApi) {
    let keys = ApiKeys::in_memory();
    keys.set(Provider::Anthropic, "sk-ant-test").unwrap();
    ai::install(&app.ctx, Service { keys, api: Api::at(&api.url) });
}
