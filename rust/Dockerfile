FROM rust:bookworm AS build
WORKDIR /src
COPY rust/Cargo.toml rust/Cargo.lock rust/
COPY rust/src rust/src
COPY src/freehand/prompt.md src/freehand/model-metadata.json src/freehand/
COPY src/freehand/web/md.js src/freehand/web/terminal.js src/freehand/web/
RUN cargo build --release --locked --manifest-path rust/Cargo.toml

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends bash ca-certificates git \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -s /bin/bash freehand \
    && install -d -o freehand -g freehand /data /work
COPY --from=build /src/rust/target/release/freehand-rs /usr/local/bin/freehand-rs
USER freehand
ENV FREEHAND_HOME=/data
WORKDIR /work
ENTRYPOINT ["freehand-rs"]
