# Rust service
FROM rust:1-bookworm AS rust
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release --locked

# React dashboard
FROM node:22-bookworm-slim AS web
WORKDIR /src/dashboard
RUN npm install -g pnpm@10.20.0
COPY dashboard/package.json dashboard/pnpm-lock.yaml dashboard/pnpm-workspace.yaml ./
RUN CI=true pnpm install --frozen-lockfile
COPY dashboard/ ./
RUN pnpm run build

# Runtime: Python for lab.py, plus the Rust binary and built dashboard
FROM python:3.12-slim-bookworm
WORKDIR /app
COPY python/requirements.lock.txt python/
RUN python -m venv .venv && .venv/bin/pip install --no-cache-dir -r python/requirements.lock.txt
COPY config.toml day.toml crypto.toml mm.toml ./
COPY python python
COPY --from=rust /src/target/release/paper-lab /usr/local/bin/paper-lab
COPY --from=web /src/dashboard/dist dashboard/dist
COPY scripts/fly-entrypoint.sh /usr/local/bin/fly-entrypoint.sh
# data/ and models/ live on the persistent volume mounted at /app/var
RUN ln -s var/data data && ln -s var/models models
ENV LAB_BIND=[::]:8080
ENTRYPOINT ["/usr/local/bin/fly-entrypoint.sh"]
CMD ["paper"]
