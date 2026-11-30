FROM docker.io/library/rust:1-slim-bookworm AS build
WORKDIR /src
RUN apt-get update \
    && apt-get install -y --no-install-recommends git \
    && rm -rf /var/lib/apt/lists/*
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && touch src/main.rs && cargo fetch --locked
COPY src ./src
RUN cargo build --release --locked --offline --bin campus-sync

FROM docker.io/library/debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o 10001 -g 10001 -m 0770 /var/lib/open-campus
COPY --from=build /src/target/release/campus-sync /usr/local/bin/
COPY sources.example.toml /usr/share/doc/campus-sync/
WORKDIR /var/lib/open-campus
USER 10001:10001
ENTRYPOINT ["campus-sync"]
CMD ["daemon", "--config", "/etc/open-campus/sources.toml", "--db", "/var/lib/open-campus/open-campus.db", "--blob-dir", "/var/lib/open-campus/blobs"]
