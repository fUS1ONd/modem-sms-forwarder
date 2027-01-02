#!/usr/bin/env python3
"""Проверяет релизный тег, историю Git, CHANGELOG.md и выбирает проверенный образ GHCR."""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import tomllib
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any

SEMVER_RE = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
SEMVER_TAG_RE = re.compile(r"^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
DIGEST_RE = re.compile(r"^sha256:[0-9a-f]{64}$")
SHA_40_RE = re.compile(r"^[0-9a-f]{40}$")
GITHUB_REPO_RE = re.compile(r"^([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)$")
REGISTRY_HOST_RE = re.compile(r"^([a-z0-9.-]+)(?::([0-9]{1,5}))?$")
REPO_SEGMENT_RE = re.compile(r"^[a-z0-9](?:[a-z0-9._-]*[a-z0-9])?$")
WWW_AUTH_PARAM_AT_RE = re.compile(r'([a-zA-Z0-9_-]+)=("([^"]*)"|([^\s,]+))')

OCI_INDEX_ACCEPT = (
    "application/vnd.oci.image.index.v1+json, "
    "application/vnd.docker.distribution.manifest.list.v2+json"
)
REQUIRED_PLATFORMS = ("linux/amd64", "linux/arm64")
DEFAULT_TIMEOUT_SECONDS = 30
SUBPROCESS_TIMEOUT_SECONDS = 60
MAX_HTTP_BODY_BYTES = 16 * 1024 * 1024


class VerificationError(RuntimeError):
    """Ошибка этапа проверки релизного тега с безопасным текстом."""

    def __init__(self, stage: str, message: str) -> None:
        super().__init__(message)
        self.stage = stage
        self.safe_message = message


@dataclass(frozen=True)
class GitReleaseInfo:
    tag: str
    version: str
    merge_sha: str
    parent1_sha: str
    parent2_sha: str
    sha_tag: str


@dataclass(frozen=True)
class RegistryImageInfo:
    image: str
    sha_tag: str
    digest: str
    platforms: list[str]


def clean_subprocess_env() -> dict[str, str]:
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    env["LANG"] = "C.UTF-8"
    env["LC_ALL"] = "C.UTF-8"
    env["TZ"] = "UTC"
    return env


def get_auth_token() -> str | None:
    for name in ("GH_TOKEN", "GITHUB_TOKEN"):
        value = os.environ.get(name, "").strip()
        if value:
            return value
    return None


def sanitize_text(text: str, secrets: list[str]) -> str:
    cleaned = text
    for secret in secrets:
        if secret:
            cleaned = cleaned.replace(secret, "[REDACTED]")
    return cleaned


def validate_base_url(raw_url: str, stage: str, label: str) -> str:
    parsed = urllib.parse.urlparse(raw_url)
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        raise VerificationError(stage, f"Некорректный URL для {label}")
    if parsed.username is not None or parsed.password is not None:
        raise VerificationError(stage, f"URL для {label} не должен содержать учётные данные")
    return raw_url.rstrip("/")


def validate_github_repo(github_repo: str) -> str:
    cleaned = github_repo.strip()
    match = GITHUB_REPO_RE.fullmatch(cleaned)
    if not match:
        raise VerificationError("CI", "Некорректный формат --github-repo: ожидается owner/repo")
    owner, repo = match.group(1), match.group(2)
    if owner in (".", "..") or repo in (".", ".."):
        raise VerificationError("CI", "Некорректные сегменты в --github-repo")
    return cleaned


def normalize_image_and_repo(image: str) -> tuple[str, str]:
    cleaned = image.strip()
    if (
        not cleaned
        or "@" in cleaned
        or "://" in cleaned
        or "`" in cleaned
        or any(ch.isspace() or ord(ch) < 32 or ord(ch) == 127 for ch in cleaned)
    ):
        raise VerificationError("образ GHCR", "Некорректный формат имени образа")
    parts = cleaned.split("/", 1)
    if len(parts) != 2:
        raise VerificationError("образ GHCR", "Имя образа должно содержать путь репозитория")
    first, rest = parts
    if ":" in rest:
        raise VerificationError("образ GHCR", "Имя образа не должно содержать тег")

    if "." in first or ":" in first or first.lower() == "localhost":
        host_lower = first.lower()
        host_match = REGISTRY_HOST_RE.fullmatch(host_lower)
        if not host_match:
            raise VerificationError("образ GHCR", "Некорректный хост реестра в имени образа")
        hostname, port_str = host_match.group(1), host_match.group(2)
        if ".." in hostname or hostname.startswith((".", "-")) or hostname.endswith((".", "-")):
            raise VerificationError("образ GHCR", "Некорректный хост реестра в имени образа")
        if port_str is not None:
            port_num = int(port_str)
            if not (1 <= port_num <= 65535):
                raise VerificationError("образ GHCR", "Некорректный порт реестра в имени образа")
        repo_path = rest.lower()
        normalized_image = f"{host_lower}/{repo_path}"
    else:
        repo_path = cleaned.lower()
        normalized_image = repo_path

    segments = repo_path.split("/")
    if len(segments) < 2:
        raise VerificationError("образ GHCR", "Имя образа должно содержать путь репозитория")
    for seg in segments:
        if seg in ("", ".", "..") or not REPO_SEGMENT_RE.fullmatch(seg):
            raise VerificationError("образ GHCR", "Некорректный путь репозитория в имени образа")
    return normalized_image, repo_path


def extract_image_repo(image: str) -> str:
    _, repo_path = normalize_image_and_repo(image)
    return repo_path


def run_git(repo: Path, *args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    try:
        proc = subprocess.run(
            ["git", "-C", str(repo), *args],
            env=clean_subprocess_env(),
            text=True,
            capture_output=True,
            timeout=SUBPROCESS_TIMEOUT_SECONDS,
        )
    except subprocess.TimeoutExpired as exc:
        raise VerificationError("Git", f"Команда git {args[0]} превысила таймаут") from exc
    if check and proc.returncode != 0:
        raise VerificationError("Git", f"Команда git {args[0]} завершилась с кодом {proc.returncode}")
    return proc


def check_git_topology(repo: Path, tag: str, main_ref: str) -> GitReleaseInfo:
    if not SEMVER_TAG_RE.fullmatch(tag):
        raise VerificationError("тег", f"Некорректный формат тега: ожидается vX.Y.Z, получено {tag!r}")

    shallow = run_git(repo, "rev-parse", "--is-shallow-repository").stdout.strip()
    if shallow == "true":
        raise VerificationError(
            "Git",
            "Репозиторий имеет неполную историю (shallow clone); требуется полная история",
        )

    tag_proc = run_git(repo, "rev-parse", "--verify", "--quiet", f"refs/tags/{tag}^{{commit}}", check=False)
    if tag_proc.returncode != 0 or not tag_proc.stdout.strip():
        raise VerificationError("тег", f"Тег {tag} не найден или не указывает на коммит")
    merge_sha = tag_proc.stdout.strip()
    if not SHA_40_RE.fullmatch(merge_sha):
        raise VerificationError("тег", f"Не удалось получить полный SHA коммита для тега {tag}")

    main_proc = run_git(repo, "rev-parse", "--verify", "--quiet", f"{main_ref}^{{commit}}", check=False)
    if main_proc.returncode != 0 or not main_proc.stdout.strip():
        raise VerificationError("Git", f"Ветка или ссылка {main_ref} не найдена")
    main_sha = main_proc.stdout.strip()

    first_parent_out = run_git(repo, "rev-list", "--first-parent", main_sha).stdout
    first_parent_commits = {line.strip() for line in first_parent_out.splitlines() if line.strip()}
    if merge_sha not in first_parent_commits:
        raise VerificationError(
            "Git",
            f"Коммит тега {tag} не принадлежит линии --first-parent истории {main_ref}",
        )

    parents_out = run_git(repo, "rev-list", "--parents", "-n", "1", merge_sha).stdout.strip()
    parts = parents_out.split()
    if len(parts) != 3 or parts[0] != merge_sha:
        raise VerificationError(
            "Git",
            f"Коммит тега {tag} должен быть merge-коммитом с ровно 2 родителями (найдено: {max(len(parts) - 1, 0)})",
        )
    parent1_sha, parent2_sha = parts[1], parts[2]
    if not SHA_40_RE.fullmatch(parent1_sha) or not SHA_40_RE.fullmatch(parent2_sha):
        raise VerificationError("Git", "Не удалось получить полные SHA родителей merge-коммита")
    if parent1_sha == parent2_sha:
        raise VerificationError("Git", "Родители merge-коммита не должны совпадать")

    merge_tree = run_git(repo, "rev-parse", f"{merge_sha}^{{tree}}").stdout.strip()
    parent2_tree = run_git(repo, "rev-parse", f"{parent2_sha}^{{tree}}").stdout.strip()
    if merge_tree != parent2_tree:
        raise VerificationError(
            "Git",
            "Дерево merge-коммита не совпадает с деревом второго родителя",
        )

    return GitReleaseInfo(
        tag=tag,
        version=tag[1:],
        merge_sha=merge_sha,
        parent1_sha=parent1_sha,
        parent2_sha=parent2_sha,
        sha_tag=f"sha-{parent2_sha[:7]}",
    )


def check_cargo_version(repo: Path, merge_sha: str, expected_version: str) -> None:
    proc = run_git(repo, "show", f"{merge_sha}:Cargo.toml", check=False)
    if proc.returncode != 0:
        raise VerificationError("версия", "Не удалось прочитать Cargo.toml из коммита тега")
    try:
        data = tomllib.loads(proc.stdout)
    except tomllib.TOMLDecodeError as exc:
        raise VerificationError("версия", f"Некорректный синтаксис Cargo.toml в коммите тега: {exc}") from exc
    package = data.get("package")
    raw_version = package.get("version") if isinstance(package, dict) else None
    if not isinstance(raw_version, str) or not SEMVER_RE.fullmatch(raw_version.strip()):
        raise VerificationError("версия", "В Cargo.toml коммита тега отсутствует корректное поле [package].version")
    actual_version = raw_version.strip()
    if actual_version != expected_version:
        raise VerificationError(
            "версия",
            f"Версия в Cargo.toml ({actual_version}) не совпадает с версией тега ({expected_version})",
        )


def check_and_extract_changelog(repo: Path, merge_sha: str, tag: str, repo_url: str | None) -> str:
    changelog_script = Path(__file__).resolve().parent / "generate-changelog.py"
    if not changelog_script.is_file():
        raise VerificationError("CHANGELOG", "Не найден скрипт scripts/generate-changelog.py")

    with tempfile.TemporaryDirectory(prefix="release-tag-wt-") as temp_root:
        wt_path = Path(temp_root) / "tree"
        add_proc = run_git(repo, "worktree", "add", "--detach", str(wt_path), merge_sha, check=False)
        if add_proc.returncode != 0:
            raise VerificationError("CHANGELOG", "Не удалось создать временный worktree для коммита тега")
        try:
            config_path = wt_path / "cliff.toml"
            changelog_path = wt_path / "CHANGELOG.md"
            if not config_path.is_file():
                raise VerificationError("CHANGELOG", "В коммите тега отсутствует cliff.toml")
            if not changelog_path.is_file():
                raise VerificationError("CHANGELOG", "В коммите тега отсутствует CHANGELOG.md")

            common_args = [
                sys.executable,
                str(changelog_script),
                "--repo",
                str(wt_path),
                "--config",
                str(config_path),
            ]
            if repo_url:
                common_args.extend(["--repo-url", repo_url])

            try:
                check_proc = subprocess.run(
                    [*common_args, "--check", "--output", str(changelog_path)],
                    env=clean_subprocess_env(),
                    text=True,
                    capture_output=True,
                    timeout=SUBPROCESS_TIMEOUT_SECONDS,
                )
            except subprocess.TimeoutExpired as exc:
                raise VerificationError("CHANGELOG", "Проверка CHANGELOG.md превысила таймаут") from exc
            if check_proc.returncode != 0:
                detail = check_proc.stderr.strip() or "расхождение с историей Git"
                raise VerificationError("CHANGELOG", f"CHANGELOG.md не актуален на коммите тега: {detail}")

            try:
                section_proc = subprocess.run(
                    [*common_args, "--section", tag],
                    env=clean_subprocess_env(),
                    text=True,
                    capture_output=True,
                    timeout=SUBPROCESS_TIMEOUT_SECONDS,
                )
            except subprocess.TimeoutExpired as exc:
                raise VerificationError("CHANGELOG", "Извлечение раздела CHANGELOG.md превысило таймаут") from exc
            if section_proc.returncode != 0:
                detail = section_proc.stderr.strip() or f"не удалось извлечь раздел {tag}"
                raise VerificationError("CHANGELOG", f"Не удалось извлечь раздел версии из CHANGELOG.md: {detail}")
            section = section_proc.stdout
            if not section.strip():
                raise VerificationError("CHANGELOG", f"Раздел версии {tag} в CHANGELOG.md пуст")
            return section
        finally:
            run_git(repo, "worktree", "remove", "--force", str(wt_path), check=False)
            run_git(repo, "worktree", "prune", check=False)


class SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Сбрасывает заголовок Authorization при перенаправлении на другой origin."""

    def redirect_request(
        self,
        req: urllib.request.Request,
        fp: Any,
        code: int,
        msg: str,
        headers: Any,
        newurl: str,
    ) -> urllib.request.Request | None:
        new_parsed = urllib.parse.urlparse(newurl)
        if new_parsed.scheme.lower() not in ("http", "https") or not new_parsed.netloc:
            raise VerificationError("HTTP", "Запрещённое перенаправление на некорректный URL")
        if new_parsed.username is not None or new_parsed.password is not None:
            raise VerificationError("HTTP", "Запрещённое перенаправление на URL с учётными данными")
        redirected = super().redirect_request(req, fp, code, msg, headers, newurl)
        if redirected is None:
            return None
        old_parsed = urllib.parse.urlparse(req.full_url)
        if (old_parsed.scheme.lower(), old_parsed.netloc.lower()) != (
            new_parsed.scheme.lower(),
            new_parsed.netloc.lower(),
        ):
            for key in list(redirected.headers.keys()):
                if key.lower() == "authorization":
                    del redirected.headers[key]
            for key in list(redirected.unredirected_hdrs.keys()):
                if key.lower() == "authorization":
                    del redirected.unredirected_hdrs[key]
        return redirected


def http_get(
    url: str,
    headers: dict[str, str],
    *,
    stage: str,
    secrets: list[str],
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
) -> tuple[int, dict[str, str], bytes]:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        raise VerificationError(stage, "Некорректный URL запроса")
    if parsed.username is not None or parsed.password is not None:
        raise VerificationError(stage, "URL запроса не должен содержать учётные данные")

    req = urllib.request.Request(url, headers=headers, method="GET")
    opener = urllib.request.build_opener(SafeRedirectHandler())
    try:
        with opener.open(req, timeout=timeout) as resp:
            status = resp.getcode()
            resp_headers = {k.lower(): v for k, v in resp.headers.items()}
            body = resp.read(MAX_HTTP_BODY_BYTES + 1)
            if len(body) > MAX_HTTP_BODY_BYTES:
                raise VerificationError(stage, "Превышен допустимый размер HTTP-ответа")
            return status, resp_headers, body
    except urllib.error.HTTPError as exc:
        resp_headers = {k.lower(): v for k, v in exc.headers.items()} if exc.headers else {}
        code = exc.code
        exc.close()
        return code, resp_headers, b""
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        safe_reason = sanitize_text(str(exc), secrets)
        raise VerificationError(stage, f"Сетевая ошибка при обращении к сервису: {safe_reason}") from exc


def parse_bearer_challenge(header_value: str) -> tuple[str, dict[str, str]]:
    stripped = header_value.strip()
    if not stripped.lower().startswith("bearer "):
        raise VerificationError("образ GHCR", "Сервер вернул неподдерживаемую схему аутентификации")
    tail = stripped[7:]
    pos = 0
    length = len(tail)
    params: dict[str, str] = {}
    while pos < length:
        while pos < length and tail[pos] in " \t":
            pos += 1
        if pos >= length:
            break
        match = WWW_AUTH_PARAM_AT_RE.match(tail, pos)
        if match is None:
            # Граница следующей схемы аутентификации RFC 7235 (например, ", Basic realm=...").
            break
        key = match.group(1).lower()
        value = match.group(3) if match.group(3) is not None else match.group(4)
        params[key] = value
        pos = match.end()
        while pos < length and tail[pos] in " \t":
            pos += 1
        if pos < length and tail[pos] == ",":
            pos += 1
            continue
        break
    realm = params.pop("realm", "")
    if not realm:
        raise VerificationError("образ GHCR", "В заголовке WWW-Authenticate отсутствует параметр realm")
    validate_base_url(realm, "образ GHCR", "realm токена")
    return realm, params


def exchange_registry_token(
    www_auth: str,
    auth_token: str | None,
    secrets: list[str],
    *,
    ghcr_scheme: str = "https",
) -> str:
    realm, params = parse_bearer_challenge(www_auth)
    realm_scheme = urllib.parse.urlparse(realm).scheme.lower()
    if ghcr_scheme.lower() == "https" and realm_scheme != "https":
        raise VerificationError(
            "образ GHCR",
            "Запрещён переход с https на http при обмене токена GHCR",
        )
    query_items = [(k, v) for k, v in params.items() if k in ("service", "scope") and v]
    token_url = realm
    if query_items:
        separator = "&" if "?" in realm else "?"
        token_url = f"{realm}{separator}{urllib.parse.urlencode(query_items)}"

    headers: dict[str, str] = {"Accept": "application/json"}
    if auth_token:
        encoded = base64.b64encode(f"x-access-token:{auth_token}".encode("utf-8")).decode("ascii")
        headers["Authorization"] = f"Basic {encoded}"

    status, _, body = http_get(token_url, headers, stage="образ GHCR", secrets=secrets)
    if status != 200:
        raise VerificationError("образ GHCR", f"Не удалось получить токен реестра GHCR (HTTP {status})")
    try:
        payload = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise VerificationError("образ GHCR", "Некорректный JSON-ответ при получении токена GHCR") from exc
    if not isinstance(payload, dict):
        raise VerificationError("образ GHCR", "Некорректный формат ответа токена GHCR")
    token = payload.get("token") or payload.get("access_token")
    if not isinstance(token, str) or not token.strip():
        raise VerificationError("образ GHCR", "Реестр GHCR вернул пустой токен")
    return token.strip()


def fetch_and_verify_ghcr_index(
    ghcr_url: str,
    image: str,
    sha_tag: str,
    auth_token: str | None,
    secrets: list[str],
) -> RegistryImageInfo:
    if sha_tag == "dev" or not re.fullmatch(r"sha-[0-9a-f]{7}", sha_tag):
        raise VerificationError("образ GHCR", "Запрещён запрос образа по тегу, отличному от sha-<7>")

    normalized_image, image_repo = normalize_image_and_repo(image)
    base_url = validate_base_url(ghcr_url, "образ GHCR", "GHCR")
    ghcr_scheme = urllib.parse.urlparse(base_url).scheme.lower()
    manifest_url = f"{base_url}/v2/{image_repo}/manifests/{sha_tag}"
    headers = {"Accept": OCI_INDEX_ACCEPT}

    status, resp_headers, body = http_get(manifest_url, headers, stage="образ GHCR", secrets=secrets)
    if status == 401:
        www_auth = resp_headers.get("www-authenticate", "")
        if not www_auth:
            raise VerificationError("образ GHCR", "GHCR вернул HTTP 401 без заголовка WWW-Authenticate")
        registry_token = exchange_registry_token(
            www_auth,
            auth_token,
            secrets,
            ghcr_scheme=ghcr_scheme,
        )
        secrets.append(registry_token)
        headers = {"Accept": OCI_INDEX_ACCEPT, "Authorization": f"Bearer {registry_token}"}
        status, resp_headers, body = http_get(manifest_url, headers, stage="образ GHCR", secrets=secrets)

    if status != 200:
        raise VerificationError(
            "образ GHCR",
            f"Не удалось получить OCI-индекс для {sha_tag} из GHCR (HTTP {status})",
        )

    computed_digest = f"sha256:{hashlib.sha256(body).hexdigest()}"
    header_digest = resp_headers.get("docker-content-digest")
    if header_digest is not None:
        normalized_header = header_digest.strip()
        if normalized_header != computed_digest:
            raise VerificationError(
                "образ GHCR",
                "Заголовок Docker-Content-Digest не совпадает с SHA-256 тела индекса",
            )

    try:
        index_data = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise VerificationError("образ GHCR", "Некорректный JSON OCI-индекса") from exc
    if not isinstance(index_data, dict):
        raise VerificationError("образ GHCR", "OCI-индекс должен быть JSON-объектом")

    manifests = index_data.get("manifests")
    if not isinstance(manifests, list) or not manifests:
        raise VerificationError("образ GHCR", "В OCI-индексе отсутствует непустой список manifests")

    platform_digests: dict[str, str] = {}
    for entry in manifests:
        if not isinstance(entry, dict):
            continue
        annotations = entry.get("annotations") or {}
        if isinstance(annotations, dict) and annotations.get("vnd.docker.reference.type") == "attestation-manifest":
            continue
        platform = entry.get("platform")
        if not isinstance(platform, dict):
            continue
        os_name = platform.get("os")
        arch = platform.get("architecture")
        if not isinstance(os_name, str) or not isinstance(arch, str):
            continue
        if os_name == "unknown" or arch == "unknown":
            continue
        entry_digest = entry.get("digest")
        if not isinstance(entry_digest, str) or not DIGEST_RE.fullmatch(entry_digest):
            raise VerificationError(
                "образ GHCR",
                f"Некорректный digest у платформы {os_name}/{arch} в OCI-индексе",
            )
        plat_key = f"{os_name}/{arch}"
        if plat_key in platform_digests and platform_digests[plat_key] != entry_digest:
            raise VerificationError(
                "образ GHCR",
                f"В OCI-индексе {sha_tag} найдены конфликтующие digest для платформы {plat_key}",
            )
        platform_digests[plat_key] = entry_digest

    missing_platforms = [p for p in REQUIRED_PLATFORMS if p not in platform_digests]
    if missing_platforms:
        raise VerificationError(
            "образ GHCR",
            f"В OCI-индексе {sha_tag} отсутствуют обязательные платформы: {', '.join(missing_platforms)}",
        )

    return RegistryImageInfo(
        image=normalized_image,
        sha_tag=sha_tag,
        digest=computed_digest,
        platforms=sorted(platform_digests),
    )


def match_required_job(job_name: str, required: str) -> bool:
    if required in ("check", "publish"):
        return job_name == required
    return job_name == required or job_name.startswith(f"{required} (") or job_name.startswith(f"{required} ")


def extract_ci_digests(
    log_text: str,
    image: str,
    sha_tag: str | None = None,
) -> list[str]:
    normalized_image, image_repo = normalize_image_and_repo(image)
    escaped_image = re.escape(normalized_image)

    # 1. Явные ссылки с именем образа приоритетнее любых общих маркеров.
    explicit_patterns = (
        re.compile(rf"Индекс\s+{escaped_image}@(sha256:[0-9a-f]{{64}})", re.IGNORECASE),
        re.compile(rf"{escaped_image}@(sha256:[0-9a-f]{{64}})", re.IGNORECASE),
    )
    for pattern in explicit_patterns:
        matches = [m.lower() for m in pattern.findall(log_text)]
        if matches:
            return matches

    # 2. Реальный формат docker pull из ci.yml строго внутри блока sha_tag.
    if sha_tag:
        pull_start_re = re.compile(
            rf"(?:^|\s){re.escape(sha_tag)}:\s+Pulling from {re.escape(image_repo)}(?:\s|$)",
            re.IGNORECASE,
        )
        other_pull_re = re.compile(r"(?:^|\s)[^\s:]+:\s+Pulling from\s+", re.IGNORECASE)
        status_target_re = re.compile(
            rf"(?:^|\s)Status:.*\bfor\s+{escaped_image}:{re.escape(sha_tag)}(?:\s|$)",
            re.IGNORECASE,
        )
        status_any_re = re.compile(r"(?:^|\s)Status:", re.IGNORECASE)
        digest_line_re = re.compile(r"(?:^|\s)Digest:\s+(sha256:[0-9a-f]{64})(?:\s|$)", re.IGNORECASE)

        in_block = False
        block_digests: list[str] = []
        collected: list[str] = []
        for line in log_text.splitlines():
            if pull_start_re.search(line):
                in_block = True
                block_digests = []
                continue
            if not in_block:
                continue
            if status_target_re.search(line):
                collected.extend(block_digests)
                in_block = False
                block_digests = []
                continue
            if status_any_re.search(line) or other_pull_re.search(line):
                in_block = False
                block_digests = []
                continue
            digest_match = digest_line_re.search(line)
            if digest_match:
                block_digests.append(digest_match.group(1).lower())
        if collected:
            return collected

    # 3. Резервный общий маркер digest=...
    fallback_re = re.compile(r"\bdigest=(sha256:[0-9a-f]{64})", re.IGNORECASE)
    return [m.lower() for m in fallback_re.findall(log_text)]


def verify_ci_publication(
    github_api_url: str,
    github_repo: str,
    parent2_sha: str,
    workflow_path: str,
    image: str,
    expected_digest: str,
    auth_token: str | None,
    secrets: list[str],
    *,
    sha_tag: str | None = None,
) -> int:
    validated_repo = validate_github_repo(github_repo)
    base_url = validate_base_url(github_api_url, "CI", "GitHub API")
    headers = {
        "Accept": "application/vnd.github+json",
        "User-Agent": "modem-sms-forwarder-release-check",
        "X-GitHub-Api-Version": "2022-11-28",
    }
    if auth_token:
        headers["Authorization"] = f"Bearer {auth_token}"

    runs_query = urllib.parse.urlencode(
        {"head_sha": parent2_sha, "event": "push", "per_page": "100"}
    )
    runs_url = f"{base_url}/repos/{validated_repo}/actions/runs?{runs_query}"
    status, _, body = http_get(runs_url, headers, stage="CI", secrets=secrets)
    if status != 200:
        raise VerificationError("CI", f"Не удалось получить список прогонов CI из GitHub API (HTTP {status})")

    try:
        runs_data = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise VerificationError("CI", "Некорректный JSON-ответ списка прогонов CI") from exc
    runs = runs_data.get("workflow_runs") if isinstance(runs_data, dict) else None
    if not isinstance(runs, list):
        raise VerificationError("CI", "В ответе GitHub API отсутствует список workflow_runs")

    candidates = [
        run
        for run in runs
        if isinstance(run, dict)
        and run.get("head_sha") == parent2_sha
        and run.get("head_branch") == "dev"
        and run.get("event") == "push"
        and run.get("status") == "completed"
        and run.get("conclusion") == "success"
        and run.get("path") == workflow_path
        and isinstance(run.get("id"), int)
    ]
    if not candidates:
        raise VerificationError(
            "CI",
            f"Не найден успешный push-прогон CI для ветки dev и ревизии {parent2_sha[:7]}",
        )

    candidates.sort(key=lambda r: (int(r["id"]), int(r.get("run_attempt") or 1)), reverse=True)
    required_jobs = ("check", "linux/amd64", "linux/arm64", "publish")
    last_error = "Не найдено подтверждение публикации образа в CI"

    for run in candidates:
        run_id = int(run["id"])
        jobs_url = f"{base_url}/repos/{validated_repo}/actions/runs/{run_id}/jobs?per_page=100"
        status, _, jobs_body = http_get(jobs_url, headers, stage="CI", secrets=secrets)
        if status != 200:
            last_error = f"Не удалось получить задания прогона CI {run_id} (HTTP {status})"
            continue
        try:
            jobs_data = json.loads(jobs_body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            last_error = f"Некорректный JSON списка заданий прогона CI {run_id}"
            continue
        jobs = jobs_data.get("jobs") if isinstance(jobs_data, dict) else None
        if not isinstance(jobs, list):
            last_error = f"В ответе GitHub API для прогона CI {run_id} отсутствует список jobs"
            continue

        matched_jobs: dict[str, list[dict[str, Any]]] = {req_name: [] for req_name in required_jobs}
        for req_name in required_jobs:
            for job in jobs:
                if not isinstance(job, dict):
                    continue
                name = job.get("name")
                if isinstance(name, str) and match_required_job(name, req_name):
                    matched_jobs[req_name].append(job)

        missing = [name for name in required_jobs if not matched_jobs[name]]
        if missing:
            last_error = f"В прогоне CI {run_id} отсутствуют задания: {', '.join(missing)}"
            continue

        failed = [
            name
            for name in required_jobs
            if any(
                job.get("status") != "completed" or job.get("conclusion") != "success"
                for job in matched_jobs[name]
            )
        ]
        if failed:
            last_error = f"В прогоне CI {run_id} не завершены успешно задания: {', '.join(failed)}"
            continue

        publish_jobs = matched_jobs["publish"]
        publish_ids = [job.get("id") for job in publish_jobs]
        if any(not isinstance(job_id, int) for job_id in publish_ids):
            last_error = f"В прогоне CI {run_id} отсутствует идентификатор задания publish"
            continue

        all_ci_digests: list[str] = []
        fetch_logs_error: str | None = None
        for job_id in publish_ids:
            logs_url = f"{base_url}/repos/{validated_repo}/actions/jobs/{job_id}/logs"
            status, _, logs_body = http_get(logs_url, headers, stage="CI", secrets=secrets)
            if status != 200:
                fetch_logs_error = f"Не удалось получить логи задания publish прогона CI {run_id} (HTTP {status})"
                break
            log_text = logs_body.decode("utf-8", errors="replace")
            job_digests = extract_ci_digests(log_text, image, sha_tag=sha_tag)
            if not job_digests:
                fetch_logs_error = f"В логах задания publish прогона CI {run_id} не найден digest опубликованного индекса"
                break
            all_ci_digests.extend(job_digests)

        if fetch_logs_error is not None:
            last_error = fetch_logs_error
            continue

        unique_digests = set(all_ci_digests)
        if unique_digests != {expected_digest}:
            last_error = (
                f"Подтверждённый CI digest в прогоне {run_id} не совпадает с digest индекса в GHCR"
            )
            continue

        return run_id

    raise VerificationError("CI", last_error)


def md_inline(value: object) -> str:
    text = str(value).replace("\r", " ").replace("\n", " ").replace("`", "'")
    return text.strip()


def write_text_file(path: Path, content: str, *, append: bool = False) -> None:
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        mode = "a" if append else "w"
        with path.open(mode, encoding="utf-8") as handle:
            handle.write(content)
    except OSError as exc:
        raise VerificationError("вывод", f"Не удалось записать файл вывода {path.name}") from exc


def write_github_output(path: Path, values: dict[str, str]) -> None:
    lines: list[str] = []
    for key, value in values.items():
        if "\n" in value or "\r" in value:
            raise VerificationError("вывод", f"Значение выходного параметра {key} содержит перевод строки")
        if not re.fullmatch(r"[a-z0-9_]+", key):
            raise VerificationError("вывод", f"Некорректное имя выходного параметра: {key}")
        lines.append(f"{key}={value}\n")
    write_text_file(path, "".join(lines), append=True)


def format_success_summary(result: dict[str, Any]) -> str:
    platforms = ", ".join(result["platforms"])
    return (
        f"### Проверка релизного тега `{md_inline(result['tag'])}`\n\n"
        f"- Версия: `{md_inline(result['version'])}`\n"
        f"- Тег: `{md_inline(result['tag'])}`\n"
        f"- Коммит слияния: `{md_inline(result['merge_sha'])}`\n"
        f"- Первый родитель (main): `{md_inline(result['parent1_sha'])}`\n"
        f"- Второй родитель (dev): `{md_inline(result['parent2_sha'])}`\n"
        f"- Тег проверенного образа: `{md_inline(result['sha_tag'])}`\n"
        f"- Образ: `{md_inline(result['image'])}`\n"
        f"- Digest индекса: `{md_inline(result['digest'])}`\n"
        f"- Платформы: `{md_inline(platforms)}`\n"
        f"- Прогон CI: `{md_inline(result['ci_run_id'])}`\n"
    )


def format_failure_summary(tag: str, stage: str, message: str) -> str:
    return (
        f"### Отказ проверки релизного тега `{md_inline(tag)}`\n\n"
        f"- Этап: `{md_inline(stage)}`\n"
        f"- Причина: {md_inline(message)}\n"
    )


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Read-only проверка релизного тега и выбор проверенного индекса GHCR"
    )
    parser.add_argument("--tag", required=True, help="Релизный тег в точном формате vX.Y.Z")
    parser.add_argument("--repo", type=Path, default=Path("."), help="Путь к Git-репозиторию")
    parser.add_argument("--main-ref", default="refs/heads/main", help="Ссылка на ветку main")
    parser.add_argument("--repo-url", default=None, help="HTTPS URL репозитория для generate-changelog.py")
    parser.add_argument(
        "--github-repo",
        default="fUS1ONd/modem-sms-forwarder",
        help="Имя репозитория GitHub в формате owner/repo",
    )
    parser.add_argument(
        "--image",
        default="ghcr.io/fus1ond/modem-sms-forwarder",
        help="Имя образа GHCR без тега",
    )
    parser.add_argument("--ghcr-url", default="https://ghcr.io", help="Базовый URL реестра GHCR")
    parser.add_argument("--github-api-url", default="https://api.github.com", help="Базовый URL GitHub API")
    parser.add_argument(
        "--workflow-path",
        default=".github/workflows/ci.yml",
        help="Путь к workflow CI в репозитории",
    )
    parser.add_argument("--json-output", type=Path, default=None, help="Путь для сохранения JSON-отчёта")
    parser.add_argument("--section-output", type=Path, default=None, help="Путь для сохранения раздела CHANGELOG")
    parser.add_argument("--github-output", type=Path, default=None, help="Путь к файлу GITHUB_OUTPUT")
    parser.add_argument("--summary-output", type=Path, default=None, help="Путь к файлу GITHUB_STEP_SUMMARY")
    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    repo = args.repo.resolve()
    gh_output_path = args.github_output or (
        Path(os.environ["GITHUB_OUTPUT"]) if os.environ.get("GITHUB_OUTPUT") else None
    )
    summary_output_path = args.summary_output or (
        Path(os.environ["GITHUB_STEP_SUMMARY"]) if os.environ.get("GITHUB_STEP_SUMMARY") else None
    )

    auth_token = get_auth_token()
    secrets: list[str] = [auth_token] if auth_token else []

    try:
        git_info = check_git_topology(repo, args.tag, args.main_ref)
        check_cargo_version(repo, git_info.merge_sha, git_info.version)
        changelog_section = check_and_extract_changelog(repo, git_info.merge_sha, git_info.tag, args.repo_url)
        image_info = fetch_and_verify_ghcr_index(
            args.ghcr_url,
            args.image,
            git_info.sha_tag,
            auth_token,
            secrets,
        )
        ci_run_id = verify_ci_publication(
            args.github_api_url,
            args.github_repo,
            git_info.parent2_sha,
            args.workflow_path,
            image_info.image,
            image_info.digest,
            auth_token,
            secrets,
            sha_tag=git_info.sha_tag,
        )

        result: dict[str, Any] = {
            "tag": git_info.tag,
            "version": git_info.version,
            "merge_sha": git_info.merge_sha,
            "parent1_sha": git_info.parent1_sha,
            "parent2_sha": git_info.parent2_sha,
            "sha_tag": git_info.sha_tag,
            "image": image_info.image,
            "digest": image_info.digest,
            "platforms": image_info.platforms,
            "ci_run_id": ci_run_id,
            "changelog_section": changelog_section,
        }

        if args.section_output is not None:
            write_text_file(args.section_output, changelog_section)

        json_text = json.dumps(result, ensure_ascii=False, indent=2) + "\n"
        if args.json_output is not None:
            write_text_file(args.json_output, json_text)
        else:
            sys.stdout.write(json_text)
            sys.stdout.flush()

        if gh_output_path is not None:
            write_github_output(
                gh_output_path,
                {
                    "version": git_info.version,
                    "tag": git_info.tag,
                    "merge_sha": git_info.merge_sha,
                    "parent1_sha": git_info.parent1_sha,
                    "parent2_sha": git_info.parent2_sha,
                    "sha_tag": git_info.sha_tag,
                    "image": image_info.image,
                    "digest": image_info.digest,
                    "platforms": ",".join(image_info.platforms),
                },
            )

        if summary_output_path is not None:
            write_text_file(summary_output_path, format_success_summary(result), append=True)

        return 0
    except VerificationError as exc:
        safe_msg = sanitize_text(exc.safe_message, secrets)
        if summary_output_path is not None:
            try:
                write_text_file(
                    summary_output_path,
                    format_failure_summary(args.tag, exc.stage, safe_msg),
                    append=True,
                )
            except VerificationError:
                pass
        print(f"Ошибка [{exc.stage}]: {safe_msg}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
