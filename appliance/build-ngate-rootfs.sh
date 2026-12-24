#!/usr/bin/env bash
# Сборка отдельного NGate rootfs из официальных .deb-пакетов пользователя:
# Debian 12 + bottle-agent + КриптоПро CSP + cprongate-console.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PACKAGES_DIR="${1:-${NGATE_PACKAGES_DIR:-}}"
IMAGE="pogrebok-ngate-appliance:latest"
PLATFORM="linux/amd64"
ARTIFACT_DIR="$ROOT_DIR/artifacts"
ARTIFACT="$ARTIFACT_DIR/pogrebok-ngate-rootfs.tar.gz"
STAGING_DIR="$ROOT_DIR/appliance/.ngate-packages"

if [[ -z "$PACKAGES_DIR" ]]; then
    cat >&2 <<'EOF'
ERROR: укажите каталог с официальными .deb-пакетами КриптоПро.
Использование:
  bash appliance/build-ngate-rootfs.sh /путь/к/распакованным-deb

В каталоге должны быть cprongate-console и пакеты КриптоПро CSP для
linux/amd64. Загрузите их по своей лицензии с официального сайта и
распакуйте заранее. Пакеты не входят в репозиторий и после сборки удаляются
из временного каталога appliance/.ngate-packages.
EOF
    exit 2
fi
if [[ ! -d "$PACKAGES_DIR" ]]; then
    echo "ERROR: каталог пакетов не найден: $PACKAGES_DIR" >&2
    exit 2
fi

shopt -s nullglob
packages=("$PACKAGES_DIR"/*.deb)
shopt -u nullglob
if (( ${#packages[@]} == 0 )); then
    echo "ERROR: в $PACKAGES_DIR нет .deb-пакетов" >&2
    exit 2
fi
console_found=false
csp_found=false
for package in "${packages[@]}"; do
    name="$(basename "$package")"
    lower="${name,,}"
    case "$lower" in
        *cprongate*console*|*ngate*console*) console_found=true ;;
    esac
    case "$lower" in
        *csp*) csp_found=true ;;
    esac
done
if [[ "$console_found" != true || "$csp_found" != true ]]; then
    cat >&2 <<'EOF'
ERROR: не найден обязательный набор пакетов.
Нужны одновременно .deb cprongate-console (имя содержит cprongate/ngate и
console) и .deb КриптоПро CSP (имя содержит csp). Положите в этот каталог
только официальные amd64-пакеты нужной версии и повторите сборку.
EOF
    exit 2
fi

rm -rf "$STAGING_DIR"
mkdir -p "$STAGING_DIR"
cid=""
tmp_artifact=""
cleanup() {
    rm -rf "$STAGING_DIR"
    if [[ -n "$cid" ]]; then
        docker rm -f "$cid" >/dev/null 2>&1 || true
    fi
    if [[ -n "$tmp_artifact" ]]; then
        rm -f "$tmp_artifact"
    fi
}
trap cleanup EXIT
cp -- "${packages[@]}" "$STAGING_DIR/"

VERSION="$(awk -F'=' '/^\[workspace\.package\]/{in_section=1; next}
    in_section && $1 ~ /^[[:space:]]*version[[:space:]]*$/ {gsub(/[[:space:]\"]/, "", $2); print $2; exit}' \
    "$ROOT_DIR/Cargo.toml")"
if [[ -z "$VERSION" ]]; then
    echo "ERROR: version не найдена в [workspace.package] $ROOT_DIR/Cargo.toml" >&2
    exit 1
fi
mkdir -p "$ROOT_DIR/appliance/overlay/etc"
echo "$VERSION" > "$ROOT_DIR/appliance/overlay/etc/bottle-appliance-version"
echo "==> Версия NGate appliance: $VERSION"

echo "==> docker build $IMAGE ($PLATFORM)"
docker build -f "$ROOT_DIR/appliance/Dockerfile.ngate" -t "$IMAGE" \
    --platform "$PLATFORM" "$ROOT_DIR"

echo "==> smoke-проверка NGate образа"
docker run --rm --platform "$PLATFORM" --entrypoint /bin/sh "$IMAGE" \
    -c '/bin/bottle-agent serve --help | grep -q -- "--control-port" \
        && /bin/bottle-agent serve --help | grep -q -- "--network-scope" \
        && cat /etc/bottle-appliance-version \
        && test -f /etc/wsl.conf \
        && test -x /opt/cprongate/ngateconsoleclient \
        && ! ldd /opt/cprongate/ngateconsoleclient 2>&1 | grep -q "not found" \
        && env -i PATH=/bin:/usr/bin ip -Version >/dev/null \
        && env -i PATH=/bin:/usr/bin iptables --version | grep -q legacy \
        && echo SMOKE-OK'

echo "==> экспорт NGate rootfs"
cid="$(docker create "$IMAGE" /bin/true)"
mkdir -p "$ARTIFACT_DIR"
tmp_artifact="$(mktemp "$ARTIFACT_DIR/pogrebok-ngate-rootfs.tar.gz.XXXXXX")"
docker export "$cid" | gzip > "$tmp_artifact"
mv "$tmp_artifact" "$ARTIFACT"
echo "==> Готово: $ARTIFACT ($(du -h "$ARTIFACT" | cut -f1))"
