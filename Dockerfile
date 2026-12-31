FROM rust:1.100.1-slim-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src/ src/
RUN cargo build --locked --release --bin modem-sms-forwarder

FROM debian:bookworm-slim
LABEL org.opencontainers.image.source="https://github.com/fUS1ONd/modem-sms-forwarder"
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /build/target/release/modem-sms-forwarder /usr/local/bin/
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/modem-sms-forwarder"]
