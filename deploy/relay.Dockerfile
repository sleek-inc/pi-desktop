# Static relay binary on a distroless image.
#   docker build -f deploy/relay.Dockerfile -t pi-relay .
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev linux-headers cmake perl make
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY .cargo .cargo
COPY crates crates
RUN cargo build --release --locked -p pi-relay && strip target/release/pi-relay

FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=build /src/target/release/pi-relay /pi-relay
ENV PI_RELAY_LISTEN=0.0.0.0:8787
EXPOSE 8787
ENTRYPOINT ["/pi-relay"]
