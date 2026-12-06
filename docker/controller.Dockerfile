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
EXPOSE 8099
ENTRYPOINT ["cuttle", "controller"]
CMD ["--site", "/app/cluster.yaml", "--host", "0.0.0.0", "--port", "8099"]
