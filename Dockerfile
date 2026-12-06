# syntax=docker/dockerfile:1.7

FROM node:22.12-bookworm-slim AS frontend-builder
WORKDIR /build/frontend
COPY frontend/package.json frontend/package-lock.json ./
RUN npm ci
COPY frontend/ ./
RUN npm run build

FROM rust:1.98-bookworm AS rust-builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY config/ ./config/
COPY contract/ ./contract/
COPY data/candidate_profile.example.json ./data/candidate_profile.example.json
COPY crates/ ./crates/
RUN cargo build --release --bin job-applier

FROM debian:bookworm-slim AS runtime

ENV DEBIAN_FRONTEND=noninteractive \
    JOB_APPLIER_ROOT=/app \
    RUST_LOG=info

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    chromium \
    curl \
    xvfb \
    x11vnc \
    sway \
    wayvnc \
    websockify \
    novnc \
    net-tools \
    procps \
    && rm -rf /var/lib/apt/lists/* \
    && ln -s /usr/share/novnc /usr/share/novnc/browser

WORKDIR /app
COPY --from=rust-builder /build/target/release/job-applier /usr/local/bin/job-applier
COPY config/ ./config/
COPY frontend/public/ ./frontend/public/
COPY --from=frontend-builder /build/frontend/dist/ ./frontend/dist/
RUN test -s /app/frontend/dist/frontend/browser/index.html \
    && test -n "$(find /app/frontend/dist/frontend/browser -type f -name '*.js' -print -quit)"
COPY deploy/defaults/ /opt/job-applier-defaults/
COPY deploy/docker-entrypoint.sh /usr/local/bin/job-applier-entrypoint

RUN chmod 0755 /usr/local/bin/job-applier /usr/local/bin/job-applier-entrypoint \
    && groupadd --gid 10001 job-applier \
    && useradd --uid 10001 --gid job-applier --home-dir /app --no-create-home --shell /usr/sbin/nologin job-applier \
    && mkdir -p /app/data /app/output/applications /app/output/applied /app/.browser_profile /app/.browser_profile_firefox /run/job-applier-viewer \
    && chown -R job-applier:job-applier /app/data /app/output /app/.browser_profile /app/.browser_profile_firefox /run/job-applier-viewer

USER job-applier
EXPOSE 8000

HEALTHCHECK --interval=30s --timeout=10s --start-period=15s --retries=5 \
    CMD ["curl", "-fsS", "http://127.0.0.1:8000/api/health/internal"]

ENTRYPOINT ["job-applier-entrypoint"]
CMD ["/usr/local/bin/job-applier", "web", "--host", "0.0.0.0", "--port", "8000"]
