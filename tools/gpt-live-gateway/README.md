# Rustudio GPT-Live gateway

This small server keeps the OpenAI project API key off the iOS app. Rustudio connects
to this relay with a separate gateway bearer token; the relay opens the primary
GPT-Live WebSocket using the server-side `OPENAI_API_KEY`.

## Environment

- `OPENAI_API_KEY`: OpenAI project API key. Store this only as a server secret.
- `RUSTUDIO_VOICE_GATEWAY_TOKEN`: random bearer token entered in Rustudio Voice Mode.
  Use at least 32 random bytes.
- `RUSTUDIO_VOICE_GATEWAY_BIND`: optional bind address; defaults to `127.0.0.1:8787`.

## Run

```sh
OPENAI_API_KEY='...' \
RUSTUDIO_VOICE_GATEWAY_TOKEN='...' \
RUSTUDIO_VOICE_GATEWAY_BIND='127.0.0.1:8787' \
cargo run --release --manifest-path tools/gpt-live-gateway/Cargo.toml
```

For a native process, keep the default loopback bind and expose it through a TLS reverse proxy (for example Caddy or nginx). For a container, the Dockerfile binds to `0.0.0.0:8787`; keep that port on a private container network and terminate TLS at the proxy. Then configure Rustudio with:

```text
wss://your-host.example/v1/live/sessions
```

Do not expose this plain-HTTP listener directly to the internet. The gateway does
not log bearer tokens, audio, or WebSocket message bodies. It forwards the GPT-Live
protocol without interpreting or modifying session events.

## Billing and lifecycle

A client connection creates a billable GPT-Live session only after Rustudio sends
`session.start`. The app sends `session.close` when Voice Mode stops and waits for
`session.closed`; backend model and tool usage remain separately billed.
