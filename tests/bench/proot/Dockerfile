# ARM64 Linux runner for Route A benchmarks: Native (chroot) vs Appine vs PRoot 5.4.0.
# Copies Alpine's static PRoot 5.4.0 (seccomp_filter=yes, process_vm=yes) into Debian Trixie
# so release appine-run (built against Debian Trixie glibc) runs side-by-side with PRoot.
FROM alpine:3.24 AS proot-src
RUN apk add --no-cache proot-static

FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        python3 \
        time \
        gcc \
        musl-tools \
        git \
        procps \
        tar \
        gzip \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=proot-src /usr/bin/proot.static /usr/local/bin/proot
RUN chmod +x /usr/local/bin/proot
