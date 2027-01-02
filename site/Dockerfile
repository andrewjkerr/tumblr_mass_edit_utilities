# Build in three steps so that changing our own code does not recompile every dependency:
# 1. `planner` lists the dependencies, 2. `builder` compiles just those (cached by Docker),
# then compiles our code, 3. `runtime` is a small image holding only the finished binary.
FROM rust:1-bookworm AS chef
RUN cargo install cargo-chef --locked
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
# The compiler checks SQL against the saved `.sqlx/` files instead of a live database.
ENV SQLX_OFFLINE=true
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN cargo build --release --bin tumblr_site

FROM debian:bookworm-slim AS runtime
# CA certificates let the app make HTTPS calls to Tumblr. The page templates, htmx and the
# database migrations are compiled into the binary, so nothing else needs copying.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 app
COPY --from=builder /app/target/release/tumblr_site /usr/local/bin/tumblr_site
USER app
EXPOSE 3001
CMD ["tumblr_site", "serve"]
