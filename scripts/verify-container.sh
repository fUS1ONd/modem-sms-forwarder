#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

usage() {
    echo "Использование: $0 linux/amd64|linux/arm64" >&2
    exit 2
}
[ "$#" -eq 1 ] || usage
case "$1" in
    linux/amd64|linux/arm64) platform=$1 ;;
    *) usage ;;
esac
image="localhost/modem-sms-forwarder:verify-${platform#linux/}"
docker buildx build --platform "$platform" --load --provenance=false -t "$image" .
run=(docker run --rm --platform "$platform" --network none)
version="modem-sms-forwarder $(awk -F '"' '/^version = /{print $2; exit}' Cargo.toml)"
[[ $("${run[@]}" "$image" --version) == "$version" ]]
echo "$platform — $version"

[[ $(docker image inspect -f '{{.Os}}/{{.Architecture}}' "$image") == "$platform" ]]
"${run[@]}" -i --entrypoint sh "$image" -e <<'SH'
    test "$(id -u)" -ne 0
    grep -q "BEGIN CERTIFICATE" /etc/ssl/certs/ca-certificates.crt
    stat -c "Бинарный файл — %s байт" /usr/local/bin/modem-sms-forwarder
SH
docker image inspect -f 'Образ — {{.Size}} байт' "$image"

work=
container=
cleanup() {
    if [[ -n $container ]]; then
        docker rm -f "$container" >/dev/null 2>&1 || true
    fi
    if [[ -n $work ]]; then
        rm -rf "$work"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
work=$(mktemp -d "$PWD/verify-XXXXXXXX")
container=$(docker create --platform "$platform" "$image" --version)
docker export "$container" | tar -tf - > "$work/files"
if grep -Eq '(^|/)(config\.toml|secrets\.env)$' "$work/files"; then
    echo "В образ попали локальные настройки" >&2
    exit 1
fi

mkdir -p "$work/context/src"
cp .dockerignore Cargo.toml "$work/context/"
touch "$work/context/"{config.toml,secrets.env,secrets.env.example,.env,.git,example.local.toml,debug.log,cert.pem,private.key,src/secrets.env}
docker buildx build --output "type=local,dest=$work/export" -f - "$work/context" <<'DOCKER'
FROM scratch
COPY . /
DOCKER
[[ $(find "$work/export" -type f -printf '%P\n') == Cargo.toml ]]

cp compose.yml "$work/"
install -m 644 config.example.toml "$work/config.toml"
install -m 600 secrets.env.example "$work/secrets.env"
APP_GID=$(id -g)
export APP_IMAGE="$image" APP_UID="$EUID" APP_GID DOCKER_DEFAULT_PLATFORM="$platform"
if (( EUID == 0 )); then
    APP_UID=10001
    APP_GID=10001
    chown "$APP_UID:$APP_GID" "$work/secrets.env"
fi
check=(check-config --config /config.toml --secrets-file /secrets.env)
run+=(-v "$work/config.toml:/config.toml:ro" -v "$work/secrets.env:/secrets.env:ro")
"${run[@]}" --user "$APP_UID:$APP_GID" "$image" "${check[@]}"

expect_denied() {
    local output
    if output=$("${run[@]}" --user "$1:$APP_GID" "$image" "${check[@]}" 2>&1); then
        echo "Неожиданный доступ к секретам" >&2
        exit 1
    fi
    if [[ $output != *'--secrets-file'*0600* ]]; then
        printf '%s\n' "$output" >&2
        return 1
    fi
}
expect_denied "$((APP_UID + 1))"
chmod 644 "$work/secrets.env"
expect_denied "$APP_UID"
chmod 600 "$work/secrets.env"

compose=(docker compose --env-file /dev/null -f "$work/compose.yml")
"${compose[@]}" config --format json | jq -e '
    .services.forwarder |
    .network_mode == "host" and .read_only and .restart == "on-failure" and
    .cap_drop == ["ALL"] and .security_opt == ["no-new-privileges:true"] and
    .ports == null and (.volumes | length == 2 and all(.type == "bind" and .read_only))
' >/dev/null
[[ $("${compose[@]}" run --rm -T forwarder --version) == "$version" ]]
"${compose[@]}" run --rm -T --entrypoint sh forwarder -e <<'SH'
    test "$(id -u)" -ne 0
    test ! -w /secrets.env
    test ! -w /config.toml
SH
"${compose[@]}" run --rm -T forwarder "${check[@]}"
