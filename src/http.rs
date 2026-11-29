//! Minimal loopback HTTP surface over the same durable Task operations as the
//! CLI. It binds only a loopback address and serves no archive or credential
//! content.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::db;
use crate::delivery;
use crate::error::{Error, Result};
use crate::store;

const MAX_REQUEST_BYTES: usize = 64 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct DecisionRequest {
    candidate_sha: String,
    review_id: i64,
    decision: String,
}

pub fn serve(state_dir: PathBuf, listen: &str) -> Result<()> {
    let address: SocketAddr = listen
        .parse()
        .map_err(|_| Error::InvalidListenAddress(format!("{listen} is not a host:port address")))?;
    if !is_loopback(address.ip()) {
        return Err(Error::InvalidListenAddress(format!(
            "{listen} is not a loopback address"
        )));
    }
    let listener = TcpListener::bind(address).map_err(|source| Error::Io {
        action: "bind loopback HTTP listener",
        path: PathBuf::from(listen),
        source,
    })?;
    let actual = listener.local_addr().map_err(|source| Error::Io {
        action: "read bound HTTP address",
        path: PathBuf::from(listen),
        source,
    })?;
    println!("usine listening on http://{actual}");
    std::io::stdout().flush().map_err(|source| Error::Io {
        action: "write listening address",
        path: "<stdout>".into(),
        source,
    })?;
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                if let Err(error) = handle(stream, &state_dir) {
                    let _ = writeln!(std::io::stderr(), "http error: {error}");
                }
            }
            Err(error) => {
                let _ = writeln!(std::io::stderr(), "http accept error: {error}");
            }
        }
    }
    Ok(())
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback(),
        IpAddr::V6(ip) => ip.is_loopback(),
    }
}

fn handle(stream: TcpStream, state_dir: &Path) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|source| Error::Io {
        action: "clone HTTP stream",
        path: "<loopback>".into(),
        source,
    })?);
    let mut request_line = String::new();
    reader
        .read_line(&mut request_line)
        .map_err(|source| Error::Io {
            action: "read HTTP request line",
            path: "<loopback>".into(),
            source,
        })?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let mut content_length = 0_usize;
    loop {
        let mut header = String::new();
        let read = reader.read_line(&mut header).map_err(|source| Error::Io {
            action: "read HTTP header",
            path: "<loopback>".into(),
            source,
        })?;
        if read == 0 || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    if content_length > MAX_REQUEST_BYTES {
        return respond(
            stream,
            413,
            &error_value(&Error::Http {
                detail: "request body is too large".to_owned(),
            }),
        );
    }
    let mut body = vec![0_u8; content_length];
    reader.read_exact(&mut body).map_err(|source| Error::Io {
        action: "read HTTP body",
        path: "<loopback>".into(),
        source,
    })?;
    let path = target.split('?').next().unwrap_or(target);
    let result = route(method, path, &body, state_dir);
    match result {
        Ok(value) => respond(stream, 200, &value),
        Err(error) => respond(stream, status_for(&error), &error_value(&error)),
    }
}

fn route(method: &str, path: &str, body: &[u8], state_dir: &Path) -> Result<Value> {
    match (method, path) {
        ("GET", "/health") => Ok(json!({"status": "ok"})),
        ("GET", "/repositories") => {
            let connection = db::open(state_dir)?;
            serde_json::to_value(store::list_repositories(&connection)?).map_err(|source| {
                Error::Json {
                    action: "encode repository list",
                    path: "<http>".into(),
                    source,
                }
            })
        }
        ("GET", "/tasks") => {
            let connection = db::open(state_dir)?;
            serde_json::to_value(store::list_tasks(&connection)?).map_err(|source| Error::Json {
                action: "encode task list",
                path: "<http>".into(),
                source,
            })
        }
        ("GET", path) if path.starts_with("/tasks/") => {
            let task_id = &path["/tasks/".len()..];
            let connection = db::open(state_dir)?;
            let view = store::get_task(&connection, task_id)?
                .ok_or_else(|| Error::TaskNotFound(task_id.to_owned()))?;
            serde_json::to_value(view).map_err(|source| Error::Json {
                action: "encode task",
                path: "<http>".into(),
                source,
            })
        }
        ("POST", path) if path.starts_with("/tasks/") && path.ends_with("/deliver") => {
            let task_id = &path["/tasks/".len()..path.len() - "/deliver".len()];
            let mut connection = db::open(state_dir)?;
            let view = delivery::deliver(&mut connection, state_dir, task_id)?;
            serde_json::to_value(view).map_err(|source| Error::Json {
                action: "encode delivery",
                path: "<http>".into(),
                source,
            })
        }
        ("POST", path)
            if path.starts_with("/tasks/")
                && (path.ends_with("/decisions") || path.ends_with("/decide")) =>
        {
            let suffix = if path.ends_with("/decisions") {
                "/decisions"
            } else {
                "/decide"
            };
            let task_id = &path["/tasks/".len()..path.len() - suffix.len()];
            let request: DecisionRequest = serde_json::from_slice(body).map_err(|source| {
                Error::InvalidReviewDecision(format!("decision body is not valid JSON: {source}"))
            })?;
            let mut connection = db::open(state_dir)?;
            let view = delivery::decide(
                &mut connection,
                task_id,
                &request.candidate_sha,
                request.review_id,
                &request.decision,
            )?;
            serde_json::to_value(view).map_err(|source| Error::Json {
                action: "encode decision",
                path: "<http>".into(),
                source,
            })
        }
        ("GET", _) | ("POST", _) => Err(Error::Http {
            detail: format!("no route for {method} {path}"),
        }),
        _ => Err(Error::Http {
            detail: format!("unsupported method {method}"),
        }),
    }
}

fn status_for(error: &Error) -> u16 {
    match error {
        Error::TaskNotFound(_)
        | Error::RepositoryNotFound(_)
        | Error::ReviewDecisionNotFound { .. } => 404,
        Error::AmbiguousPullRequest { .. }
        | Error::ReviewDecisionConflict { .. }
        | Error::RepositoryBusy { .. }
        | Error::DecisionPending { .. }
        | Error::ReviewPending { .. }
        | Error::DeliveryChecksPending { .. }
        | Error::DeliveryChecksFailed { .. }
        | Error::DeliveryChecksMissing { .. } => 409,
        Error::InvalidReviewDecision(_)
        | Error::InvalidTaskContract(_)
        | Error::InvalidRegistration(_)
        | Error::InvalidListenAddress(_) => 400,
        Error::Http { .. } => 404,
        _ => 500,
    }
}

fn error_value(error: &Error) -> Value {
    json!({"error": {"code": error.code(), "message": error.to_string()}})
}

fn respond(mut stream: TcpStream, status: u16, value: &Value) -> Result<()> {
    let body = serde_json::to_vec(value).map_err(|source| Error::Json {
        action: "encode HTTP response",
        path: "<loopback>".into(),
        source,
    })?;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .map_err(|source| Error::Io {
        action: "write HTTP headers",
        path: "<loopback>".into(),
        source,
    })?;
    stream.write_all(&body).map_err(|source| Error::Io {
        action: "write HTTP body",
        path: "<loopback>".into(),
        source,
    })?;
    stream.flush().map_err(|source| Error::Io {
        action: "flush HTTP response",
        path: "<loopback>".into(),
        source,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn only_loopback_addresses_are_accepted() {
        assert!(is_loopback("127.0.0.1".parse().expect("v4")));
        assert!(is_loopback("::1".parse().expect("v6")));
        assert!(!is_loopback("0.0.0.0".parse().expect("wildcard")));
        assert!(!is_loopback("192.0.2.1".parse().expect("public")));
    }
}
