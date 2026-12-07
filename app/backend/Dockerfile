FROM rust:1.96.1-bookworm@sha256:a339861ae23e9abb272cea45dfafde21760d2ce6577a70f8a926153677902663 AS build
WORKDIR /src
COPY shared shared
COPY backend/Cargo.toml backend/Cargo.lock backend/
COPY backend/src backend/src
RUN cargo build --manifest-path backend/Cargo.toml --release --locked

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
COPY backend/LICENSES /usr/share/doc/neurwerk-record/licenses
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /src/backend/target/release/meeting-transcription-backend /usr/local/bin/recorder
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/recorder"]
