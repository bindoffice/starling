# syntax=docker/dockerfile:1

FROM rust:bookworm AS build

ARG STARLING_VERSION=0.3.1

RUN apt-get update && \
    apt-get install -y --no-install-recommends pkg-config zlib1g-dev && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .

RUN cargo build --release --locked

FROM debian:bookworm-slim

ARG STARLING_VERSION=0.3.1

LABEL org.opencontainers.image.title="Starling" \
      org.opencontainers.image.version="${STARLING_VERSION}" \
      org.opencontainers.image.source="https://github.com/bindoffice/starling"

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates tzdata && \
    rm -rf /var/lib/apt/lists/* && \
    mkdir -p \
        /etc/starling/conf.d \
        /etc/starling/templates \
        /var/lib/starling/auto_https \
        /var/log/starling && \
    ln -s /var/lib/starling/auto_https /etc/starling/auto_https && \
    ln -s /var/log/starling /etc/starling/logs

COPY --from=build /src/target/release/starling /usr/local/bin/starling
COPY conf/mime.types /etc/starling/mime.types
COPY conf/starling.conf /etc/starling/starling.conf
COPY html /etc/starling/html

COPY docker-entrypoint.sh /usr/local/bin/starling-entrypoint

RUN chmod 755 /usr/local/bin/starling-entrypoint

WORKDIR /etc/starling

EXPOSE 80 443

ENTRYPOINT ["/usr/local/bin/starling-entrypoint"]
CMD ["-p", "/etc/starling", "-c", "starling.conf", "-g", "daemon off;"]
