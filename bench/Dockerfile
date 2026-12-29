# Tools for the benchmark. Build it from the root of the repository.
FROM rust:1.101-slim-trixie AS build
WORKDIR /src
COPY . .
# The same kind of file as in the releases.
RUN apt-get update && apt-get install -y --no-install-recommends musl-tools
RUN rustup target add x86_64-unknown-linux-musl && cargo build --release --locked --target x86_64-unknown-linux-musl

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl hyperfine time
RUN cd /tmp \
 && curl -sSfLO https://github.com/wagoodman/dive/releases/download/v0.13.1/dive_0.13.1_linux_amd64.tar.gz \
 && curl -sSfLO https://github.com/deveshctl/layerx/releases/download/v1.7.0/layerx_linux_amd64.tar.gz \
 && echo "0970549eb4a306f8825a84145a2534153badb4d7dcf3febd1967c706367c3d0e  dive_0.13.1_linux_amd64.tar.gz" > sums \
 && echo "8ef4329c699d0339688b931dd5a50236dcffd92e023731f4c0d4fd8c2f7958ea  layerx_linux_amd64.tar.gz" >> sums \
 && sha256sum -c sums \
 && for f in *.tar.gz; do tar xzf "$f"; done \
 && find . -type f \( -name dive -o -name layerx \) -exec mv {} /usr/local/bin/ \;
COPY --from=build /src/target/x86_64-unknown-linux-musl/release/drillcore /usr/local/bin/
COPY bench/measure.sh /
ENTRYPOINT ["sh", "/measure.sh"]
