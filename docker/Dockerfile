# TinyDict Wyoming STT server.
#
#   docker build -f docker/Dockerfile -t tinydict-server .
#   docker run -d --name tinydict-server --restart unless-stopped \
#       --network host \
#       -v tinydict-data:/var/lib/tinydict \
#       tinydict-server
#
# --network host is needed for mDNS announcement (UDP 5353) and LAN reach.
# Wyoming has no authentication by design — do not publish the port
# outside a trusted LAN.

FROM rust:1.85-slim AS build
WORKDIR /src
# Whole workspace context: cargo loads every workspace member manifest,
# even though only tinydict-server is built. (See .dockerignore.)
COPY . .
RUN cargo build --release -p tinydict-server

FROM debian:bookworm-slim
RUN useradd -r -u 10001 tinydict
COPY --from=build /src/target/release/tinydict-server /usr/local/bin/tinydict-server
# Only the ASR bundle is needed (no espeak data: no wake-word matching).
COPY models/en-ru-uk.tzf.gz models/silero_vad.onnx.gz \
     models/tinylid.bin.gz models/tinypar.tpar.gz /usr/share/tinydict/models/
RUN mkdir -p /var/lib/tinydict && chown tinydict:tinydict /var/lib/tinydict
USER tinydict
EXPOSE 10300/tcp 5353/udp
ENV RUST_LOG=info
ENTRYPOINT ["tinydict-server"]
CMD ["--bind", "0.0.0.0", "--port", "10300", \
     "--models", "/usr/share/tinydict/models", \
     "--app-data", "/var/lib/tinydict", \
     "--default-lang", "ru", "--zeroconf"]
