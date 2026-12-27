# Luxir single-binary search engine (see https://luxir.org/download/). Nightly builds are mutable: update
# LUXIR_VERSION (the commit printed by `luxir --version`) together with LUXIR_SHA256 when upgrading.
FROM debian:trixie-slim

ARG LUXIR_VERSION=0.2.0-dev-nightly-20261226-f7532e92ed682bd56d51a4c29f2ef0e8e5066bab
ARG LUXIR_URL=https://github.com/luxir-search/luxir/releases/download/nightly/luxir-nightly-linux-x86_64-v4
ARG LUXIR_SHA256=8b539e2198f01e7be51e742c6567a29e83052bcf3bb4dfc0eb367e16763adcdf

LABEL org.opencontainers.image.version="${LUXIR_VERSION}"

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && curl -fL --retry 3 "$LUXIR_URL" -o /usr/local/bin/luxir \
 && echo "$LUXIR_SHA256  /usr/local/bin/luxir" | sha256sum -c - \
 && chmod 0755 /usr/local/bin/luxir \
 && /usr/local/bin/luxir --version

EXPOSE 9400 9402

ENTRYPOINT ["/usr/local/bin/luxir"]
