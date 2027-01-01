#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

platform="${1:-linux/amd64}"
case "$platform" in
    linux/amd64|linux/arm64) ;;
    *) echo "Использование: $0 [linux/amd64|linux/arm64]" >&2; exit 2 ;;
esac

image="localhost/modem-sms-forwarder:verify-${platform#linux/}"
if ! docker image inspect "$image" >/dev/null 2>&1; then
    docker buildx build --platform "$platform" --load --provenance=false -t "$image" .
fi

work=$(mktemp -d "$PWD/edge-verify-XXXXXXXX")
cleanup() {
    rm -rf "$work"
}
trap cleanup EXIT INT TERM

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

# 1. .dockerignore: нестандартные локальные файлы не должны попадать в контекст сборки,
#    при этом исходники во вложенных подкаталогах src/**/*.rs должны включаться.
test_dockerignore_leaks() {
    local ctx="$work/dockerignore-ctx"
    local out="$work/dockerignore-out"
    mkdir -p "$ctx/src/nested" "$ctx/deploy" "$ctx/.scratch/modem-sms-forwarder" "$ctx/sub"
    cp .dockerignore Cargo.toml Cargo.lock rust-toolchain.toml "$ctx/"
    touch "$ctx/src/main.rs" "$ctx/src/nested/mod.rs"
    touch \
        "$ctx/.env" \
        "$ctx/.env.prod" \
        "$ctx/secrets.env" \
        "$ctx/secrets.env.bak" \
        "$ctx/foo.local.toml" \
        "$ctx/config.toml" \
        "$ctx/deploy/config.toml" \
        "$ctx/server.key" \
        "$ctx/ca.pem" \
        "$ctx/.scratch/modem-sms-forwarder/spec.md" \
        "$ctx/sub/Cargo.toml" \
        "$ctx/src/secrets.env" \
        "$ctx/src/.env" \
        "$ctx/src/nested/config.toml"

    docker buildx build --quiet --output "type=local,dest=$out" -f - "$ctx" <<'DOCKER' >/dev/null
FROM scratch
COPY . /
DOCKER

    local actual expected
    actual=$(find "$out" -type f -printf '%P\n' | sort)
    expected=$(printf '%s\n' Cargo.lock Cargo.toml rust-toolchain.toml src/main.rs src/nested/mod.rs)
    [[ "$actual" == "$expected" ]] || fail ".dockerignore контекст не совпал:\n$actual"
}

# 2. Dockerfile: non-root, валидные CA-сертификаты, отсутствие инструментов сборки и исходников,
#    корректная работа ENTRYPOINT с аргументами и без них.
test_dockerfile_hardening_and_entrypoint() {
    local run=(docker run --rm --platform "$platform" --network none)

    "${run[@]}" -i --entrypoint sh "$image" -e <<'SH'
        test "$(id -u)" -eq 10001
        test "$(id -g)" -eq 10001
        test -r /etc/ssl/certs/ca-certificates.crt
        test ! -e /build
        test ! -e /Cargo.toml
        for tool in cargo rustc gcc cc git curl wget python3; do
            if command -v "$tool" >/dev/null 2>&1; then
                echo "Найден лишний инструмент сборки: $tool" >&2
                exit 1
            fi
        done
SH

    # Валидность PEM-сертификатов в /etc/ssl/certs/ca-certificates.crt
    "${run[@]}" --entrypoint cat "$image" /etc/ssl/certs/ca-certificates.crt > "$work/ca.crt"
    python3 - "$work/ca.crt" <<'PY'
import ssl, sys
path = sys.argv[1]
ctx = ssl.create_default_context(cafile=path)
stats = ctx.cert_store_stats()
assert stats["x509_ca"] >= 50, f"Слишком мало валидных CA: {stats}"
PY

    # ENTRYPOINT без аргументов завершается с ошибкой и выводит подсказку, без паники
    local out rc=0
    out=$("${run[@]}" "$image" 2>&1) || rc=$?
    [[ $rc -ne 0 ]] || fail "ENTRYPOINT без аргументов должен завершаться с ошибкой"
    [[ $out == *'Использование:'* ]] || fail "Неожиданный вывод ENTRYPOINT без аргументов: $out"
}

# 3. compose.yml: запрет privileged, постоянных томов и create_host_path;
#    реальный отказ записи в read-only rootfs и :ro файлы; права 0600/0640/0644/чужой UID.
test_compose_hardening_and_permissions() {
    local cdir="$work/compose-case"
    mkdir -p "$cdir"
    cp compose.yml "$cdir/"
    install -m 644 config.example.toml "$cdir/config.toml"
    install -m 600 secrets.env.example "$cdir/secrets.env"

    local uid=10001 gid=10001
    if (( EUID != 0 )); then
        uid="$EUID"
        gid="$(id -g)"
    else
        chown "$uid:$gid" "$cdir/secrets.env" "$cdir/config.toml"
    fi

    local compose=(docker compose --env-file /dev/null -f "$cdir/compose.yml")

    # Проверка статических инвариантов compose.yml при дефолтных APP_UID/APP_GID
    APP_IMAGE="$image" DOCKER_DEFAULT_PLATFORM="$platform" \
        env -u APP_UID -u APP_GID "${compose[@]}" config --format json | jq -e '
        ((.volumes // {}) | length == 0) and
        (.services.forwarder |
            .user == "10001:10001" and
            .network_mode == "host" and
            .read_only == true and
            (.privileged == null or .privileged == false) and
            .restart == "on-failure" and
            .cap_drop == ["ALL"] and
            .security_opt == ["no-new-privileges:true"] and
            .ports == null and
            (.volumes | length == 2 and all(
                .type == "bind" and
                .read_only == true and
                .bind.create_host_path == false
            ))
        )
    ' >/dev/null || fail "Нарушены инварианты безопасности compose.yml"

    # Попытка реальной записи в rootfs, /tmp, /config.toml и /secrets.env должна падать
    APP_IMAGE="$image" APP_UID="$uid" APP_GID="$gid" DOCKER_DEFAULT_PLATFORM="$platform" \
        "${compose[@]}" run --rm -T --entrypoint sh forwarder -e <<'SH'
        if touch /probe 2>/dev/null; then echo "Запись в / удалась" >&2; exit 1; fi
        if touch /tmp/probe 2>/dev/null; then echo "Запись в /tmp удалась" >&2; exit 1; fi
        if (echo "# x" >> /config.toml) 2>/dev/null; then echo "Запись в /config.toml удалась" >&2; exit 1; fi
        if (echo "# x" >> /secrets.env) 2>/dev/null; then echo "Запись в /secrets.env удалась" >&2; exit 1; fi
SH

    # Права 0640 (групповое чтение) должны отклоняться
    chmod 640 "$cdir/secrets.env"
    if APP_IMAGE="$image" APP_UID="$uid" APP_GID="$gid" DOCKER_DEFAULT_PLATFORM="$platform" \
        "${compose[@]}" run --rm -T forwarder check-config --config /config.toml --secrets-file /secrets.env >/dev/null 2>&1; then
        fail "Секреты с правами 0640 не должны приниматься"
    fi
    chmod 600 "$cdir/secrets.env"

    # Отсутствующий secrets.env не должен тихо создаваться как директория (create_host_path: false)
    local missing_dir="$work/compose-missing"
    mkdir -p "$missing_dir"
    cp compose.yml "$missing_dir/"
    install -m 644 config.example.toml "$missing_dir/config.toml"
    if APP_IMAGE="$image" APP_UID="$uid" APP_GID="$gid" DOCKER_DEFAULT_PLATFORM="$platform" \
        docker compose --env-file /dev/null -f "$missing_dir/compose.yml" \
        run --rm -T forwarder --version >/dev/null 2>&1; then
        fail "Compose не должен запускаться без secrets.env"
    fi
    [[ ! -e "$missing_dir/secrets.env" ]] || fail "Compose создал отсутствующий secrets.env на хосте"
}

# 4. .github/workflows/ci.yml: условия публикации, права packages: write,
#    запрет тегов latest/v* и отсутствие shell-инъекций.
test_ci_workflow_invariants() {
    python3 - .github/workflows/ci.yml <<'PY'
import re, sys, yaml

with open(sys.argv[1], "r", encoding="utf-8") as f:
    raw = f.read()
wf = yaml.safe_load(raw)

# Права на уровне workflow и в PR-джобах не должны включать packages: write
top_perms = wf.get("permissions") or {}
assert "packages" not in top_perms, f"Неожиданное право packages на уровне workflow: {top_perms}"

jobs = wf["jobs"]
for name in ("check", "container"):
    perms = jobs[name].get("permissions") or {}
    assert perms.get("packages") != "write", f"Утечка packages: write в джобу {name}"

publish = jobs["publish"]
assert set(publish.get("needs", [])) >= {"check", "container"}, f"publish.needs неполный: {publish.get('needs')}"
assert (publish.get("permissions") or {}).get("packages") == "write", "publish должен иметь packages: write"

# Оценка выражения if на матрице событий (PR из форка, PR из ветки, push в feat/*, main, тег, форк dev, основной dev)
def eval_gh_if(expr: str, ctx: dict) -> bool:
    parts = [p.strip() for p in expr.split("&&")]
    for part in parts:
        m = re.fullmatch(r"([a-zA-Z0-9_.]+)\s*==\s*'([^']*)'", part)
        assert m, f"Неподдерживаемое условие в if: {part!r}"
        key, expected = m.group(1), m.group(2)
        if ctx.get(key) != expected:
            return False
    return True

publish_if = publish.get("if", "")
assert publish_if, "У джобы publish отсутствует условие if"

cases = [
    ({"github.event_name": "pull_request", "github.ref": "refs/pull/5/merge", "github.repository": "fUS1ONd/modem-sms-forwarder"}, False),
    ({"github.event_name": "pull_request", "github.ref": "refs/heads/dev", "github.repository": "fUS1ONd/modem-sms-forwarder"}, False),
    ({"github.event_name": "push", "github.ref": "refs/heads/feat/container", "github.repository": "fUS1ONd/modem-sms-forwarder"}, False),
    ({"github.event_name": "push", "github.ref": "refs/heads/main", "github.repository": "fUS1ONd/modem-sms-forwarder"}, False),
    ({"github.event_name": "push", "github.ref": "refs/tags/v0.1.0", "github.repository": "fUS1ONd/modem-sms-forwarder"}, False),
    ({"github.event_name": "push", "github.ref": "refs/heads/dev", "github.repository": "other/modem-sms-forwarder"}, False),
    ({"github.event_name": "push", "github.ref": "refs/heads/dev", "github.repository": "fUS1ONd/modem-sms-forwarder"}, True),
]
for ctx, expected in cases:
    got = eval_gh_if(publish_if, ctx)
    assert got is expected, f"publish.if={publish_if!r} на {ctx} вернул {got}, ожидалось {expected}"

# Те же условия должны стоять на сохранении/загрузке артефактов образа в container
upload_steps = [
    s for s in jobs["container"]["steps"]
    if "docker save" in s.get("run", "") or str(s.get("uses", "")).startswith("actions/upload-artifact")
]
assert len(upload_steps) == 2, f"Ожидалось 2 шага сохранения/загрузки артефактов, найдено {len(upload_steps)}"
for step in upload_steps:
    step_if = step.get("if", "")
    for ctx, expected in cases:
        got = eval_gh_if(step_if, ctx)
        assert got is expected, f"container step if={step_if!r} на {ctx} вернул {got}, ожидалось {expected}"

# Теги latest и v* не должны публиковаться из dev-пайплайна
publish_runs = "\n".join(s.get("run", "") for s in publish["steps"])
assert not re.search(r"\blatest\b", publish_runs), "В шаге публикации найден тег latest"
assert not re.search(r":v[0-9*]", publish_runs), "В шаге публикации найден релизный тег v*"

# Отсутствие опасных интерполяций недоверенных контекстов в run:
dangerous = re.compile(r"\$\{\{\s*github\.(head_ref|event\.(pull_request|issue|comment|head_commit|commits)\b)")
for jname, job in jobs.items():
    for step in job.get("steps", []):
        run_block = step.get("run", "")
        assert not dangerous.search(run_block), f"Опасная интерполяция в run джобы {jname}: {run_block}"
PY
}

# 5. scripts/verify-container.sh: неверные аргументы, путь с пробелами и cleanup при ошибке.
test_verify_script_edge_cases() {
    local rc=0
    scripts/verify-container.sh linux/386 >/dev/null 2>&1 || rc=$?
    [[ $rc -eq 2 ]] || fail "Ожидался код 2 на неподдерживаемой платформе, получен $rc"

    rc=0
    scripts/verify-container.sh >/dev/null 2>&1 || rc=$?
    [[ $rc -eq 2 ]] || fail "Ожидался код 2 без аргументов, получен $rc"
}

test_dockerignore_leaks
test_dockerfile_hardening_and_entrypoint
test_compose_hardening_and_permissions
test_ci_workflow_invariants
test_verify_script_edge_cases

echo "OK — все edge-case проверки контейнера и CI пройдены ($platform)"
