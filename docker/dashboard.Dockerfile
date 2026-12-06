FROM rust:1-slim AS builder
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY assets ./assets
COPY skills ./skills
RUN cargo build --release --bin cuttle

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/*
COPY --from=builder /src/target/release/cuttle /usr/local/bin/cuttle
WORKDIR /app
EXPOSE 8080
ENTRYPOINT ["cuttle", "dashboard", "--foreground", "--no-open"]
CMD ["--site", "/app/cluster.yaml", "--controller-url", "http://cuttle-controller:8099", "--litellm-url", "http://router:4000", "--router-url", "http://router:4000", "--host", "0.0.0.0", "--port", "8080"]
