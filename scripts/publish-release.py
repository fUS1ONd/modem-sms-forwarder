#!/usr/bin/env python3
"""Продвигает проверенный индекс GHCR и публикует GitHub Release по тегу версии."""

from __future__ import annotations

import argparse
import base64
import fcntl
import hashlib
import http.client
import json
import os
import re
import stat
import sys
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any

SEMVER_TAG_RE = re.compile(r"^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
DIGEST_RE = re.compile(r"^sha256:[0-9a-f]{64}$")
SHA_40_RE = re.compile(r"^[0-9a-f]{40}$")
GITHUB_REPO_RE = re.compile(r"^([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)$")
REGISTRY_HOST_RE = re.compile(r"^([a-z0-9.-]+)(?::([0-9]{1,5}))?$")
REPO_SEGMENT_RE = re.compile(r"^[a-z0-9](?:[a-z0-9._-]*[a-z0-9])?$")
WWW_AUTH_PARAM_AT_RE = re.compile(r'([a-zA-Z0-9_-]+)=("([^"]*)"|([^\s,]+))')
SHA256SUMS_LINE_RE = re.compile(r"^([0-9a-f]{64})  ([^\s/\\]+)$")

PROJECT_NAME = "modem-sms-forwarder"
TARGET_ARCHES = ("amd64", "arm64")
ARCHIVE_FORMATS = ("tar.gz", "zip")
REQUIRED_PLATFORMS = ("linux/amd64", "linux/arm64")

OCI_INDEX_ACCEPT = (
    "application/vnd.oci.image.index.v1+json, "
    "application/vnd.docker.distribution.manifest.list.v2+json"
)
PLATFORM_MANIFEST_ACCEPT = (
    "application/vnd.oci.image.manifest.v1+json, "
    "application/vnd.docker.distribution.manifest.v2+json"
)
MULTI_ARCH_MEDIA_TYPES = frozenset(
    {
        "application/vnd.oci.image.index.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
    }
)
OCI_INDEX_MEDIA_TYPE = "application/vnd.oci.image.index.v1+json"

DEFAULT_IMAGE = "ghcr.io/fus1ond/modem-sms-forwarder"
DEFAULT_GITHUB_REPO = "fUS1ONd/modem-sms-forwarder"
DEFAULT_GHCR_URL = "https://ghcr.io"
DEFAULT_GITHUB_API_URL = "https://api.github.com"

STAGE_ARGS = "аргументы"
STAGE_KIT = "комплект архивов"
STAGE_GHCR = "образ GHCR"
STAGE_RELEASE = "GitHub Release"
STAGE_LOCK = "блокировка"
STAGE_OUTPUT = "вывод"

DEFAULT_TIMEOUT_SECONDS = 30
UPLOAD_TIMEOUT_SECONDS = 300
MAX_HTTP_BODY_BYTES = 16 * 1024 * 1024
MAX_ASSET_BYTES = 256 * 1024 * 1024


class PublishError(RuntimeError):
    """Ошибка публикации выпуска с безопасным текстом."""

    def __init__(self, stage: str, message: str) -> None:
        super().__init__(message)
        self.stage = stage
        self.safe_message = message


@dataclass(frozen=True)
class LocalFile:
    name: str
    path: Path
    size: int
    sha256: str


@dataclass(frozen=True)
class LocalKit:
    files: dict[str, LocalFile]
    release_notes: str


@dataclass(frozen=True)
class RegistryResult:
    image: str
    digest: str
    platforms: list[str]
    tag_created: bool


@dataclass(frozen=True)
class ReleaseResult:
    release_id: int
    html_url: str
    idempotent: bool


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


def md_inline(value: object) -> str:
    text = str(value).replace("\r", " ").replace("\n", " ").replace("`", "'")
    return text.strip()


def normalize_text(text: str) -> str:
    return text.replace("\r\n", "\n").replace("\r", "\n").strip()


def validate_tag(raw_tag: str) -> str:
    if not isinstance(raw_tag, str) or not SEMVER_TAG_RE.fullmatch(raw_tag):
        raise PublishError(STAGE_ARGS, f"Некорректный формат тега: ожидается vX.Y.Z, получено {raw_tag!r}")
    return raw_tag


def validate_sha(value: str, label: str) -> str:
    if not isinstance(value, str) or not SHA_40_RE.fullmatch(value):
        raise PublishError(STAGE_ARGS, f"Некорректное значение {label}: ожидается 40 строчных hex-символов SHA")
    return value


def validate_digest(raw_digest: str) -> str:
    value = raw_digest.strip() if isinstance(raw_digest, str) else ""
    if not DIGEST_RE.fullmatch(value):
        raise PublishError(STAGE_ARGS, "Некорректный digest: ожидается sha256:<64 строчных hex-символа>")
    return value


def validate_base_url(raw_url: str, label: str) -> str:
    parsed = urllib.parse.urlparse(raw_url)
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        raise PublishError(STAGE_ARGS, f"Некорректный URL для {label}")
    if parsed.username is not None or parsed.password is not None:
        raise PublishError(STAGE_ARGS, f"URL для {label} не должен содержать учётные данные")
    return raw_url.rstrip("/")


def validate_github_repo(github_repo: str) -> str:
    cleaned = github_repo.strip() if isinstance(github_repo, str) else ""
    match = GITHUB_REPO_RE.fullmatch(cleaned)
    if not match:
        raise PublishError(STAGE_ARGS, "Некорректный формат --github-repo: ожидается owner/repo")
    owner, repo = match.group(1), match.group(2)
    if owner in (".", "..") or repo in (".", ".."):
        raise PublishError(STAGE_ARGS, "Некорректные сегменты в --github-repo")
    return cleaned


def normalize_image_and_repo(image: str) -> tuple[str, str]:
    cleaned = image.strip() if isinstance(image, str) else ""
    if (
        not cleaned
        or "@" in cleaned
        or "://" in cleaned
        or "`" in cleaned
        or any(ch.isspace() or ord(ch) < 32 or ord(ch) == 127 for ch in cleaned)
    ):
        raise PublishError(STAGE_ARGS, "Некорректный формат имени образа")
    parts = cleaned.split("/", 1)
    if len(parts) != 2:
        raise PublishError(STAGE_ARGS, "Имя образа должно содержать путь репозитория")
    first, rest = parts
    if ":" in rest:
        raise PublishError(STAGE_ARGS, "Имя образа не должно содержать тег")

    if "." in first or ":" in first or first.lower() == "localhost":
        host_lower = first.lower()
        host_match = REGISTRY_HOST_RE.fullmatch(host_lower)
        if not host_match:
            raise PublishError(STAGE_ARGS, "Некорректный хост реестра в имени образа")
        hostname, port_str = host_match.group(1), host_match.group(2)
        if ".." in hostname or hostname.startswith((".", "-")) or hostname.endswith((".", "-")):
            raise PublishError(STAGE_ARGS, "Некорректный хост реестра в имени образа")
        if port_str is not None:
            port_num = int(port_str)
            if not (1 <= port_num <= 65535):
                raise PublishError(STAGE_ARGS, "Некорректный порт реестра в имени образа")
        repo_path = rest.lower()
        normalized_image = f"{host_lower}/{repo_path}"
    else:
        repo_path = cleaned.lower()
        normalized_image = repo_path

    segments = repo_path.split("/")
    if len(segments) < 2:
        raise PublishError(STAGE_ARGS, "Имя образа должно содержать путь репозитория")
    for seg in segments:
        if seg in ("", ".", "..") or not REPO_SEGMENT_RE.fullmatch(seg):
            raise PublishError(STAGE_ARGS, "Некорректный путь репозитория в имени образа")
    return normalized_image, repo_path


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_digest(data: bytes) -> str:
    return f"sha256:{sha256_hex(data)}"


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def expected_archive_names(tag: str) -> list[str]:
    return sorted(
        f"{PROJECT_NAME}-{tag}-linux-{arch}.{fmt}"
        for arch in TARGET_ARCHES
        for fmt in ARCHIVE_FORMATS
    )


def validate_regular_nonempty(path: Path, label: str) -> os.stat_result:
    try:
        st = os.lstat(path)
    except FileNotFoundError as exc:
        raise PublishError(STAGE_KIT, f"Файл {label} не найден") from exc
    except OSError as exc:
        raise PublishError(STAGE_KIT, f"Не удалось проверить файл {label}: {exc.strerror or 'ошибка'}") from exc
    if stat.S_ISLNK(st.st_mode):
        raise PublishError(STAGE_KIT, f"Файл {label} не должен быть символической ссылкой")
    if not stat.S_ISREG(st.st_mode):
        raise PublishError(STAGE_KIT, f"Файл {label} должен быть обычным файлом")
    if st.st_size == 0:
        raise PublishError(STAGE_KIT, f"Файл {label} пуст")
    return st


def validate_local_kit(archives_dir: Path, release_notes_file: Path, tag: str) -> LocalKit:
    archive_names = expected_archive_names(tag)
    expected_names = {*archive_names, "SHA256SUMS"}

    try:
        dir_stat = os.lstat(archives_dir)
    except FileNotFoundError as exc:
        raise PublishError(STAGE_KIT, f"Каталог комплекта не найден: {archives_dir.name}") from exc
    except OSError as exc:
        raise PublishError(STAGE_KIT, f"Не удалось проверить каталог комплекта: {exc.strerror or 'ошибка'}") from exc
    if stat.S_ISLNK(dir_stat.st_mode):
        raise PublishError(STAGE_KIT, "Каталог комплекта не должен быть символической ссылкой")
    if not stat.S_ISDIR(dir_stat.st_mode):
        raise PublishError(STAGE_KIT, "Путь комплекта не является каталогом")

    try:
        actual_names = {entry.name for entry in archives_dir.iterdir()}
    except OSError as exc:
        raise PublishError(STAGE_KIT, f"Не удалось прочитать каталог комплекта: {exc.strerror or 'ошибка'}") from exc
    if actual_names != expected_names:
        missing = sorted(expected_names - actual_names)
        extra = sorted(actual_names - expected_names)
        parts: list[str] = []
        if missing:
            parts.append(f"отсутствуют: {', '.join(missing)}")
        if extra:
            parts.append(f"лишние: {', '.join(extra)}")
        raise PublishError(STAGE_KIT, f"Неверный состав каталога комплекта ({'; '.join(parts)})")

    files: dict[str, LocalFile] = {}
    for name in sorted(expected_names):
        path = archives_dir / name
        st = validate_regular_nonempty(path, name)
        files[name] = LocalFile(
            name=name,
            path=path,
            size=st.st_size,
            sha256=sha256_file(path),
        )

    sums_path = archives_dir / "SHA256SUMS"
    try:
        sums_text = sums_path.read_bytes().decode("utf-8")
    except (UnicodeDecodeError, OSError) as exc:
        raise PublishError(STAGE_KIT, f"Не удалось прочитать SHA256SUMS как UTF-8: {exc}") from exc
    if "\r" in sums_text:
        raise PublishError(STAGE_KIT, "SHA256SUMS содержит недопустимые переводы строк CRLF (ожидается LF)")
    lines = sums_text.splitlines()
    if len(lines) != 4:
        raise PublishError(STAGE_KIT, f"SHA256SUMS должен содержать ровно 4 записи, найдено {len(lines)}")

    checksums: dict[str, str] = {}
    for line in lines:
        match = SHA256SUMS_LINE_RE.fullmatch(line)
        if not match:
            raise PublishError(STAGE_KIT, "Некорректный формат строки в SHA256SUMS: ожидается '<64 hex>  <filename>'")
        digest, name = match.group(1), match.group(2)
        if name in checksums:
            raise PublishError(STAGE_KIT, f"Дублирующаяся запись в SHA256SUMS: {name}")
        checksums[name] = digest
    if set(checksums.keys()) != set(archive_names):
        raise PublishError(STAGE_KIT, "Состав SHA256SUMS не совпадает с ожидаемыми четырьмя архивами")
    for name in archive_names:
        actual = files[name].sha256
        if actual != checksums[name]:
            raise PublishError(
                STAGE_KIT,
                f"Несовпадение контрольной суммы для {name}: ожидалось {checksums[name]}, получено {actual}",
            )

    validate_regular_nonempty(release_notes_file, "с разделом CHANGELOG")
    try:
        release_notes = release_notes_file.read_text(encoding="utf-8")
    except (UnicodeDecodeError, OSError) as exc:
        raise PublishError(STAGE_KIT, f"Не удалось прочитать файл с разделом CHANGELOG как UTF-8: {exc}") from exc
    if not release_notes.strip():
        raise PublishError(STAGE_KIT, "Файл с разделом CHANGELOG пуст")

    return LocalKit(files=files, release_notes=release_notes)


class SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Сбрасывает Authorization при смене origin и запрещает переход https -> http."""

    def __init__(self, stage: str) -> None:
        super().__init__()
        self._stage = stage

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
            raise PublishError(self._stage, "Запрещённое перенаправление на некорректный URL")
        if new_parsed.username is not None or new_parsed.password is not None:
            raise PublishError(self._stage, "Запрещённое перенаправление на URL с учётными данными")
        old_parsed = urllib.parse.urlparse(req.full_url)
        if old_parsed.scheme.lower() == "https" and new_parsed.scheme.lower() == "http":
            raise PublishError(self._stage, "Запрещён переход с https на http при перенаправлении")
        redirected = super().redirect_request(req, fp, code, msg, headers, newurl)
        if redirected is None:
            return None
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


def http_request(
    method: str,
    url: str,
    headers: dict[str, str],
    data: bytes | None,
    *,
    stage: str,
    secrets: list[str],
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
    max_body: int = MAX_HTTP_BODY_BYTES,
) -> tuple[int, dict[str, str], bytes]:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        raise PublishError(stage, "Некорректный URL запроса")
    if parsed.username is not None or parsed.password is not None:
        raise PublishError(stage, "URL запроса не должен содержать учётные данные")

    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    opener = urllib.request.build_opener(SafeRedirectHandler(stage))
    try:
        with opener.open(req, timeout=timeout) as resp:
            status = resp.getcode()
            resp_headers = {k.lower(): v for k, v in resp.headers.items()}
            body = resp.read(max_body + 1)
            if len(body) > max_body:
                raise PublishError(stage, "Превышен допустимый размер HTTP-ответа")
            return status, resp_headers, body
    except urllib.error.HTTPError as exc:
        try:
            resp_headers = {k.lower(): v for k, v in exc.headers.items()} if exc.headers else {}
            code = exc.code
            try:
                body = exc.read(min(max_body, 1024 * 1024) + 1)
            except (OSError, http.client.HTTPException):
                body = b""
            return code, resp_headers, body
        finally:
            exc.close()
    except (urllib.error.URLError, TimeoutError, OSError, http.client.HTTPException) as exc:
        safe_reason = sanitize_text(str(exc), secrets)
        raise PublishError(stage, f"Сетевая ошибка при обращении к сервису: {safe_reason}") from exc


def parse_bearer_challenge(header_value: str, stage: str) -> tuple[str, dict[str, str]]:
    stripped = header_value.strip()
    if not stripped.lower().startswith("bearer "):
        raise PublishError(stage, "Сервер вернул неподдерживаемую схему аутентификации")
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
        raise PublishError(stage, "В заголовке WWW-Authenticate отсутствует параметр realm")
    validate_base_url(realm, "realm токена")
    return realm, params


def exchange_registry_token(
    www_auth: str,
    auth_token: str | None,
    secrets: list[str],
    *,
    stage: str,
    ghcr_scheme: str,
) -> str:
    realm, params = parse_bearer_challenge(www_auth, stage)
    realm_scheme = urllib.parse.urlparse(realm).scheme.lower()
    if ghcr_scheme.lower() == "https" and realm_scheme != "https":
        raise PublishError(stage, "Запрещён переход с https на http при обмене токена GHCR")
    query_items = [(k, v) for k, v in params.items() if k in ("service", "scope") and v]
    token_url = realm
    if query_items:
        separator = "&" if "?" in realm else "?"
        token_url = f"{realm}{separator}{urllib.parse.urlencode(query_items)}"

    headers: dict[str, str] = {"Accept": "application/json"}
    if auth_token:
        encoded = base64.b64encode(f"x-access-token:{auth_token}".encode("utf-8")).decode("ascii")
        headers["Authorization"] = f"Basic {encoded}"

    status, _, body = http_request(
        "GET", token_url, headers, None, stage=stage, secrets=secrets
    )
    if status != 200:
        raise PublishError(stage, f"Не удалось получить токен реестра GHCR (HTTP {status})")
    try:
        payload = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise PublishError(stage, "Некорректный JSON-ответ при получении токена GHCR") from exc
    if not isinstance(payload, dict):
        raise PublishError(stage, "Некорректный формат ответа токена GHCR")
    token = payload.get("token") or payload.get("access_token")
    if not isinstance(token, str) or not token.strip():
        raise PublishError(stage, "Реестр GHCR вернул пустой токен")
    return token.strip()


class RegistryClient:
    def __init__(self, ghcr_url: str, image: str, repo_path: str, auth_token: str | None, secrets: list[str]) -> None:
        self.base_url = validate_base_url(ghcr_url, "GHCR")
        self.scheme = urllib.parse.urlparse(self.base_url).scheme.lower()
        self.image = image
        self.repo_path = repo_path
        self.auth_token = auth_token
        self.secrets = secrets
        self.token: str | None = None

    def request(
        self,
        method: str,
        path: str,
        headers: dict[str, str],
        data: bytes | None = None,
        *,
        timeout: int = DEFAULT_TIMEOUT_SECONDS,
    ) -> tuple[int, dict[str, str], bytes]:
        url = f"{self.base_url}{path}"
        request_headers = dict(headers)
        if self.token:
            request_headers["Authorization"] = f"Bearer {self.token}"
        status, resp_headers, body = http_request(
            method,
            url,
            request_headers,
            data,
            stage=STAGE_GHCR,
            secrets=self.secrets,
            timeout=timeout,
        )
        if status == 401:
            www_auth = resp_headers.get("www-authenticate", "")
            if not www_auth:
                raise PublishError(STAGE_GHCR, "GHCR вернул HTTP 401 без заголовка WWW-Authenticate")
            token = exchange_registry_token(
                www_auth,
                self.auth_token,
                self.secrets,
                stage=STAGE_GHCR,
                ghcr_scheme=self.scheme,
            )
            self.secrets.append(token)
            self.token = token
            request_headers["Authorization"] = f"Bearer {token}"
            status, resp_headers, body = http_request(
                method,
                url,
                request_headers,
                data,
                stage=STAGE_GHCR,
                secrets=self.secrets,
                timeout=timeout,
            )
        if status == 401:
            raise PublishError(STAGE_GHCR, "Не удалось авторизоваться в GHCR (HTTP 401)")
        return status, resp_headers, body


def parse_index_manifest(
    raw_bytes: bytes,
    expected_digest: str,
    label: str,
) -> tuple[dict[str, Any], dict[str, str]]:
    computed = sha256_digest(raw_bytes)
    if computed != expected_digest:
        raise PublishError(
            STAGE_GHCR,
            f"Digest индекса ({label}) не совпадает с ожидаемым: ожидался {expected_digest}, получен {computed}",
        )
    try:
        payload = json.loads(raw_bytes.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise PublishError(STAGE_GHCR, f"Некорректный JSON OCI-индекса ({label})") from exc
    if not isinstance(payload, dict):
        raise PublishError(STAGE_GHCR, f"OCI-индекс ({label}) должен быть JSON-объектом")

    media_type = payload.get("mediaType")
    if media_type is not None and media_type not in MULTI_ARCH_MEDIA_TYPES:
        raise PublishError(
            STAGE_GHCR,
            f"Ожидался multi-arch индекс ({label}), получен mediaType={media_type!r}",
        )

    manifests = payload.get("manifests")
    if not isinstance(manifests, list) or not manifests:
        raise PublishError(STAGE_GHCR, f"В OCI-индексе ({label}) отсутствует непустой список manifests")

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
            raise PublishError(
                STAGE_GHCR,
                f"Некорректный digest у платформы {os_name}/{arch} в OCI-индексе ({label})",
            )
        plat_key = f"{os_name}/{arch}"
        if plat_key in platform_digests and platform_digests[plat_key] != entry_digest:
            raise PublishError(
                STAGE_GHCR,
                f"В OCI-индексе ({label}) найдены конфликтующие digest для платформы {plat_key}",
            )
        platform_digests[plat_key] = entry_digest

    missing = [p for p in REQUIRED_PLATFORMS if p not in platform_digests]
    if missing:
        raise PublishError(
            STAGE_GHCR,
            f"В OCI-индексе ({label}) отсутствуют обязательные платформы: {', '.join(missing)}",
        )
    return payload, platform_digests


def resolve_put_content_type(resp_headers: dict[str, str], payload: dict[str, Any], label: str) -> str:
    header_ct = resp_headers.get("content-type", "").split(";", 1)[0].strip().lower()
    media_type = payload.get("mediaType")
    if isinstance(media_type, str):
        media_type = media_type.strip()
    if header_ct in MULTI_ARCH_MEDIA_TYPES:
        return header_ct
    if isinstance(media_type, str) and media_type in MULTI_ARCH_MEDIA_TYPES:
        return media_type
    if not header_ct and media_type is None:
        return OCI_INDEX_MEDIA_TYPE
    raise PublishError(STAGE_GHCR, f"Не удалось определить Content-Type индекса ({label})")


def check_digest_header(resp_headers: dict[str, str], expected_digest: str, label: str) -> None:
    header_digest = resp_headers.get("docker-content-digest")
    if header_digest is not None and header_digest.strip() != expected_digest:
        raise PublishError(
            STAGE_GHCR,
            f"Заголовок Docker-Content-Digest ({label}) не совпадает с SHA-256 тела индекса",
        )


def verify_platform_manifests(
    client: RegistryClient,
    repo_path: str,
    platforms: dict[str, str],
) -> None:
    for platform in REQUIRED_PLATFORMS:
        platform_digest = platforms[platform]
        status, resp_headers, platform_raw = client.request(
            "GET",
            f"/v2/{repo_path}/manifests/{platform_digest}",
            {"Accept": PLATFORM_MANIFEST_ACCEPT},
        )
        if status != 200:
            raise PublishError(
                STAGE_GHCR,
                f"Манифест платформы {platform} ({platform_digest}) недоступен в GHCR (HTTP {status})",
            )
        platform_actual = sha256_digest(platform_raw)
        if platform_actual != platform_digest:
            raise PublishError(
                STAGE_GHCR,
                f"Digest манифеста платформы {platform} не совпадает с ожидаемым: "
                f"ожидался {platform_digest}, получен {platform_actual}",
            )
        check_digest_header(resp_headers, platform_actual, f"платформы {platform}")


def promote_registry_index(
    ghcr_url: str,
    image: str,
    repo_path: str,
    tag: str,
    digest: str,
    auth_token: str | None,
    secrets: list[str],
) -> RegistryResult:
    client = RegistryClient(ghcr_url, image, repo_path, auth_token, secrets)
    digest_path = f"/v2/{repo_path}/manifests/{digest}"
    status, resp_headers, raw_index = client.request("GET", digest_path, {"Accept": OCI_INDEX_ACCEPT})
    if status != 200:
        raise PublishError(
            STAGE_GHCR,
            f"Не удалось получить OCI-индекс {digest} из GHCR (HTTP {status})",
        )
    computed = sha256_digest(raw_index)
    if computed != digest:
        raise PublishError(
            STAGE_GHCR,
            f"Digest полученного индекса GHCR не совпадает с ожидаемым: ожидался {digest}, получен {computed}",
        )
    check_digest_header(resp_headers, computed, f"digest {digest}")
    payload, platforms = parse_index_manifest(raw_index, digest, f"по digest {digest}")
    put_content_type = resolve_put_content_type(resp_headers, payload, f"по digest {digest}")
    verify_platform_manifests(client, repo_path, platforms)

    tag_path = f"/v2/{repo_path}/manifests/{urllib.parse.quote(tag, safe='')}"
    status, resp_headers, existing_raw = client.request("GET", tag_path, {"Accept": OCI_INDEX_ACCEPT})
    tag_created = False
    if status == 200:
        existing_digest = sha256_digest(existing_raw)
        check_digest_header(resp_headers, existing_digest, f"тега {tag}")
        if existing_digest != digest:
            raise PublishError(
                STAGE_GHCR,
                f"Конфликт: тег {tag} в GHCR уже указывает на другой digest ({existing_digest}); перезапись запрещена",
            )
    elif status == 404:
        status, resp_headers, _ = client.request(
            "PUT",
            tag_path,
            {"Content-Type": put_content_type, "Accept": OCI_INDEX_ACCEPT},
            data=raw_index,
        )
        if status not in (200, 201):
            raise PublishError(
                STAGE_GHCR,
                f"Не удалось опубликовать тег {tag} в GHCR (HTTP {status})",
            )
        tag_created = True
    else:
        raise PublishError(
            STAGE_GHCR,
            f"Не удалось проверить существование тега {tag} в GHCR (HTTP {status})",
        )

    status, resp_headers, verified_raw = client.request("GET", tag_path, {"Accept": OCI_INDEX_ACCEPT})
    if status != 200:
        raise PublishError(
            STAGE_GHCR,
            f"Не удалось получить индекс по тегу {tag} из GHCR после публикации (HTTP {status})",
        )
    verified_digest = sha256_digest(verified_raw)
    check_digest_header(resp_headers, verified_digest, f"тега {tag}")
    if verified_digest != digest:
        raise PublishError(
            STAGE_GHCR,
            f"Digest индекса по тегу {tag} не совпадает с ожидаемым: ожидался {digest}, получен {verified_digest}",
        )
    _, verified_platforms = parse_index_manifest(verified_raw, digest, f"тега {tag}")
    verify_platform_manifests(client, repo_path, verified_platforms)

    return RegistryResult(
        image=client.image,
        digest=digest,
        platforms=sorted(verified_platforms),
        tag_created=tag_created,
    )


class GitHubClient:
    def __init__(
        self,
        api_url: str,
        github_repo: str,
        auth_token: str | None,
        secrets: list[str],
        tag: str,
        merge_sha: str,
    ) -> None:
        self.base_url = validate_base_url(api_url, "GitHub API")
        self.repo = github_repo
        self.auth_token = auth_token
        self.secrets = secrets
        self.tag = tag
        self.merge_sha = merge_sha

    def api_headers(self, accept: str = "application/vnd.github+json") -> dict[str, str]:
        headers = {
            "Accept": accept,
            "User-Agent": "modem-sms-forwarder-release-publish",
            "X-GitHub-Api-Version": "2022-11-28",
        }
        if self.auth_token:
            headers["Authorization"] = f"Bearer {self.auth_token}"
        return headers

    def json_headers(self) -> dict[str, str]:
        headers = self.api_headers()
        headers["Content-Type"] = "application/json"
        return headers

    def request(
        self,
        method: str,
        url_or_path: str,
        *,
        data: bytes | None = None,
        headers: dict[str, str] | None = None,
        timeout: int = DEFAULT_TIMEOUT_SECONDS,
        max_body: int = MAX_HTTP_BODY_BYTES,
    ) -> tuple[int, dict[str, str], bytes]:
        if url_or_path.startswith(("http://", "https://")):
            url = url_or_path
        else:
            url = f"{self.base_url}{url_or_path}"
        request_headers = headers if headers is not None else self.api_headers()
        return http_request(
            method,
            url,
            request_headers,
            data,
            stage=STAGE_RELEASE,
            secrets=self.secrets,
            timeout=timeout,
            max_body=max_body,
        )


def parse_json_object(body: bytes, label: str) -> dict[str, Any]:
    try:
        payload = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise PublishError(STAGE_RELEASE, f"Некорректный JSON-ответ {label}") from exc
    if not isinstance(payload, dict):
        raise PublishError(STAGE_RELEASE, f"Ответ {label} должен быть JSON-объектом")
    return payload


def release_id_of(rel: dict[str, Any]) -> int:
    rel_id = rel.get("id")
    if not isinstance(rel_id, int) or isinstance(rel_id, bool) or rel_id <= 0:
        raise PublishError(STAGE_RELEASE, "В ответе GitHub API отсутствует корректный идентификатор релиза")
    return rel_id


def classify_release(rel: dict[str, Any]) -> tuple[str, dict[str, Any]]:
    draft = rel.get("draft")
    if not isinstance(draft, bool):
        raise PublishError(STAGE_RELEASE, "В ответе GitHub API отсутствует корректное поле draft")
    return ("draft" if draft else "published", rel)


def fetch_release_by_tag(client: GitHubClient) -> dict[str, Any] | None:
    path = f"/repos/{client.repo}/releases/tags/{urllib.parse.quote(client.tag, safe='')}"
    status, _, body = client.request("GET", path)
    if status == 200:
        return parse_json_object(body, "релиза по тегу")
    if status == 404:
        return None
    raise PublishError(
        STAGE_RELEASE,
        f"Не удалось получить релиз по тегу {client.tag} из GitHub API (HTTP {status})",
    )


def parse_next_link(link_header: str) -> str | None:
    for part in link_header.split(","):
        match = re.match(r"\s*<([^>]+)>\s*;(.*)$", part)
        if not match:
            continue
        url = match.group(1).strip()
        for param in match.group(2).split(";"):
            param = param.strip()
            if "=" not in param:
                continue
            key, value = param.split("=", 1)
            if key.strip().lower() != "rel":
                continue
            rel_value = value.strip().strip('"').strip("'").lower()
            if rel_value == "next":
                return url
    return None


def validate_github_origin_url(client: GitHubClient, url: str, label: str) -> str:
    base_parsed = urllib.parse.urlparse(client.base_url)
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme.lower() not in ("http", "https") or not parsed.netloc:
        raise PublishError(STAGE_RELEASE, f"Некорректный URL {label}")
    if parsed.username is not None or parsed.password is not None:
        raise PublishError(STAGE_RELEASE, f"URL {label} не должен содержать учётные данные")
    base_scheme = base_parsed.scheme.lower()
    if base_scheme == "https" and parsed.scheme.lower() != "https":
        raise PublishError(STAGE_RELEASE, f"Запрещён переход с https на http для {label}")
    if (parsed.scheme.lower(), parsed.netloc.lower()) != (base_scheme, base_parsed.netloc.lower()):
        raise PublishError(STAGE_RELEASE, f"{label} должен указывать на тот же origin, что и GitHub API")
    return url


def list_releases(client: GitHubClient) -> list[dict[str, Any]]:
    url = f"{client.base_url}/repos/{client.repo}/releases?per_page=100"
    releases: list[dict[str, Any]] = []
    seen_urls: set[str] = set()
    for _ in range(100):
        if url in seen_urls:
            raise PublishError(STAGE_RELEASE, "Обнаружен цикл в пагинации списка релизов GitHub API")
        seen_urls.add(url)
        status, headers, body = client.request("GET", url)
        if status != 200:
            raise PublishError(
                STAGE_RELEASE,
                f"Не удалось получить список релизов GitHub API (HTTP {status})",
            )
        try:
            payload = json.loads(body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise PublishError(STAGE_RELEASE, "Некорректный JSON-ответ списка релизов GitHub API") from exc
        if not isinstance(payload, list):
            raise PublishError(STAGE_RELEASE, "Ответ списка релизов GitHub API должен быть JSON-массивом")
        releases.extend(item for item in payload if isinstance(item, dict))
        next_link = parse_next_link(headers.get("link", ""))
        if not next_link:
            return releases
        url = validate_github_origin_url(client, next_link, "URL следующей страницы релизов")
    raise PublishError(STAGE_RELEASE, "Превышено допустимое число страниц списка релизов GitHub API")


def resolve_release_state(
    client: GitHubClient,
) -> tuple[str, dict[str, Any]] | None:
    rel = fetch_release_by_tag(client)
    if rel is not None:
        return classify_release(rel)
    matching = [item for item in list_releases(client) if item.get("tag_name") == client.tag]
    published = [item for item in matching if item.get("draft") is False]
    drafts = [item for item in matching if item.get("draft") is True]
    if published:
        published.sort(key=_release_sort_key)
        return "published", published[0]
    if drafts:
        drafts.sort(key=_release_sort_key)
        return "draft", drafts[0]
    return None


def _release_sort_key(rel: dict[str, Any]) -> int:
    rel_id = rel.get("id")
    return rel_id if isinstance(rel_id, int) and not isinstance(rel_id, bool) else 2**62


def format_release_body(tag: str, image: str, digest: str, release_notes: str) -> str:
    notes = normalize_text(release_notes)
    return (
        "## Образ контейнера\n\n"
        f"- GHCR по тегу: `{image}:{tag}`\n"
        f"- GHCR по digest: `{image}@{digest}`\n"
        "- Платформы: `linux/amd64`, `linux/arm64`\n\n"
        "## Совместимость\n\n"
        "Образ и бинарники собраны на `debian:bookworm-slim` и требуют Linux с `glibc 2.36+` "
        "(Debian 12 или новее).\n"
        "Поддерживаемые архитектуры: `x86_64` (`amd64`) и `aarch64` (`arm64`).\n"
        "Проверка архивов: `sha256sum -c SHA256SUMS`.\n\n"
        "## Изменения версии\n\n"
        f"{notes}\n"
    )


def asset_download_url(asset: dict[str, Any]) -> str | None:
    for key in ("url", "browser_download_url"):
        value = asset.get(key)
        if isinstance(value, str) and value.strip():
            return value.strip()
    return None


def download_asset(client: GitHubClient, asset: dict[str, Any]) -> bytes | None:
    url = asset_download_url(asset)
    if url is None:
        return None
    base_parsed = urllib.parse.urlparse(client.base_url)
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme.lower() not in ("http", "https") or not parsed.netloc:
        raise PublishError(STAGE_RELEASE, "Некорректный URL ассета GitHub Release")
    if parsed.username is not None or parsed.password is not None:
        raise PublishError(STAGE_RELEASE, "URL ассета GitHub Release не должен содержать учётные данные")
    if base_parsed.scheme.lower() == "https" and parsed.scheme.lower() != "https":
        raise PublishError(STAGE_RELEASE, "Запрещён переход с https на http при скачивании ассета")
    name = asset.get("name") if isinstance(asset.get("name"), str) else "без имени"
    headers = client.api_headers("application/octet-stream")
    if (parsed.scheme.lower(), parsed.netloc.lower()) != (
        base_parsed.scheme.lower(),
        base_parsed.netloc.lower(),
    ):
        for key in list(headers.keys()):
            if key.lower() == "authorization":
                del headers[key]
    status, _, body = client.request(
        "GET",
        url,
        headers=headers,
        timeout=UPLOAD_TIMEOUT_SECONDS,
        max_body=MAX_ASSET_BYTES,
    )
    if status == 404:
        return None
    if status != 200:
        raise PublishError(
            STAGE_RELEASE,
            f"Не удалось скачать ассет {name} из GitHub Release (HTTP {status})",
        )
    return body


def verify_release_assets(
    client: GitHubClient,
    rel: dict[str, Any],
    kit: LocalKit,
    *,
    published: bool,
) -> None:
    label = "опубликованном GitHub Release" if published else "черновике GitHub Release"
    prefix = "Конфликт: " if published else ""
    assets = rel.get("assets")
    if not isinstance(assets, list):
        raise PublishError(STAGE_RELEASE, f"{prefix}в ответе GitHub API отсутствует список ассетов {label}")
    if len(assets) != len(kit.files):
        raise PublishError(
            STAGE_RELEASE,
            f"{prefix}в {label} должно быть ровно {len(kit.files)} ассетов, найдено {len(assets)}",
        )
    by_name: dict[str, dict[str, Any]] = {}
    for asset in assets:
        if not isinstance(asset, dict):
            raise PublishError(STAGE_RELEASE, f"{prefix}некорректное описание ассета в {label}")
        name = asset.get("name")
        if not isinstance(name, str) or name not in kit.files:
            raise PublishError(
                STAGE_RELEASE,
                f"{prefix}в {label} найден посторонний ассет: {name}",
            )
        if name in by_name:
            raise PublishError(
                STAGE_RELEASE,
                f"{prefix}в {label} найден дублирующийся ассет: {name}",
            )
        by_name[name] = asset
    missing = sorted(set(kit.files) - set(by_name))
    if missing:
        raise PublishError(
            STAGE_RELEASE,
            f"{prefix}в {label} отсутствуют ассеты: {', '.join(missing)}",
        )
    for name in sorted(kit.files):
        local = kit.files[name]
        asset = by_name[name]
        if asset.get("state") != "uploaded":
            raise PublishError(
                STAGE_RELEASE,
                f"{prefix}ассет {name} в {label} не завершён (state={asset.get('state')!r})",
            )
        size = asset.get("size")
        if not isinstance(size, int) or isinstance(size, bool) or size != local.size:
            raise PublishError(
                STAGE_RELEASE,
                f"{prefix}размер ассета {name} в {label} не совпадает с локальным файлом",
            )
        url = asset_download_url(asset)
        if url is None:
            raise PublishError(
                STAGE_RELEASE,
                f"{prefix}у ассета {name} в {label} отсутствует URL для скачивания",
            )
        data = download_asset(client, asset)
        if data is None:
            raise PublishError(
                STAGE_RELEASE,
                f"{prefix}ассет {name} в {label} недоступен для скачивания",
            )
        if sha256_hex(data) != local.sha256:
            raise PublishError(
                STAGE_RELEASE,
                f"{prefix}содержимое ассета {name} в {label} не совпадает с локальным файлом",
            )


def create_draft_release(
    client: GitHubClient,
    body: str,
) -> dict[str, Any] | None:
    payload = {
        "tag_name": client.tag,
        "target_commitish": client.merge_sha,
        "name": client.tag,
        "body": body,
        "draft": True,
        "prerelease": False,
    }
    status, _, resp_body = client.request(
        "POST",
        f"/repos/{client.repo}/releases",
        data=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
        headers=client.json_headers(),
    )
    if status in (409, 422):
        return None
    if status != 201:
        raise PublishError(
            STAGE_RELEASE,
            f"Не удалось создать черновик GitHub Release (HTTP {status})",
        )
    return parse_json_object(resp_body, "созданного черновика релиза")


def get_release_by_id(client: GitHubClient, release_id: int) -> dict[str, Any]:
    status, _, body = client.request("GET", f"/repos/{client.repo}/releases/{release_id}")
    if status != 200:
        raise PublishError(
            STAGE_RELEASE,
            f"Не удалось получить GitHub Release {release_id} (HTTP {status})",
        )
    return parse_json_object(body, "релиза GitHub по идентификатору")


def ensure_draft_fields(
    client: GitHubClient,
    draft: dict[str, Any],
    body: str,
) -> dict[str, Any]:
    release_id = release_id_of(draft)
    name_ok = draft.get("name") == client.tag
    body_value = draft.get("body")
    body_ok = isinstance(body_value, str) and normalize_text(body_value) == normalize_text(body)
    target_ok = draft.get("target_commitish") == client.merge_sha
    if name_ok and body_ok and target_ok:
        return draft
    payload = {
        "name": client.tag,
        "body": body,
        "target_commitish": client.merge_sha,
    }
    status, _, resp_body = client.request(
        "PATCH",
        f"/repos/{client.repo}/releases/{release_id}",
        data=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
        headers=client.json_headers(),
    )
    if status != 200:
        raise PublishError(
            STAGE_RELEASE,
            f"Не удалось обновить черновик GitHub Release {release_id} (HTTP {status})",
        )
    updated = parse_json_object(resp_body, "обновлённого черновика релиза")
    kind, _ = classify_release(updated)
    if kind != "draft":
        raise PublishError(STAGE_RELEASE, "GitHub Release неожиданно перестал быть черновиком")
    return updated


def delete_asset(client: GitHubClient, asset: dict[str, Any]) -> None:
    asset_id = asset.get("id")
    if not isinstance(asset_id, int) or isinstance(asset_id, bool) or asset_id <= 0:
        raise PublishError(STAGE_RELEASE, "В ответе GitHub API отсутствует идентификатор ассета")
    status, _, _ = client.request(
        "DELETE",
        f"/repos/{client.repo}/releases/assets/{asset_id}",
    )
    if status not in (200, 204):
        raise PublishError(
            STAGE_RELEASE,
            f"Не удалось удалить ассет {asset.get('name')} из черновика GitHub Release (HTTP {status})",
        )


def asset_matches_local(client: GitHubClient, asset: dict[str, Any], local: LocalFile) -> bool:
    if asset.get("state") != "uploaded":
        return False
    size = asset.get("size")
    if not isinstance(size, int) or isinstance(size, bool) or size != local.size:
        return False
    if asset_download_url(asset) is None:
        return False
    data = download_asset(client, asset)
    if data is None:
        return False
    return sha256_hex(data) == local.sha256


def build_upload_url(upload_url_template: str, filename: str) -> str:
    brace = upload_url_template.find("{")
    base = upload_url_template[:brace] if brace != -1 else upload_url_template
    separator = "&" if "?" in base else "?"
    return f"{base}{separator}name={urllib.parse.quote(filename, safe='')}"


def content_type_for_asset(name: str) -> str:
    if name.endswith(".tar.gz"):
        return "application/gzip"
    if name.endswith(".zip"):
        return "application/zip"
    if name == "SHA256SUMS":
        return "text/plain; charset=utf-8"
    return "application/octet-stream"


def upload_asset(
    client: GitHubClient,
    upload_url_template: str,
    local: LocalFile,
) -> None:
    target_url = build_upload_url(upload_url_template, local.name)
    api_parsed = urllib.parse.urlparse(client.base_url)
    upload_parsed = urllib.parse.urlparse(target_url)
    if upload_parsed.scheme.lower() not in ("http", "https") or not upload_parsed.netloc:
        raise PublishError(STAGE_RELEASE, "Некорректный URL загрузки ассета GitHub Release")
    if upload_parsed.username is not None or upload_parsed.password is not None:
        raise PublishError(STAGE_RELEASE, "URL загрузки ассета не должен содержать учётные данные")
    if api_parsed.scheme.lower() == "https" and upload_parsed.scheme.lower() != "https":
        raise PublishError(STAGE_RELEASE, "Запрещён переход с https на http при загрузке ассета")

    try:
        data = local.path.read_bytes()
    except OSError as exc:
        raise PublishError(
            STAGE_RELEASE,
            f"Не удалось прочитать локальный файл {local.name}: {exc.strerror or 'ошибка'}",
        ) from exc
    if len(data) != local.size or sha256_hex(data) != local.sha256:
        raise PublishError(
            STAGE_RELEASE,
            f"Локальный файл {local.name} изменился после проверки комплекта",
        )
    headers = client.api_headers()
    headers["Content-Type"] = content_type_for_asset(local.name)
    status, _, _ = client.request(
        "POST",
        target_url,
        data=data,
        headers=headers,
        timeout=UPLOAD_TIMEOUT_SECONDS,
    )
    if status not in (200, 201):
        raise PublishError(
            STAGE_RELEASE,
            f"Не удалось загрузить ассет {local.name} в GitHub Release (HTTP {status})",
        )


def sync_draft_assets(client: GitHubClient, draft: dict[str, Any], kit: LocalKit) -> None:
    assets = draft.get("assets")
    if not isinstance(assets, list):
        raise PublishError(STAGE_RELEASE, "В ответе GitHub API отсутствует список ассетов черновика")
    upload_url_template = draft.get("upload_url")
    if not isinstance(upload_url_template, str) or not upload_url_template.strip():
        raise PublishError(STAGE_RELEASE, "В ответе GitHub API отсутствует upload_url черновика")

    by_name: dict[str, list[dict[str, Any]]] = {name: [] for name in kit.files}
    for asset in assets:
        if not isinstance(asset, dict):
            raise PublishError(STAGE_RELEASE, "Некорректное описание ассета в черновике GitHub Release")
        name = asset.get("name")
        if not isinstance(name, str) or name not in kit.files:
            raise PublishError(
                STAGE_RELEASE,
                f"В черновике GitHub Release обнаружен посторонний ассет: {name}",
            )
        by_name[name].append(asset)

    for name in sorted(kit.files):
        local = kit.files[name]
        existing = by_name[name]
        if len(existing) == 1 and asset_matches_local(client, existing[0], local):
            continue
        for asset in existing:
            delete_asset(client, asset)
        upload_asset(client, upload_url_template, local)


def publish_draft_release(
    client: GitHubClient,
    release_id: int,
    body: str,
) -> dict[str, Any]:
    payload = {
        "draft": False,
        "tag_name": client.tag,
        "target_commitish": client.merge_sha,
        "name": client.tag,
        "body": body,
    }
    status, _, resp_body = client.request(
        "PATCH",
        f"/repos/{client.repo}/releases/{release_id}",
        data=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
        headers=client.json_headers(),
    )
    if status != 200:
        raise PublishError(
            STAGE_RELEASE,
            f"Не удалось опубликовать GitHub Release {release_id} (HTTP {status})",
        )
    published = parse_json_object(resp_body, "опубликованного релиза GitHub")
    if published.get("draft") is not False:
        raise PublishError(STAGE_RELEASE, "GitHub Release остался черновиком после публикации")
    return published


def release_html_url(client: GitHubClient, rel: dict[str, Any]) -> str:
    html_url = rel.get("html_url")
    if isinstance(html_url, str) and html_url.strip():
        cleaned = html_url.strip()
        parsed = urllib.parse.urlparse(cleaned)
        if (
            parsed.scheme.lower() not in ("http", "https")
            or not parsed.netloc
            or parsed.username is not None
            or parsed.password is not None
        ):
            raise PublishError(STAGE_RELEASE, "Некорректный URL GitHub Release в ответе API")
        return cleaned
    return f"https://github.com/{client.repo}/releases/tag/{client.tag}"


def _verify_published_release(
    client: GitHubClient,
    rel: dict[str, Any],
    body: str,
    kit: LocalKit,
    tag: str,
) -> ReleaseResult:
    actual_body = rel.get("body")
    if not isinstance(actual_body, str) or normalize_text(actual_body) != normalize_text(body):
        raise PublishError(
            STAGE_RELEASE,
            f"Конфликт: опубликованный GitHub Release для тега {tag} уже существует "
            "с другим описанием; перезапись запрещена",
        )
    verify_release_assets(client, rel, kit, published=True)
    return ReleaseResult(
        release_id=release_id_of(rel),
        html_url=release_html_url(client, rel),
        idempotent=True,
    )


def publish_github_release(
    api_url: str,
    github_repo: str,
    tag: str,
    merge_sha: str,
    image: str,
    digest: str,
    kit: LocalKit,
    auth_token: str | None,
    secrets: list[str],
) -> ReleaseResult:
    client = GitHubClient(api_url, github_repo, auth_token, secrets, tag, merge_sha)
    body = format_release_body(tag, image, digest, kit.release_notes)

    state = resolve_release_state(client)
    if state is not None and state[0] == "published":
        return _verify_published_release(client, state[1], body, kit, tag)

    draft: dict[str, Any] | None = state[1] if state is not None else None
    if draft is None:
        created = create_draft_release(client, body)
        if created is not None:
            draft = created
        else:
            for _ in range(3):
                state = resolve_release_state(client)
                if state is None:
                    continue
                if state[0] == "published":
                    return _verify_published_release(client, state[1], body, kit, tag)
                draft = state[1]
                break
            if draft is None:
                raise PublishError(
                    STAGE_RELEASE,
                    "GitHub API сообщил о конфликте при создании черновика, но существующий релиз не найден",
                )

    draft = ensure_draft_fields(client, draft, body)
    release_id = release_id_of(draft)
    if not isinstance(draft.get("assets"), list) or not isinstance(draft.get("upload_url"), str):
        draft = get_release_by_id(client, release_id)
    sync_draft_assets(client, draft, kit)

    reloaded = get_release_by_id(client, release_id)
    verify_release_assets(client, reloaded, kit, published=False)

    published = publish_draft_release(client, release_id, body)
    published_id = published.get("id")
    result_id = (
        published_id
        if isinstance(published_id, int) and not isinstance(published_id, bool)
        else release_id
    )
    return ReleaseResult(
        release_id=result_id,
        html_url=release_html_url(client, published),
        idempotent=False,
    )


def acquire_lock(path: Path) -> int:
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        flags = os.O_CREAT | os.O_RDWR | getattr(os, "O_NOFOLLOW", 0)
        fd = os.open(str(path), flags, 0o600)
    except OSError as exc:
        raise PublishError(
            STAGE_LOCK,
            f"Не удалось открыть файл блокировки {path.name}: {exc.strerror or 'ошибка'}",
        ) from exc
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
    except OSError as exc:
        os.close(fd)
        raise PublishError(
            STAGE_LOCK,
            f"Не удалось установить блокировку {path.name}: {exc.strerror or 'ошибка'}",
        ) from exc
    return fd


def release_lock(fd: int) -> None:
    try:
        fcntl.flock(fd, fcntl.LOCK_UN)
    finally:
        os.close(fd)


def write_text_file(path: Path, content: str, *, append: bool = False) -> None:
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        mode = "a" if append else "w"
        with path.open(mode, encoding="utf-8") as handle:
            handle.write(content)
    except OSError as exc:
        raise PublishError(STAGE_OUTPUT, f"Не удалось записать файл вывода {path.name}") from exc


def ghcr_package_url(github_repo: str, image: str) -> str:
    package = image.rsplit("/", 1)[-1]
    return f"https://github.com/{github_repo}/pkgs/container/{package}"


def format_success_summary(result: dict[str, Any]) -> str:
    platforms = ", ".join(result["platforms"])
    return (
        f"### Публикация выпуска `{md_inline(result['tag'])}`\n\n"
        f"- Версия: `{md_inline(result['version'])}`\n"
        f"- Тег: `{md_inline(result['tag'])}`\n"
        f"- Коммит слияния: `{md_inline(result['merge_sha'])}`\n"
        f"- Первый родитель (main): `{md_inline(result['parent1_sha'])}`\n"
        f"- Второй родитель (dev): `{md_inline(result['parent2_sha'])}`\n"
        f"- Digest индекса: `{md_inline(result['digest'])}`\n"
        f"- Платформы: `{md_inline(platforms)}`\n"
        f"- Комплект архивов: проверены 4 архива и `SHA256SUMS`\n"
        f"- Образ GHCR по тегу: `{md_inline(result['registry_tag_ref'])}`\n"
        f"- Образ GHCR по digest: `{md_inline(result['registry_digest_ref'])}`\n"
        f"- Пакет GHCR: {md_inline(result['ghcr_package_url'])}\n"
        f"- GitHub Release: {md_inline(result['release_url'])}\n"
    )


def format_failure_summary(tag: str, stage: str, message: str) -> str:
    return (
        f"### Отказ публикации выпуска `{md_inline(tag)}`\n\n"
        f"- Этап: `{md_inline(stage)}`\n"
        f"- Причина: {md_inline(message)}\n"
    )


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Продвигает проверенный индекс GHCR и публикует GitHub Release по тегу версии"
    )
    parser.add_argument("--tag", required=True, help="Релизный тег в точном формате vX.Y.Z")
    parser.add_argument("--merge-sha", required=True, help="Полный SHA merge-коммита тега")
    parser.add_argument("--parent1-sha", required=True, help="Полный SHA первого родителя")
    parser.add_argument("--parent2-sha", required=True, help="Полный SHA второго родителя")
    parser.add_argument("--image", default=DEFAULT_IMAGE, help="Имя образа GHCR без тега")
    parser.add_argument("--digest", required=True, help="Digest индекса образа sha256:<64 hex>")
    parser.add_argument("--archives-dir", required=True, type=Path, help="Каталог с 4 архивами и SHA256SUMS")
    parser.add_argument(
        "--release-notes-file",
        required=True,
        type=Path,
        help="Файл с разделом CHANGELOG версии",
    )
    parser.add_argument("--github-repo", default=DEFAULT_GITHUB_REPO, help="Репозиторий GitHub owner/repo")
    parser.add_argument("--ghcr-url", default=DEFAULT_GHCR_URL, help="Базовый URL реестра GHCR")
    parser.add_argument(
        "--github-api-url",
        default=DEFAULT_GITHUB_API_URL,
        help="Базовый URL GitHub API",
    )
    parser.add_argument("--summary-output", type=Path, default=None, help="Путь к файлу GITHUB_STEP_SUMMARY")
    parser.add_argument("--json-output", type=Path, default=None, help="Путь для сохранения JSON-отчёта")
    parser.add_argument("--lock-file", type=Path, default=None, help="Файл блокировки fcntl.flock")
    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    summary_output_path = args.summary_output or (
        Path(os.environ["GITHUB_STEP_SUMMARY"]) if os.environ.get("GITHUB_STEP_SUMMARY") else None
    )
    auth_token = get_auth_token()
    secrets: list[str] = [auth_token] if auth_token else []
    lock_fd: int | None = None

    try:
        if args.lock_file is not None:
            lock_fd = acquire_lock(args.lock_file)

        tag = validate_tag(args.tag)
        version = tag[1:]
        merge_sha = validate_sha(args.merge_sha, "--merge-sha")
        parent1_sha = validate_sha(args.parent1_sha, "--parent1-sha")
        parent2_sha = validate_sha(args.parent2_sha, "--parent2-sha")
        digest = validate_digest(args.digest)
        image, repo_path = normalize_image_and_repo(args.image)
        github_repo = validate_github_repo(args.github_repo)
        validate_base_url(args.ghcr_url, "GHCR")
        validate_base_url(args.github_api_url, "GitHub API")

        kit = validate_local_kit(args.archives_dir, args.release_notes_file, tag)
        registry = promote_registry_index(
            args.ghcr_url,
            image,
            repo_path,
            tag,
            digest,
            auth_token,
            secrets,
        )
        release = publish_github_release(
            args.github_api_url,
            github_repo,
            tag,
            merge_sha,
            registry.image,
            registry.digest,
            kit,
            auth_token,
            secrets,
        )

        archive_names = sorted(name for name in kit.files if name != "SHA256SUMS")
        result: dict[str, Any] = {
            "tag": tag,
            "version": version,
            "merge_sha": merge_sha,
            "parent1_sha": parent1_sha,
            "parent2_sha": parent2_sha,
            "image": registry.image,
            "digest": registry.digest,
            "platforms": registry.platforms,
            "archives": archive_names,
            "sha256sums_verified": True,
            "registry_tag_ref": f"{registry.image}:{tag}",
            "registry_digest_ref": f"{registry.image}@{registry.digest}",
            "registry_tag_created": registry.tag_created,
            "ghcr_package_url": ghcr_package_url(github_repo, registry.image),
            "release_id": release.release_id,
            "release_url": release.html_url,
            "release_idempotent": release.idempotent,
        }

        json_text = json.dumps(result, ensure_ascii=False, indent=2) + "\n"
        if args.json_output is not None:
            write_text_file(args.json_output, json_text, append=False)
        if summary_output_path is not None:
            write_text_file(summary_output_path, format_success_summary(result), append=True)

        print(
            f"Опубликован выпуск {tag}: {registry.image}@{registry.digest}, "
            f"GitHub Release {release.html_url}"
        )
        return 0
    except PublishError as exc:
        safe_msg = sanitize_text(exc.safe_message, secrets)
        if summary_output_path is not None:
            try:
                write_text_file(
                    summary_output_path,
                    format_failure_summary(sanitize_text(args.tag, secrets), exc.stage, safe_msg),
                    append=True,
                )
            except PublishError:
                pass
        print(f"Ошибка [{exc.stage}]: {safe_msg}", file=sys.stderr)
        return 1
    finally:
        if lock_fd is not None:
            release_lock(lock_fd)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
