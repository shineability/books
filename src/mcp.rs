//! A minimal MCP client for a corpus daemon, spoken over `streamable-http`.
//!
//! Hand-rolled rather than pulled from a crate: every request goes to 127.0.0.1
//! with no TLS, no redirects and no cookies, and the binary is meant to stay
//! self-contained. What it does need is chunked transfer decoding and SSE
//! framing, because that is what uvicorn answers with.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Long enough for a cold model load behind the first call, short enough that a
/// wedged daemon does not hang a job thread forever.
const TIMEOUT: Duration = Duration::from_secs(120);

pub struct Client {
    addr: SocketAddr,
    session: String,
    next_id: AtomicU64,
}

impl Client {
    /// Perform the MCP handshake: initialize, keep the session id the server
    /// hands back in a header, then acknowledge with `notifications/initialized`.
    /// Every later call is rejected without that acknowledgement.
    pub fn connect(port: u16) -> Result<Self> {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut client = Self {
            addr,
            session: String::new(),
            next_id: AtomicU64::new(1),
        };

        let body = json!({
            "jsonrpc": "2.0",
            "id": client.id(),
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "books", "version": env!("CARGO_PKG_VERSION") },
            }
        });
        let response = client.post(&body.to_string())?;
        client.session = response
            .header("mcp-session-id")
            .ok_or_else(|| anyhow!("daemon on :{port} returned no mcp-session-id"))?
            .to_string();

        client.post(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string())?;
        Ok(client)
    }

    /// Call a tool and return its payload, already unwrapped from the MCP
    /// envelope: knowledge-rag answers with a JSON document inside a text
    /// content block, so the useful part is two layers down.
    pub fn call(&self, tool: &str, args: Value) -> Result<Value> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": self.id(),
            "method": "tools/call",
            "params": { "name": tool, "arguments": args },
        });
        let response = self.post(&body.to_string())?;
        let envelope = response.sse_json().with_context(|| format!("calling {tool}"))?;

        if let Some(error) = envelope.get("error") {
            bail!("{tool}: {}", error.get("message").unwrap_or(error));
        }
        let result = envelope
            .get("result")
            .ok_or_else(|| anyhow!("{tool}: response carried no result"))?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            bail!("{tool} reported an error: {result}");
        }
        let text = result
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("{tool}: no text content in {result}"))?;
        serde_json::from_str(text).with_context(|| format!("{tool} returned non-JSON: {text}"))
    }

    fn id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn post(&self, body: &str) -> Result<Response> {
        let mut stream = TcpStream::connect_timeout(&self.addr, Duration::from_secs(5))
            .with_context(|| format!("connecting to {}", self.addr))?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;

        let session = if self.session.is_empty() {
            String::new()
        } else {
            format!("mcp-session-id: {}\r\n", self.session)
        };
        // `Connection: close` keeps this a single request-response with a
        // definite end, instead of a keep-alive state machine.
        let request = format!(
            "POST /mcp HTTP/1.1\r\n\
             Host: {}\r\n\
             Content-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n\
             Connection: close\r\n\
             {session}\
             Content-Length: {}\r\n\r\n{body}",
            self.addr,
            body.len()
        );
        stream.write_all(request.as_bytes())?;
        stream.flush()?;
        Response::read(stream)
    }
}

/// Whether the daemon is ready for tool calls, not merely listening.
///
/// knowledge-rag 5.2 answers on its port while it still checks the index at
/// startup, and a search in that window comes back `status: repairing` with no
/// results. It reports the end on `/readyz`: 503 until then, 200 after. Versions
/// before it have no `/readyz`, so their 404 means listening is all there is.
pub fn ready(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let request = format!("GET /readyz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    // Only the status line: `Response::read` treats every non-2xx as an error,
    // and here a 404 is an answer.
    let mut line = String::new();
    if BufReader::new(stream).read_line(&mut line).is_err() {
        return false;
    }
    line.split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .is_some_and(ready_status)
}

fn ready_status(status: u16) -> bool {
    status == 200 || status == 404
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn read(stream: TcpStream) -> Result<Self> {
        let mut reader = BufReader::new(stream);

        let mut line = String::new();
        reader.read_line(&mut line)?;
        let status: u16 = line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| anyhow!("malformed status line: {line:?}"))?;

        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
            }
        }

        let chunked = headers
            .iter()
            .any(|(k, v)| k == "transfer-encoding" && v.contains("chunked"));
        let body = if chunked {
            read_chunked(&mut reader)?
        } else {
            let mut buf = Vec::new();
            reader.read_to_end(&mut buf)?;
            String::from_utf8_lossy(&buf).into_owned()
        };

        if !(200..300).contains(&status) {
            bail!("daemon answered HTTP {status}: {}", body.trim());
        }
        Ok(Self {
            status,
            headers,
            body,
        })
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// The JSON carried by an SSE `data:` line. A single response arrives as one
    /// `event: message` frame; anything else here would be a protocol change.
    fn sse_json(&self) -> Result<Value> {
        let data = collect_sse_data(&self.body)
            .ok_or_else(|| anyhow!("no SSE data frame in HTTP {} body: {:?}", self.status, self.body))?;
        serde_json::from_str(&data).with_context(|| format!("parsing SSE data: {data}"))
    }
}

fn collect_sse_data(body: &str) -> Option<String> {
    let joined: Vec<&str> = body
        .lines()
        .filter_map(|l| l.strip_prefix("data:").map(str::trim_start))
        .collect();
    (!joined.is_empty()).then(|| joined.join("\n"))
}

/// Decode `Transfer-Encoding: chunked`: a hex length line, that many bytes, CRLF,
/// repeated until a zero-length chunk.
fn read_chunked(reader: &mut impl BufRead) -> Result<String> {
    let mut out = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break; // connection closed early; return what we have
        }
        // A chunk size may carry extensions after a semicolon.
        let size_field = line.trim().split(';').next().unwrap_or("").trim();
        if size_field.is_empty() {
            continue;
        }
        let size = usize::from_str_radix(size_field, 16)
            .with_context(|| format!("bad chunk size {size_field:?}"))?;
        if size == 0 {
            break;
        }
        let mut chunk = vec![0u8; size];
        reader.read_exact(&mut chunk)?;
        out.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serve one HTTP response with `status` on a free port, and return the port.
    fn serve_once(status: &'static str) -> u16 {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
                );
            }
        });
        port
    }

    #[test]
    fn a_daemon_still_checking_its_index_is_not_ready() {
        assert!(!ready(serve_once("503 Service Unavailable")));
    }

    #[test]
    fn a_daemon_that_says_ready_is_ready() {
        assert!(ready(serve_once("200 OK")));
    }

    /// 4.8.5 has no `/readyz`; listening is all it can tell us.
    #[test]
    fn a_daemon_without_readyz_counts_as_ready() {
        assert!(ready(serve_once("404 Not Found")));
    }

    #[test]
    fn decodes_a_chunked_body() {
        let raw = "5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let mut r = BufReader::new(raw.as_bytes());
        assert_eq!(read_chunked(&mut r).unwrap(), "hello world");
    }

    #[test]
    fn tolerates_chunk_extensions() {
        let raw = "3;foo=bar\r\nabc\r\n0\r\n\r\n";
        let mut r = BufReader::new(raw.as_bytes());
        assert_eq!(read_chunked(&mut r).unwrap(), "abc");
    }

    #[test]
    fn pulls_json_out_of_an_sse_frame() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2}\n\n";
        assert_eq!(
            collect_sse_data(body).unwrap(),
            "{\"jsonrpc\":\"2.0\",\"id\":2}"
        );
    }

    /// A notification gets an empty 202, which is not an error and not a frame.
    #[test]
    fn an_empty_body_carries_no_frame() {
        assert!(collect_sse_data("").is_none());
    }
}
