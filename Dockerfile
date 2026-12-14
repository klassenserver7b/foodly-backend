# Production image for the Foodly backend.
# Built natively on the target host (arm64 Oracle VM or x86), no cross-compile.

FROM rust:1-bookworm AS build
WORKDIR /src

# Cache the dependency build separately from our sources.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src/bin \
    && echo 'fn main() {}' > src/main.rs \
    && echo '' > src/lib.rs \
    && for b in seed invite tag-icon; do echo 'fn main() {}' > "src/bin/$b.rs"; done \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
# Touch so cargo rebuilds our crate instead of reusing the dummy artifacts.
RUN touch src/main.rs src/lib.rs \
    && cargo build --release --locked --bins

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

RUN groupadd --system --gid 10001 foodly \
    && useradd --system --uid 10001 --gid foodly --no-create-home foodly \
    && mkdir -p /data/images \
    && chown foodly:foodly /data/images

# /app stays owned by root: the backend must not be able to write a `.env`
# here, so missing secrets abort startup instead of being generated and lost
# on the next container restart.
WORKDIR /app
COPY resources/mock ./resources/mock
COPY --from=build /src/target/release/foodly-backend /src/target/release/seed /src/target/release/invite /src/target/release/tag-icon /usr/local/bin/

# Late, so a new commit only rebuilds this layer. Reported by GET /api/v1/health;
# deploy/auto-update.sh passes the SHA it deploys.
ARG FOODLY_COMMIT=unknown
ENV FOODLY_COMMIT=${FOODLY_COMMIT}

USER foodly
ENV SERVER_ADDRESS=0.0.0.0 \
    SERVER_PORT=8080 \
    IMAGE_STORAGE_PATH=/data/images
EXPOSE 8080
CMD ["foodly-backend"]
