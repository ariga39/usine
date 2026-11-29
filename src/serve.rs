use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::delivery;
use crate::error::{Error, Result};
use crate::store::Store;

const REQUEST_BODY_LIMIT: usize = 65_536;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DecisionInput {
    sha: String,
    review_id: i64,
    decision: String,
    rationale: String,
}

pub fn serve(state_directory: &Path, listen: &str) -> Result<()> {
    let address: SocketAddr = listen.parse().map_err(|error| {
        Error::Validation(format!(
            "listen address '{listen}' must be an IP and port such as 127.0.0.1:7777: {error}"
        ))
    })?;
    if !address.ip().is_loopback() {
        return Err(Error::Validation(format!(
            "listen address '{listen}' is not loopback; the Usine service is local-only"
        )));
    }
    let token = std::env::var("USINE_ORCHESTRATOR_TOKEN").map_err(|_| {
        Error::Validation(
            "the loopback decision endpoint requires USINE_ORCHESTRATOR_TOKEN for orchestrator authentication"
                .to_owned(),
        )
    })?;
    let token = token.trim();
    if token.is_empty() || token.contains(['\r', '\n']) {
        return Err(Error::Validation(
            "USINE_ORCHESTRATOR_TOKEN must be a non-empty single-line credential".to_owned(),
        ));
    }
    let token = token.to_owned();
    let listener = TcpListener::bind(address)?;
    let bound = listener.local_addr()?;
    {
        let stdout = std::io::stdout();
        let mut output = stdout.lock();
        serde_json::to_writer(&mut output, &json!({"address": bound.to_string()}))?;
        writeln!(output)?;
        output.flush()?;
    }
    let state_directory = state_directory.to_path_buf();
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                eprintln!("warning: loopback service accept failed: {error}");
                continue;
            }
        };
        let state = state_directory.clone();
        let token = token.clone();
        thread::spawn(move || {
            if let Err(error) = handle(stream, &state, &token) {
                eprintln!("warning: loopback request failed: {error}");
            }
        });
    }
    Ok(())
}

fn handle(mut stream: TcpStream, state_directory: &Path, token: &str) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut content_length = 0usize;
    let mut authorization: Option<String> = None;
    let mut origin: Option<String> = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            break;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.trim().to_owned());
            } else if name.eq_ignore_ascii_case("origin") {
                origin = Some(value.trim().to_owned());
            }
        }
    }
    if content_length > REQUEST_BODY_LIMIT {
        return respond(
            &mut stream,
            413,
            &json!({"error": "request body is too large"}),
        );
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }
    let body = String::from_utf8_lossy(&body).into_owned();
    let path = target.split('?').next().unwrap_or(&target);

    let response = route(
        &method,
        path,
        &body,
        state_directory,
        token,
        authorization.as_deref(),
        origin.as_deref(),
    );
    match response {
        Ok((status, value)) => respond(&mut stream, status, &value),
        Err(error) => {
            let status = match error {
                Error::Validation(_) | Error::Json(_) => 400,
                Error::NotFound { .. } => 404,
                Error::Conflict(_) => 409,
                _ => 500,
            };
            respond(&mut stream, status, &json!({"error": error.to_string()}))
        }
    }
}

fn route(
    method: &str,
    path: &str,
    body: &str,
    state_directory: &Path,
    token: &str,
    authorization: Option<&str>,
    origin: Option<&str>,
) -> Result<(u16, Value)> {
    if path == "/health" && method == "GET" {
        return Ok((200, json!({"status": "ok"})));
    }
    let segments = path
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    if segments.len() == 3 && segments[0] == "tasks" {
        let task_id = segments[1];
        match (method, segments[2]) {
            ("GET", "delivery") => {
                let store = Store::open(state_directory)?;
                return match store.delivery(task_id)? {
                    Some(record) => Ok((200, serde_json::to_value(record)?)),
                    None => Ok((
                        404,
                        json!({"error": format!("delivery '{task_id}' was not found")}),
                    )),
                };
            }
            ("GET", "decision") => {
                let store = Store::open(state_directory)?;
                return match store.pending_decision(task_id)? {
                    Some(pending) => Ok((200, serde_json::to_value(pending)?)),
                    None => Ok((
                        404,
                        json!({"error": format!("no pending decision for task '{task_id}'")}),
                    )),
                };
            }
            ("POST", "decision") => {
                if origin.is_some_and(|origin| !trusted_origin(origin)) {
                    return Ok((
                        403,
                        json!({"error": "decision origin is not a trusted loopback origin"}),
                    ));
                }
                let expected = format!("Bearer {token}");
                if authorization != Some(expected.as_str()) {
                    return Ok((
                        401,
                        json!({"error": "decision request requires the orchestrator credential"}),
                    ));
                }
                let input: DecisionInput = serde_json::from_str(body).map_err(|error| {
                    Error::Validation(format!("invalid decision JSON: {error}"))
                })?;
                let mut store = Store::open(state_directory)?;
                let record = delivery::record_decision(
                    &mut store,
                    task_id,
                    &input.sha,
                    input.review_id,
                    &input.decision,
                    &input.rationale,
                )?;
                return Ok((200, serde_json::to_value(record)?));
            }
            _ => return Ok((405, json!({"error": "method is not supported"}))),
        }
    }
    Ok((404, json!({"error": "route was not found"})))
}

fn trusted_origin(origin: &str) -> bool {
    let Some(rest) = origin.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once(']').map_or("", |(host, _)| host)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

fn respond(stream: &mut TcpStream, status: u16, value: &Value) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    stream.flush()?;
    Ok(())
}
