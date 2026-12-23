# --- build: static musl binary ---
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
# Cache dependencies separately from the source.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked && rm -rf src
COPY src ./src
RUN touch src/main.rs && cargo build --release --locked

# --- run ---
FROM alpine:3
RUN apk add --no-cache ca-certificates \
 && adduser -D -H -u 10001 radio \
 && mkdir /data && chown radio:radio /data
COPY --from=build /src/target/release/viboplr-radio-api /usr/local/bin/viboplr-radio-api
USER radio
ENV RADIO_DB_PATH=/data/radio.sqlite \
    RADIO_BIND=0.0.0.0:8080
VOLUME /data
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=3s --start-period=10s \
  CMD wget -qO- http://127.0.0.1:8080/health || exit 1
ENTRYPOINT ["/usr/local/bin/viboplr-radio-api"]
