# syntax=docker/dockerfile:1
# Built on this machine's own architecture, for the image's: compiling under emulation takes hours
FROM --platform=$BUILDPLATFORM rust:1-trixie AS build
ARG BUILDARCH TARGETARCH
WORKDIR /src

RUN <<'END'
set -eu
case "${TARGETARCH}" in
  amd64) cpu=x86_64; package=x86-64 ;;
  arm64) cpu=aarch64; package=aarch64 ;;
  *) echo "Scanbot has no image for ${TARGETARCH}" >&2; exit 1 ;;
esac
rustup target add "${cpu}-unknown-linux-gnu"
if [ "${BUILDARCH}" != "${TARGETARCH}" ]; then
  apt-get update
  apt-get install -y --no-install-recommends "gcc-${package}-linux-gnu" "libc6-dev-${TARGETARCH}-cross"
fi
# Compose files from before the Rust version start the pinger and its health check with python: see main.rs
mkdir .cargo /out /link
ln -s /app/scanbot /link/python
printf '[build]\ntarget = "%s"\n[target.%s]\nlinker = "%s"\n' "${cpu}-unknown-linux-gnu" "${cpu}-unknown-linux-gnu" \
  "${cpu}-linux-gnu-gcc" > .cargo/config.toml
END

# The libraries first, in a layer of their own: they change far less often than the bot
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release --locked

COPY src src
RUN touch src/main.rs && cargo build --release --locked && cp target/*/release/scanbot /out/

# Offline databases (DB-IP Lite, CC BY 4.0): countries for the flags, and networks (AS number
# and name) for the results files. CI passes this month as DBIP_MONTH so the download layer
# isn't reused from cache once a new month is out. This month's files aren't published on
# day one, so fall back to last month's.
FROM --platform=$BUILDPLATFORM rust:1-trixie AS databases
ARG DBIP_MONTH=
RUN <<'END' bash
set -euo pipefail
first="${DBIP_MONTH:-$(date -u +%Y-%m)}-01"
mkdir /out
for kind in country asn; do
  for month in "$(date -d "${first}" +%Y-%m)" "$(date -d "${first} - 1 day" +%Y-%m)"; do
    url="https://download.db-ip.com/free/dbip-${kind}-lite-${month}.mmdb.gz"
    # DB-IP rejects some programs' default User-Agent with HTTP 403
    if curl -fsSL --retry 2 -A "scanbot (+https://github.com/TheDyXer/scanbot)" -o /tmp/database.gz "${url}"; then
      gunzip -c /tmp/database.gz > "/out/dbip-${kind}-lite.mmdb"
      echo "Saved the DB-IP ${kind} database for ${month}"
      continue 2
    fi
  done
  echo "Could not download the DB-IP ${kind} database" >&2
  exit 1
done
END

FROM debian:trixie-slim

LABEL org.opencontainers.image.source="https://github.com/TheDyXer/scanbot" \
      org.opencontainers.image.description="Discord bot that scans lists of Minecraft Java and Bedrock servers" \
      org.opencontainers.image.licenses="MIT"

# Time zones, for TZ
COPY --from=databases /usr/share/zoneinfo /usr/share/zoneinfo
COPY --from=databases /out /app
COPY --from=build /out /app
COPY --from=build /link /usr/local/bin

# The bot reads token.txt from its working directory, so mount the folder
# holding token.txt at /data
WORKDIR /data
USER 1000:1000

CMD ["/app/scanbot"]
