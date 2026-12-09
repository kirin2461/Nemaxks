# Build context = КОРЕНЬ репозитория (нужны proto/ и весь workspace rust-services/)
FROM rust:1.89-slim AS builder

# protoc нужен tonic-build (build.rs)
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    protobuf-compiler \
    pkg-config \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /usr/src/app
COPY proto ./proto
COPY rust-services ./rust-services

WORKDIR /usr/src/app/rust-services
RUN cargo build --release -p search-service

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends libssl3 ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /usr/src/app/rust-services/target/release/search-service /usr/local/bin/search-service

EXPOSE 50052
CMD ["search-service"]
