//! Minimal authenticated WebSocket relay for Rustudio GPT-Live.
//!
//! The OpenAI project key stays on this trusted server. The iOS app authenticates
//! to this relay with a separate per-install gateway token and never receives the
//! OpenAI key. Terminate TLS in front of this process for remote deployments.

use std::env;
use std::io;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::{HeaderValue, StatusCode};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{accept_hdr, connect, Error as WsError, Message, WebSocket};

const OPENAI_LIVE_URL: &str = "wss://api.openai.com/v1/live/sessions";
const CLIENT_PATH: &str = "/v1/live/sessions";
const READ_TIMEOUT: Duration = Duration::from_millis(25);

#[derive(Clone)]
struct Config {
    bind: String,
    openai_api_key: String,
    gateway_token: String,
}

impl Config {
    fn new(openai_api_key: String, gateway_token: String, bind: String) -> Result<Self, String> {
        if openai_api_key.trim().is_empty() || gateway_token.trim().len() < 16 {
            return Err("OpenAI key must be non-empty and gateway token must be at least 16 characters.".into());
        }
        if bind.trim().is_empty() {
            return Err("RUSTUDIO_VOICE_GATEWAY_BIND cannot be empty.".into());
        }
        Ok(Self { bind, openai_api_key, gateway_token })
    }

    fn from_env() -> Result<Self, String> {
        let openai_api_key = env::var("OPENAI_API_KEY")
            .map_err(|_| "OPENAI_API_KEY is required on the gateway server.".to_string())?;
        let gateway_token = env::var("RUSTUDIO_VOICE_GATEWAY_TOKEN")
            .map_err(|_| "RUSTUDIO_VOICE_GATEWAY_TOKEN is required.".to_string())?;
        let bind = env::var("RUSTUDIO_VOICE_GATEWAY_BIND")
            .unwrap_or_else(|_| "127.0.0.1:8787".into());
        Self::new(openai_api_key, gateway_token, bind)
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter().zip(right).fold(0u8, |diff, (a, b)| diff | (a ^ b)) == 0
}

fn error_response(status: StatusCode, body: &str) -> ErrorResponse {
    Response::builder()
        .status(status)
        .body(Some(body.to_string()))
        .expect("static HTTP error response")
}

fn set_upstream_timeout(socket: &mut WebSocket<MaybeTlsStream<TcpStream>>) {
    match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => {
            let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
        }
        MaybeTlsStream::Rustls(stream) => {
            let _ = stream.sock.set_read_timeout(Some(READ_TIMEOUT));
        }
        _ => {}
    }
}

fn is_temporary_read_error(error: &WsError) -> bool {
    matches!(
        error,
        WsError::Io(io_error)
            if matches!(
                io_error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            )
    )
}

fn relay(client: &mut WebSocket<TcpStream>, upstream: &mut WebSocket<MaybeTlsStream<TcpStream>>) -> Result<(), String> {
    client.get_mut().set_read_timeout(Some(READ_TIMEOUT)).ok();
    set_upstream_timeout(upstream);

    loop {
        match client.read() {
            Ok(message) => {
                let close = message.is_close();
                upstream.send(message).map_err(|error| format!("OpenAI relay write failed: {error}"))?;
                if close {
                    break;
                }
            }
            Err(error) if is_temporary_read_error(&error) => {}
            Err(WsError::ConnectionClosed | WsError::AlreadyClosed) => break,
            Err(error) => return Err(format!("Gateway client read failed: {error}")),
        }

        match upstream.read() {
            Ok(message) => {
                let close = message.is_close();
                client.send(message).map_err(|error| format!("Gateway client write failed: {error}"))?;
                if close {
                    break;
                }
            }
            Err(error) if is_temporary_read_error(&error) => {}
            Err(WsError::ConnectionClosed | WsError::AlreadyClosed) => break,
            Err(error) => return Err(format!("OpenAI relay read failed: {error}")),
        }
    }
    Ok(())
}

fn handle_connection(stream: TcpStream, config: Config) -> Result<(), String> {
    let expected_token = config.gateway_token.clone();
    let mut client = accept_hdr(stream, move |request: &Request, response: Response| {
        if request.uri().path() != CLIENT_PATH {
            return Err(error_response(StatusCode::NOT_FOUND, "Not found"));
        }
        let supplied = request.headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or("");
        if !constant_time_eq(supplied.as_bytes(), expected_token.as_bytes()) {
            return Err(error_response(StatusCode::UNAUTHORIZED, "Unauthorized"));
        }
        Ok(response)
    }).map_err(|error| format!("Gateway WebSocket handshake failed: {error}"))?;

    let mut request = OPENAI_LIVE_URL
        .into_client_request()
        .map_err(|error| format!("Invalid OpenAI Live URL: {error}"))?;
    let openai_authorization = HeaderValue::from_str(&format!("Bearer {}", config.openai_api_key.trim()))
        .map_err(|error| format!("Invalid OpenAI API key header: {error}"))?;
    request.headers_mut().insert("Authorization", openai_authorization);

    let (mut upstream, _) = connect(request)
        .map_err(|error| format!("Could not connect to OpenAI GPT-Live: {error}"))?;
    relay(&mut client, &mut upstream)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::from_env().map_err(io::Error::other)?;
    let listener = TcpListener::bind(&config.bind)?;
    eprintln!("Rustudio GPT-Live gateway listening on {}", config.bind);
    eprintln!("Expose this service only behind TLS; the mobile app requires wss://.");
    let config = Arc::new(config);

    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let config = (*config).clone();
                thread::spawn(move || {
                    if let Err(error) = handle_connection(stream, config) {
                        // Do not log headers, tokens, audio frames, or message bodies.
                        eprintln!("GPT-Live gateway session ended: {error}");
                    }
                });
            }
            Err(error) => eprintln!("Gateway accept failed: {error}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_token_comparison_is_exact() {
        assert!(constant_time_eq(b"token-1234567890", b"token-1234567890"));
        assert!(!constant_time_eq(b"token-1234567890", b"token-1234567891"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }

    #[test]
    fn config_requires_both_server_side_secrets_and_valid_bind() {
        assert!(Config::new(String::new(), "gateway-token-123456".into(), "127.0.0.1:8787".into()).is_err());
        assert!(Config::new("sk-test".into(), "short".into(), "127.0.0.1:8787".into()).is_err());
        assert!(Config::new("sk-test".into(), "gateway-token-123456".into(), "127.0.0.1:8787".into()).is_ok());
        assert!(Config::new("sk-test".into(), "gateway-token-123456".into(), String::new()).is_err());
    }
}
