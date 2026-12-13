FROM rust:1.88-bookworm AS build
WORKDIR /app
COPY tools/gpt-live-gateway/Cargo.toml ./Cargo.toml
COPY tools/gpt-live-gateway/src ./src
RUN cargo build --release

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 gateway
COPY --from=build /app/target/release/rustudio-gpt-live-gateway /usr/local/bin/gateway
USER gateway
ENV RUSTUDIO_VOICE_GATEWAY_BIND=0.0.0.0:8787
EXPOSE 8787
ENTRYPOINT ["/usr/local/bin/gateway"]
