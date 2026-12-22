# syntax=docker/dockerfile:1.7
# ============================================================================
# pekko-agent Multi-Stage Docker Build
# ============================================================================
# Cargo.toml이 rust-pekko를 `../rust-pekko` path dependency로 쓰므로, rust-pekko를
# BuildKit named context `rust-pekko`로 넘깁니다(docker buildx 필요).
# 빌드:  docker buildx build --build-context rust-pekko=../rust-pekko \
#            --build-arg SERVICE=api-gateway -f infra/Dockerfile -t pekko-agent/api-gateway .
#        (docker compose는 docker-compose.yml의 additional_contexts로 같은 일을 합니다)
# 실행:  docker run -p 8080:8080 --env-file .env pekko-agent/api-gateway
# ============================================================================

# ── Stage 1: Builder ─────────────────────────────────────────────────────────
# 런타임(debian bookworm)과 glibc를 맞추려고 bookworm 기반 이미지를 씁니다.
FROM rust:1.92-slim-bookworm AS builder

# protobuf: api-gateway·pekko-persistence build.rs(google/protobuf/*.proto는 libprotobuf-dev),
# curl: utoipa-swagger-ui build.rs가 Swagger UI zip을 내려받음
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    protobuf-compiler \
    libprotobuf-dev \
    curl \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# ../rust-pekko path dependency
COPY --from=rust-pekko . /src/rust-pekko

WORKDIR /src/pekko-agent

# Cargo.lock은 커밋하지 않으므로(.gitignore) 빌드 때 의존성을 새로 풉니다.
COPY Cargo.toml ./

# Copy workspace members
COPY crates/   crates/
COPY services/ services/
COPY proto/    proto/

# Build argument: which service binary to produce
ARG SERVICE=api-gateway

# Release build (single service to minimize compile time)
RUN cargo build --release -p ${SERVICE} \
    && strip /src/pekko-agent/target/release/${SERVICE}

# ── Stage 2: Runtime ─────────────────────────────────────────────────────────
FROM debian:bookworm-slim AS runtime

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libssl3 \
    curl \
    && rm -rf /var/lib/apt/lists/*

ARG SERVICE=api-gateway
ENV SERVICE_NAME=${SERVICE}

COPY --from=builder /src/pekko-agent/target/release/${SERVICE} /usr/local/bin/service

# Non-root user for security
RUN useradd --no-create-home --shell /bin/false pekko
USER pekko

ENV RUST_LOG=info
EXPOSE 8080

# Health check (api-gateway exposes /api/health; EHS agents don't bind HTTP)
HEALTHCHECK --interval=15s --timeout=5s --start-period=30s --retries=3 \
    CMD curl -sf http://localhost:8080/api/health || exit 1

ENTRYPOINT ["/usr/local/bin/service"]
