# syntax=docker/dockerfile:1
# Апплайенс Погребка: Alpine rootfs + bottle-agent + открытые VPN-коннекторы.
# Целевая платформа — x86_64 (WSL2); сборка всегда идёт под linux/amd64.

FROM --platform=linux/amd64 rust:1-alpine AS agent-builder
RUN rustup target add x86_64-unknown-linux-musl
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates
RUN cargo build --release -p agent --target x86_64-unknown-linux-musl

FROM --platform=linux/amd64 alpine:3.22 AS openfortivpn-builder
ARG OPENFORTIVPN_VERSION=1.24.2
RUN apk add --no-cache build-base autoconf automake libtool pkgconf openssl-dev curl ca-certificates
RUN curl -fsSL "https://github.com/adrienverge/openfortivpn/archive/refs/tags/v${OPENFORTIVPN_VERSION}.tar.gz" -o /tmp/openfortivpn.tar.gz \
    && mkdir /src \
    && tar -xzf /tmp/openfortivpn.tar.gz --strip-components=1 -C /src
WORKDIR /src
RUN autoreconf -fi \
    && ./configure --prefix=/usr --sysconfdir=/etc \
    && make -j"$(nproc)" \
    && make DESTDIR=/openfortivpn install

# Статический musl-бинарник по upstream-рецепту: OpenSSL и SQLite vendored,
# поэтому runtime Alpine не зависит от версий этих библиотек.
FROM --platform=linux/amd64 rust:1.92-slim AS snx-builder
ARG SNX_RS_VERSION=6.7.0
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
       build-essential musl-tools perl pkg-config curl ca-certificates \
    && rustup target add x86_64-unknown-linux-musl \
    && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL "https://github.com/ancwrd1/snx-rs/archive/refs/tags/v${SNX_RS_VERSION}.tar.gz" -o /tmp/snx-rs.tar.gz \
    && mkdir /src \
    && tar -xzf /tmp/snx-rs.tar.gz --strip-components=1 -C /src
WORKDIR /src
RUN cargo build --target x86_64-unknown-linux-musl \
    --features snxcore/vendored-openssl,snxcore/vendored-sqlite \
    -p snx-rs --profile lto

# alpine:3.22, а не 3.20: пакет wireguard-go (жёсткая runtime-зависимость
# агента — ip netns exec <ns> wireguard-go) отсутствует в репозиториях 3.20.
FROM --platform=linux/amd64 alpine:3.22
RUN apk add --no-cache \
    wireguard-go wireguard-tools openvpn openconnect openssl ppp \
    iproute2 iptables iptables-legacy ca-certificates
COPY --from=openfortivpn-builder /openfortivpn/usr/bin/openfortivpn /usr/bin/openfortivpn
COPY --from=snx-builder /src/target/x86_64-unknown-linux-musl/lto/snx-rs /usr/bin/snx-rs
# Старый inbox wsl.exe запускает boot-команду без PATH. Тогда execvp ищет
# программы только в /bin:/usr/bin, а iproute2, OpenVPN и iptables живут в
# /sbin:/usr/sbin. Симлинки нужны всем относительным вызовам агента, включая
# `ip netns exec <ns> openvpn`; busybox в /bin своих ip/iptables не имеет.
# Ядро inbox WSL 5.10 не поддерживает nft MASQUERADE: используем проверенный
# legacy backend, иначе агент зависает на установке NAT-правила.
RUN ln -sf /usr/sbin/iptables-legacy /usr/sbin/iptables \
    && ln -sf /sbin/ip /bin/ip && ln -sf /sbin/ip /usr/bin/ip \
    && ln -sf /usr/sbin/openvpn /bin/openvpn \
    && ln -sf /usr/sbin/openvpn /usr/bin/openvpn \
    && ln -sf /usr/bin/openconnect /bin/openconnect \
    && ln -sf /usr/bin/openfortivpn /bin/openfortivpn \
    && ln -sf /usr/bin/snx-rs /bin/snx-rs \
    && ln -sf /usr/sbin/pppd /bin/pppd \
    && ln -sf /usr/sbin/iptables /bin/iptables \
    && ln -sf /usr/sbin/iptables /usr/bin/iptables
COPY --from=agent-builder /build/target/x86_64-unknown-linux-musl/release/bottle-agent /bin/bottle-agent
RUN chmod 0755 /bin/bottle-agent /usr/bin/openfortivpn /usr/bin/snx-rs
COPY appliance/overlay/etc/wsl.conf /etc/wsl.conf
COPY appliance/overlay/etc/bottle-appliance-version /etc/bottle-appliance-version
CMD ["/bin/bottle-agent", "serve", "--boot"]
