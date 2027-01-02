#!/usr/bin/env python3
"""Интеграционные тесты публикации релиза в GHCR и GitHub Releases на локальных имитаторах."""

from __future__ import annotations

import hashlib
import http.server
import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, unquote, urlparse

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "publish-release.py"

MOD_SPEC = importlib.util.spec_from_file_location("publish_release", SCRIPT_PATH)
assert MOD_SPEC is not None and MOD_SPEC.loader is not None
MOD = importlib.util.module_from_spec(MOD_SPEC)
sys.modules[MOD_SPEC.name] = MOD
MOD_SPEC.loader.exec_module(MOD)

GITHUB_REPO = "example-org/modem-sms-forwarder"
IMAGE = "ghcr.io/example-org/modem-sms-forwarder"
IMAGE_REPO = "example-org/modem-sms-forwarder"
TAG = "v0.2.0"
VERSION = "0.2.0"
SECRET_TOKEN = "ghp_SyntheticSuperSecretTokenValue123456"
REGISTRY_TOKEN = "registry_SyntheticBearerToken987654"
MERGE_SHA = "1" * 40
PARENT1_SHA = "2" * 40
PARENT2_SHA = "3" * 40
RELEASE_NOTES = (
    "## v0.2.0 — 2027-01-02\n\n"
    "### Исправления\n\n"
    "- Исправить разбор входящего сообщения "
    "([#99](https://github.com/example-org/modem-sms-forwarder/pull/99)) "
    "([коммит](https://github.com/example-org/modem-sms-forwarder/commit/abcdef1))\n\n"
    "**Полный список изменений:** "
    "https://github.com/example-org/modem-sms-forwarder/compare/v0.1.0...v0.2.0\n"
)
MEDIA_TYPE_INDEX = "application/vnd.oci.image.index.v1+json"
MEDIA_TYPE_MANIFEST = "application/vnd.oci.image.manifest.v1+json"


def clean_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.pop("GH_TOKEN", None)
    env.pop("GITHUB_TOKEN", None)
    env.pop("GITHUB_STEP_SUMMARY", None)
    env["LANG"] = "C.UTF-8"
    env["LC_ALL"] = "C.UTF-8"
    env["TZ"] = "UTC"
    if extra:
        env.update(extra)
    return env


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_digest(data: bytes) -> str:
    return f"sha256:{sha256_hex(data)}"


def expected_archive_names(tag: str = TAG) -> list[str]:
    return sorted(
        f"modem-sms-forwarder-{tag}-linux-{arch}.{fmt}"
        for arch in ("amd64", "arm64")
        for fmt in ("tar.gz", "zip")
    )


def create_kit(base: Path, *, tag: str = TAG, notes: str = RELEASE_NOTES) -> dict[str, Any]:
    kit_dir = base / "kit"
    kit_dir.mkdir(parents=True, exist_ok=True)
    files: dict[str, dict[str, Any]] = {}
    for name in expected_archive_names(tag):
        payload = f"SYNTHETIC ARCHIVE {name}\n".encode("utf-8") * 8
        path = kit_dir / name
        path.write_bytes(payload)
        files[name] = {"path": path, "size": len(payload), "sha256": sha256_hex(payload)}
    sums_lines = [
        f"{files[name]['sha256']}  {name}\n"
        for name in expected_archive_names(tag)
    ]
    sums_path = kit_dir / "SHA256SUMS"
    sums_path.write_text("".join(sums_lines), encoding="utf-8")
    sums_payload = sums_path.read_bytes()
    files["SHA256SUMS"] = {
        "path": sums_path,
        "size": len(sums_payload),
        "sha256": sha256_hex(sums_payload),
    }
    notes_file = base / "release-notes.md"
    notes_file.write_text(notes, encoding="utf-8")
    return {"dir": kit_dir, "notes_file": notes_file, "files": files}


def make_platform_manifest(arch: str) -> bytes:
    payload = {
        "schemaVersion": 2,
        "mediaType": MEDIA_TYPE_MANIFEST,
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": "sha256:" + "0" * 64},
        "layers": [],
        "annotations": {"synthetic-arch": arch},
    }
    return json.dumps(payload, sort_keys=True).encode("utf-8")


def make_index_bytes(arches: tuple[str, ...], *, extra_annotation: str | None = None) -> tuple[bytes, dict[str, bytes]]:
    platform_manifests: dict[str, bytes] = {}
    manifests: list[dict[str, Any]] = []
    for arch in arches:
        manifest = make_platform_manifest(arch)
        digest = sha256_digest(manifest)
        platform_manifests[digest] = manifest
        manifests.append(
            {
                "mediaType": MEDIA_TYPE_MANIFEST,
                "digest": digest,
                "size": len(manifest),
                "platform": {"os": "linux", "architecture": arch},
            }
        )
    manifests.append(
        {
            "mediaType": MEDIA_TYPE_MANIFEST,
            "digest": "sha256:" + "f" * 64,
            "size": 123,
            "platform": {"os": "unknown", "architecture": "unknown"},
            "annotations": {"vnd.docker.reference.type": "attestation-manifest"},
        }
    )
    payload: dict[str, Any] = {
        "schemaVersion": 2,
        "mediaType": MEDIA_TYPE_INDEX,
        "manifests": manifests,
    }
    if extra_annotation:
        payload["annotations"] = {"synthetic": extra_annotation}
    raw = json.dumps(payload, sort_keys=True).encode("utf-8")
    return raw, platform_manifests


class MockServer:
    """Локальный HTTP-сервер, имитирующий GHCR и GitHub Releases API."""

    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.requests: list[tuple[str, str, dict[str, str]]] = []
        self.registry_puts: list[str] = []
        self.registry_token_requests = 0
        self.registry_last_token_auth: str | None = None
        self.require_registry_auth = True
        self.token_status = 200

        self.index_bytes, self.platform_manifests = make_index_bytes(("amd64", "arm64"))
        self.index_digest = sha256_digest(self.index_bytes)
        self.tag_manifests: dict[str, tuple[bytes, str, str]] = {}

        self.releases: dict[int, dict[str, Any]] = {}
        self.asset_data: dict[int, bytes] = {}
        self.next_release_id = 1000
        self.next_asset_id = 5000
        self.upload_attempts: dict[str, int] = {}
        self.upload_success: dict[str, int] = {}
        self.github_mutations: list[tuple[str, str]] = []
        self.patch_payloads: list[dict[str, Any]] = []
        self.post_release_attempts = 0
        self.fail_uploads: dict[str, int] = {}
        self.race_create_status: int | None = None
        self.race_once = True
        self.list_page_size: int | None = None
        self.require_github_token = True

        server_ref = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0"

            def log_message(self, format: str, *args: Any) -> None:
                return

            def _read_body(self) -> bytes:
                try:
                    length = int(self.headers.get("Content-Length") or 0)
                except ValueError:
                    length = 0
                return self.rfile.read(length) if length > 0 else b""

            def _send_bytes(
                self,
                status: int,
                data: bytes,
                content_type: str = "application/json",
                headers: dict[str, str] | None = None,
            ) -> None:
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(data)))
                for key, value in (headers or {}).items():
                    self.send_header(key, value)
                self.end_headers()
                if data:
                    self.wfile.write(data)

            def _send_json(
                self,
                status: int,
                payload: Any,
                headers: dict[str, str] | None = None,
            ) -> None:
                raw = json.dumps(payload, ensure_ascii=False).encode("utf-8")
                self._send_bytes(status, raw, "application/json", headers)

            def _github_authorized(self, headers_lower: dict[str, str]) -> bool:
                if not server_ref.require_github_token:
                    return True
                return headers_lower.get("authorization") == f"Bearer {SECRET_TOKEN}"

            def _send_github_unauthorized(self) -> None:
                self._send_json(401, {"message": "Requires authentication"})

            def _registry_unauthorized(self, scope: str) -> None:
                realm = f"{server_ref.base_url}/token"
                self._send_json(
                    401,
                    {"errors": [{"code": "UNAUTHORIZED"}]},
                    {
                        "WWW-Authenticate": (
                            f'Bearer realm="{realm}",service="ghcr.io",'
                            f'scope="repository:{IMAGE_REPO}:{scope}"'
                        )
                    },
                )

            def _handle_registry(self, method: str, parsed: Any, headers_lower: dict[str, str]) -> None:
                if not server_ref.require_registry_auth:
                    authorized = True
                else:
                    authorized = headers_lower.get("authorization") == f"Bearer {REGISTRY_TOKEN}"
                if not authorized:
                    self._registry_unauthorized("pull,push" if method == "PUT" else "pull")
                    return
                prefix = f"/v2/{IMAGE_REPO}/manifests/"
                if not parsed.path.startswith(prefix):
                    self._send_json(404, {"errors": [{"code": "NAME_UNKNOWN"}]})
                    return
                ref = unquote(parsed.path[len(prefix):])
                if method == "GET":
                    if ref == server_ref.index_digest:
                        self._send_bytes(
                            200,
                            server_ref.index_bytes,
                            MEDIA_TYPE_INDEX,
                            {"Docker-Content-Digest": server_ref.index_digest},
                        )
                        return
                    platform_manifest = server_ref.platform_manifests.get(ref)
                    if platform_manifest is not None:
                        self._send_bytes(
                            200,
                            platform_manifest,
                            MEDIA_TYPE_MANIFEST,
                            {"Docker-Content-Digest": ref},
                        )
                        return
                    stored = server_ref.tag_manifests.get(ref)
                    if stored is not None:
                        raw, digest, content_type = stored
                        self._send_bytes(200, raw, content_type, {"Docker-Content-Digest": digest})
                        return
                    self._send_json(404, {"errors": [{"code": "MANIFEST_UNKNOWN"}]})
                    return
                if method == "PUT":
                    raw = self._read_body()
                    digest = sha256_digest(raw)
                    content_type = headers_lower.get("content-type", MEDIA_TYPE_INDEX)
                    server_ref.tag_manifests[ref] = (raw, digest, content_type)
                    server_ref.registry_puts.append(ref)
                    self._send_json(
                        201,
                        {"digest": digest},
                        {"Docker-Content-Digest": digest, "Location": f"/v2/{IMAGE_REPO}/manifests/{ref}"},
                    )
                    return
                self._send_json(405, {"errors": [{"code": "UNSUPPORTED"}]})

            def _find_asset_locked(self, asset_id: int) -> tuple[dict[str, Any], dict[str, Any]] | None:
                for rel in server_ref.releases.values():
                    for asset in rel["assets"]:
                        if asset.get("id") == asset_id:
                            return rel, asset
                return None

            def _handle_github_get(self, parsed: Any, headers_lower: dict[str, str]) -> None:
                if not self._github_authorized(headers_lower):
                    self._send_github_unauthorized()
                    return
                path = parsed.path
                releases_prefix = f"/repos/{GITHUB_REPO}/releases"
                if path.startswith(releases_prefix + "/tags/"):
                    tag = unquote(path[len(releases_prefix + "/tags/"):])
                    for rel in server_ref.releases.values():
                        if rel["tag_name"] == tag and rel["draft"] is False:
                            self._send_json(200, rel)
                            return
                    self._send_json(404, {"message": "Not Found"})
                    return
                if path == releases_prefix:
                    qs = parse_qs(parsed.query)
                    try:
                        requested_per_page = int(qs.get("per_page", ["30"])[0])
                        page = int(qs.get("page", ["1"])[0])
                    except ValueError:
                        self._send_json(400, {"message": "Bad Request"})
                        return
                    if page < 1 or requested_per_page < 1:
                        self._send_json(400, {"message": "Bad Request"})
                        return
                    effective_size = min(requested_per_page, 100)
                    if server_ref.list_page_size is not None:
                        effective_size = min(effective_size, server_ref.list_page_size)
                    ordered = [
                        server_ref.releases[rid]
                        for rid in sorted(server_ref.releases)
                    ]
                    start = (page - 1) * effective_size
                    page_items = ordered[start:start + effective_size]
                    headers: dict[str, str] = {}
                    if start + effective_size < len(ordered):
                        next_url = (
                            f"{server_ref.base_url}{releases_prefix}"
                            f"?per_page={requested_per_page}&page={page + 1}"
                        )
                        headers["Link"] = f'<{next_url}>; rel="next"'
                    self._send_json(200, page_items, headers)
                    return
                if path.startswith(releases_prefix + "/assets/"):
                    rest = path[len(releases_prefix + "/assets/"):]
                    if not rest.isdigit():
                        self._send_json(404, {"message": "Not Found"})
                        return
                    asset_id = int(rest)
                    found = self._find_asset_locked(asset_id)
                    if found is None or asset_id not in server_ref.asset_data:
                        self._send_json(404, {"message": "Not Found"})
                        return
                    _, asset = found
                    if "application/octet-stream" in headers_lower.get("accept", ""):
                        self._send_bytes(200, server_ref.asset_data[asset_id], "application/octet-stream")
                    else:
                        self._send_json(200, asset)
                    return
                if path.startswith(releases_prefix + "/"):
                    rest = path[len(releases_prefix + "/"):]
                    if not rest.isdigit():
                        self._send_json(404, {"message": "Not Found"})
                        return
                    rel = server_ref.releases.get(int(rest))
                    if rel is None:
                        self._send_json(404, {"message": "Not Found"})
                        return
                    self._send_json(200, rel)
                    return
                self._send_json(404, {"message": "Not Found"})

            def _handle_github_get_asset_download(self, path: str) -> None:
                parts = path.split("/")
                if len(parts) < 4 or not parts[2].isdigit():
                    self._send_json(404, {"message": "Not Found"})
                    return
                asset_id = int(parts[2])
                data = server_ref.asset_data.get(asset_id)
                if data is None:
                    self._send_json(404, {"message": "Not Found"})
                    return
                self._send_bytes(200, data, "application/octet-stream")

            def _next_release_id_locked(self) -> int:
                rid = server_ref.next_release_id
                server_ref.next_release_id += 1
                return rid

            def _next_asset_id_locked(self) -> int:
                aid = server_ref.next_asset_id
                server_ref.next_asset_id += 1
                return aid

            def _create_release_locked(
                self,
                *,
                tag: str,
                target_commitish: str,
                name: str,
                body: str,
                draft: bool,
                prerelease: bool = False,
            ) -> dict[str, Any]:
                rid = self._next_release_id_locked()
                rel = {
                    "id": rid,
                    "tag_name": tag,
                    "target_commitish": target_commitish,
                    "name": name,
                    "body": body,
                    "draft": draft,
                    "prerelease": prerelease,
                    "assets": [],
                    "upload_url": (
                        f"{server_ref.base_url}/uploads/repos/{GITHUB_REPO}"
                        f"/releases/{rid}/assets{{?name,label}}"
                    ),
                    "html_url": f"https://github.com/{GITHUB_REPO}/releases/tag/{tag}",
                }
                server_ref.releases[rid] = rel
                return rel

            def _add_asset_locked(
                self,
                rel: dict[str, Any],
                name: str,
                data: bytes,
                *,
                state: str = "uploaded",
                size: int | None = None,
            ) -> dict[str, Any]:
                aid = self._next_asset_id_locked()
                asset = {
                    "id": aid,
                    "name": name,
                    "state": state,
                    "size": len(data) if size is None else size,
                    "url": f"{server_ref.base_url}/repos/{GITHUB_REPO}/releases/assets/{aid}",
                    "browser_download_url": f"{server_ref.base_url}/download/{aid}/{name}",
                }
                rel["assets"].append(asset)
                server_ref.asset_data[aid] = data
                return asset

            def _handle_github_post(self, parsed: Any, headers_lower: dict[str, str]) -> None:
                if not self._github_authorized(headers_lower):
                    self._send_github_unauthorized()
                    return
                releases_path = f"/repos/{GITHUB_REPO}/releases"
                upload_prefix = f"/uploads/repos/{GITHUB_REPO}/releases/"
                if parsed.path == releases_path:
                    body = self._read_body()
                    try:
                        payload = json.loads(body.decode("utf-8"))
                    except (UnicodeDecodeError, json.JSONDecodeError):
                        self._send_json(400, {"message": "Bad Request"})
                        return
                    if not isinstance(payload, dict):
                        self._send_json(400, {"message": "Bad Request"})
                        return
                    server_ref.post_release_attempts += 1
                    if server_ref.race_create_status is not None and server_ref.race_once:
                        server_ref.race_once = False
                        self._create_release_locked(
                            tag=str(payload.get("tag_name", "")),
                            target_commitish="race-ref",
                            name="",
                            body="",
                            draft=True,
                        )
                        self._send_json(server_ref.race_create_status, {"message": "Conflict"})
                        return
                    tag = payload.get("tag_name")
                    if any(rel["tag_name"] == tag for rel in server_ref.releases.values()):
                        self._send_json(
                            422,
                            {"message": "Validation Failed", "errors": [{"code": "already_exists"}]},
                        )
                        return
                    rel = self._create_release_locked(
                        tag=str(tag),
                        target_commitish=str(payload.get("target_commitish", "")),
                        name=str(payload.get("name", "")),
                        body=str(payload.get("body", "")),
                        draft=bool(payload.get("draft", True)),
                        prerelease=bool(payload.get("prerelease", False)),
                    )
                    self._send_json(201, rel)
                    return
                if parsed.path.startswith(upload_prefix) and parsed.path.endswith("/assets"):
                    middle = parsed.path[len(upload_prefix):-len("/assets")]
                    if not middle.isdigit():
                        self._send_json(404, {"message": "Not Found"})
                        return
                    rel = server_ref.releases.get(int(middle))
                    if rel is None:
                        self._send_json(404, {"message": "Not Found"})
                        return
                    qs = parse_qs(parsed.query)
                    name = qs.get("name", [""])[0]
                    if not name:
                        self._send_json(400, {"message": "Bad Request"})
                        return
                    data = self._read_body()
                    server_ref.upload_attempts[name] = server_ref.upload_attempts.get(name, 0) + 1
                    remaining = server_ref.fail_uploads.get(name, 0)
                    if remaining > 0:
                        server_ref.fail_uploads[name] = remaining - 1
                        self._send_json(500, {"message": "Synthetic upload failure"})
                        return
                    asset = self._add_asset_locked(rel, name, data)
                    server_ref.upload_success[name] = server_ref.upload_success.get(name, 0) + 1
                    self._send_json(201, asset)
                    return
                self._send_json(404, {"message": "Not Found"})

            def _handle_github_patch(self, parsed: Any, headers_lower: dict[str, str]) -> None:
                if not self._github_authorized(headers_lower):
                    self._send_github_unauthorized()
                    return
                prefix = f"/repos/{GITHUB_REPO}/releases/"
                if not parsed.path.startswith(prefix):
                    self._send_json(404, {"message": "Not Found"})
                    return
                rest = parsed.path[len(prefix):]
                if not rest.isdigit():
                    self._send_json(404, {"message": "Not Found"})
                    return
                rel = server_ref.releases.get(int(rest))
                if rel is None:
                    self._send_json(404, {"message": "Not Found"})
                    return
                body = self._read_body()
                try:
                    payload = json.loads(body.decode("utf-8"))
                except (UnicodeDecodeError, json.JSONDecodeError):
                    self._send_json(400, {"message": "Bad Request"})
                    return
                if not isinstance(payload, dict):
                    self._send_json(400, {"message": "Bad Request"})
                    return
                server_ref.patch_payloads.append(payload)
                for key in ("tag_name", "target_commitish", "name", "body", "draft", "prerelease"):
                    if key in payload:
                        rel[key] = payload[key]
                self._send_json(200, rel)

            def _handle_github_delete(self, parsed: Any, headers_lower: dict[str, str]) -> None:
                if not self._github_authorized(headers_lower):
                    self._send_github_unauthorized()
                    return
                prefix = f"/repos/{GITHUB_REPO}/releases/assets/"
                if not parsed.path.startswith(prefix):
                    self._send_json(404, {"message": "Not Found"})
                    return
                rest = parsed.path[len(prefix):]
                if not rest.isdigit():
                    self._send_json(404, {"message": "Not Found"})
                    return
                asset_id = int(rest)
                found = self._find_asset_locked(asset_id)
                if found is None:
                    self._send_json(404, {"message": "Not Found"})
                    return
                rel, _ = found
                rel["assets"] = [asset for asset in rel["assets"] if asset.get("id") != asset_id]
                server_ref.asset_data.pop(asset_id, None)
                self._send_bytes(204, b"")

            def _record(self, method: str, headers_lower: dict[str, str]) -> None:
                server_ref.requests.append((method, self.path, headers_lower))
                parsed = urlparse(self.path)
                if method != "GET" and (
                    parsed.path.startswith("/repos/") or parsed.path.startswith("/uploads/")
                ):
                    server_ref.github_mutations.append((method, parsed.path))

            def do_GET(self) -> None:
                headers_lower = {k.lower(): v for k, v in self.headers.items()}
                with server_ref.lock:
                    self._record("GET", headers_lower)
                    parsed = urlparse(self.path)
                    if parsed.path == "/token":
                        server_ref.registry_token_requests += 1
                        server_ref.registry_last_token_auth = headers_lower.get("authorization")
                        if server_ref.token_status != 200:
                            self._send_json(server_ref.token_status, {"error": "unavailable"})
                            return
                        self._send_json(200, {"token": REGISTRY_TOKEN})
                        return
                    if parsed.path.startswith("/v2/"):
                        self._handle_registry("GET", parsed, headers_lower)
                        return
                    if parsed.path.startswith("/repos/"):
                        self._handle_github_get(parsed, headers_lower)
                        return
                    if parsed.path.startswith("/download/"):
                        self._handle_github_get_asset_download(parsed.path)
                        return
                    self._send_json(404, {"message": "Not Found"})

            def do_PUT(self) -> None:
                headers_lower = {k.lower(): v for k, v in self.headers.items()}
                with server_ref.lock:
                    self._record("PUT", headers_lower)
                    parsed = urlparse(self.path)
                    if parsed.path.startswith("/v2/"):
                        self._handle_registry("PUT", parsed, headers_lower)
                        return
                    self._send_json(404, {"message": "Not Found"})

            def do_POST(self) -> None:
                headers_lower = {k.lower(): v for k, v in self.headers.items()}
                with server_ref.lock:
                    self._record("POST", headers_lower)
                    parsed = urlparse(self.path)
                    self._handle_github_post(parsed, headers_lower)

            def do_PATCH(self) -> None:
                headers_lower = {k.lower(): v for k, v in self.headers.items()}
                with server_ref.lock:
                    self._record("PATCH", headers_lower)
                    parsed = urlparse(self.path)
                    self._handle_github_patch(parsed, headers_lower)

            def do_DELETE(self) -> None:
                headers_lower = {k.lower(): v for k, v in self.headers.items()}
                with server_ref.lock:
                    self._record("DELETE", headers_lower)
                    parsed = urlparse(self.path)
                    self._handle_github_delete(parsed, headers_lower)

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def close(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)

    def configure_platforms(self, arches: tuple[str, ...]) -> None:
        with self.lock:
            self.index_bytes, self.platform_manifests = make_index_bytes(arches)
            self.index_digest = sha256_digest(self.index_bytes)

    def seed_tag_manifest(self, tag: str, raw: bytes, content_type: str = MEDIA_TYPE_INDEX) -> str:
        digest = sha256_digest(raw)
        with self.lock:
            self.tag_manifests[tag] = (raw, digest, content_type)
        return digest

    def seed_release(
        self,
        *,
        tag: str = TAG,
        draft: bool = True,
        name: str | None = None,
        body: str = "",
        target_commitish: str = MERGE_SHA,
    ) -> int:
        with self.lock:
            rid = self.next_release_id
            self.next_release_id += 1
            rel = {
                "id": rid,
                "tag_name": tag,
                "target_commitish": target_commitish,
                "name": tag if name is None else name,
                "body": body,
                "draft": draft,
                "prerelease": False,
                "assets": [],
                "upload_url": (
                    f"{self.base_url}/uploads/repos/{GITHUB_REPO}"
                    f"/releases/{rid}/assets{{?name,label}}"
                ),
                "html_url": f"https://github.com/{GITHUB_REPO}/releases/tag/{tag}",
            }
            self.releases[rid] = rel
            return rid

    def seed_asset(
        self,
        release_id: int,
        name: str,
        data: bytes,
        *,
        state: str = "uploaded",
        size: int | None = None,
    ) -> dict[str, Any]:
        with self.lock:
            rel = self.releases[release_id]
            aid = self.next_asset_id
            self.next_asset_id += 1
            asset = {
                "id": aid,
                "name": name,
                "state": state,
                "size": len(data) if size is None else size,
                "url": f"{self.base_url}/repos/{GITHUB_REPO}/releases/assets/{aid}",
                "browser_download_url": f"{self.base_url}/download/{aid}/{name}",
            }
            rel["assets"].append(asset)
            self.asset_data[aid] = data
            return asset

    def snapshot_release(self, release_id: int) -> dict[str, Any]:
        with self.lock:
            return json.loads(json.dumps(self.releases[release_id]))

    def snapshot_all_releases(self) -> list[dict[str, Any]]:
        with self.lock:
            return [json.loads(json.dumps(rel)) for _, rel in sorted(self.releases.items())]

    def published_release_by_tag(self, tag: str = TAG) -> dict[str, Any] | None:
        with self.lock:
            for rel in self.releases.values():
                if rel["tag_name"] == tag and rel["draft"] is False:
                    return json.loads(json.dumps(rel))
            return None

    def draft_release_by_tag(self, tag: str = TAG) -> dict[str, Any] | None:
        with self.lock:
            for rel in self.releases.values():
                if rel["tag_name"] == tag and rel["draft"] is True:
                    return json.loads(json.dumps(rel))
            return None

    def set_release_body(self, release_id: int, body: str) -> None:
        with self.lock:
            self.releases[release_id]["body"] = body

    def asset_id_by_name(self, release_id: int, name: str) -> int:
        with self.lock:
            for asset in self.releases[release_id]["assets"]:
                if asset["name"] == name:
                    return int(asset["id"])
        raise AssertionError(f"ассет {name} не найден")

    def set_asset_data(self, asset_id: int, data: bytes) -> None:
        with self.lock:
            self.asset_data[asset_id] = data

    def remove_asset(self, release_id: int, asset_id: int) -> None:
        with self.lock:
            rel = self.releases[release_id]
            rel["assets"] = [asset for asset in rel["assets"] if asset["id"] != asset_id]
            self.asset_data.pop(asset_id, None)

    def registry_put_requests(self) -> list[tuple[str, str]]:
        with self.lock:
            return [
                (method, path)
                for method, path, _ in self.requests
                if method == "PUT"
            ]

    def github_requests(self) -> list[tuple[str, str]]:
        with self.lock:
            return [
                (method, path)
                for method, path, _ in self.requests
                if "/v2/" not in path and not path.startswith("/token")
            ]


class PublishReleaseTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory(prefix="publish-release-test-")
        self.root = Path(self.tmp.name)
        self.kit = create_kit(self.root)
        self.server = MockServer()
        self.run_counter = 0
        self.last_summary_path: Path | None = None
        self.last_json_path: Path | None = None

    def tearDown(self) -> None:
        self.server.close()
        self.tmp.cleanup()

    def build_cmd(
        self,
        *,
        kit: dict[str, Any] | None = None,
        tag: str = TAG,
        digest: str | None = None,
        extra_args: list[str] | None = None,
        server: MockServer | None = None,
        summary_path: Path | None = None,
        json_path: Path | None = None,
        lock_file: Path | None = None,
    ) -> list[str]:
        kit = kit or self.kit
        server = server or self.server
        cmd = [
            sys.executable,
            str(SCRIPT_PATH),
            "--tag",
            tag,
            "--merge-sha",
            MERGE_SHA,
            "--parent1-sha",
            PARENT1_SHA,
            "--parent2-sha",
            PARENT2_SHA,
            "--image",
            IMAGE,
            "--digest",
            digest if digest is not None else server.index_digest,
            "--archives-dir",
            str(kit["dir"]),
            "--release-notes-file",
            str(kit["notes_file"]),
            "--github-repo",
            GITHUB_REPO,
            "--ghcr-url",
            server.base_url,
            "--github-api-url",
            server.base_url,
        ]
        if summary_path is not None:
            cmd.extend(["--summary-output", str(summary_path)])
        if json_path is not None:
            cmd.extend(["--json-output", str(json_path)])
        if lock_file is not None:
            cmd.extend(["--lock-file", str(lock_file)])
        if extra_args:
            cmd.extend(extra_args)
        return cmd

    def run_publisher(
        self,
        *,
        kit: dict[str, Any] | None = None,
        tag: str = TAG,
        digest: str | None = None,
        extra_args: list[str] | None = None,
        env: dict[str, str] | None = None,
        server: MockServer | None = None,
        json_out: bool = False,
        summary_out: Path | None = None,
        lock_file: Path | None = None,
    ) -> subprocess.CompletedProcess[str]:
        self.run_counter += 1
        summary_path = summary_out or self.root / f"summary-{self.run_counter}.md"
        json_path = self.root / f"result-{self.run_counter}.json" if json_out else None
        self.last_summary_path = summary_path
        self.last_json_path = json_path
        cmd = self.build_cmd(
            kit=kit,
            tag=tag,
            digest=digest,
            extra_args=extra_args,
            server=server,
            summary_path=summary_path,
            json_path=json_path,
            lock_file=lock_file,
        )
        run_env = clean_env({"GH_TOKEN": SECRET_TOKEN})
        if env:
            run_env.update(env)
        return subprocess.run(cmd, env=run_env, text=True, capture_output=True)

    def summary_text(self) -> str:
        assert self.last_summary_path is not None
        return self.last_summary_path.read_text(encoding="utf-8")

    def test_full_publish_cycle_builds_body_and_summary(self) -> None:
        proc = self.run_publisher(json_out=True)
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)

        self.assertEqual(self.server.tag_manifests[TAG][1], self.server.index_digest)
        self.assertEqual(self.server.registry_puts, [TAG])
        self.assertGreaterEqual(self.server.registry_token_requests, 1)

        releases = self.server.snapshot_all_releases()
        self.assertEqual(len(releases), 1)
        rel = releases[0]
        self.assertFalse(rel["draft"])
        self.assertEqual(rel["tag_name"], TAG)
        self.assertEqual(rel["target_commitish"], MERGE_SHA)
        self.assertEqual(rel["name"], TAG)
        body = rel["body"]
        self.assertIn(f"{IMAGE}:{TAG}", body)
        self.assertIn(f"{IMAGE}@{self.server.index_digest}", body)
        self.assertIn("glibc 2.36+", body)
        self.assertIn("Debian 12", body)
        self.assertIn("x86_64", body)
        self.assertIn("amd64", body)
        self.assertIn("aarch64", body)
        self.assertIn("arm64", body)
        self.assertIn(RELEASE_NOTES.strip(), body)
        self.assertIn("pull/99", body)
        self.assertIn("compare/v0.1.0...v0.2.0", body)

        expected_names = set(self.kit["files"])
        assets = rel["assets"]
        self.assertEqual({asset["name"] for asset in assets}, expected_names)
        self.assertEqual(len(assets), 5)
        self.assertEqual(set(self.server.upload_success), expected_names)
        self.assertTrue(all(count == 1 for count in self.server.upload_success.values()))
        for asset in assets:
            self.assertEqual(asset["state"], "uploaded")
            local = self.kit["files"][asset["name"]]
            self.assertEqual(asset["size"], local["size"])
            self.assertEqual(
                sha256_hex(self.server.asset_data[asset["id"]]),
                local["sha256"],
            )

        assert self.last_json_path is not None
        report = json.loads(self.last_json_path.read_text(encoding="utf-8"))
        self.assertEqual(report["tag"], TAG)
        self.assertEqual(report["version"], VERSION)
        self.assertEqual(report["merge_sha"], MERGE_SHA)
        self.assertEqual(report["parent1_sha"], PARENT1_SHA)
        self.assertEqual(report["parent2_sha"], PARENT2_SHA)
        self.assertEqual(report["digest"], self.server.index_digest)
        self.assertEqual(report["platforms"], ["linux/amd64", "linux/arm64"])
        self.assertEqual(report["release_id"], rel["id"])
        self.assertEqual(report["release_url"], rel["html_url"])
        self.assertFalse(report["release_idempotent"])
        self.assertTrue(report["sha256sums_verified"])
        self.assertEqual(len(report["archives"]), 4)

        summary = self.summary_text()
        for expected in (
            TAG,
            VERSION,
            MERGE_SHA,
            PARENT1_SHA,
            PARENT2_SHA,
            self.server.index_digest,
            "linux/amd64",
            "linux/arm64",
            "4 архива",
            "SHA256SUMS",
            f"{IMAGE}:{TAG}",
            f"{IMAGE}@{self.server.index_digest}",
            rel["html_url"],
        ):
            self.assertIn(expected, summary)
        self.assertNotIn(SECRET_TOKEN, summary + proc.stdout + proc.stderr)
        self.assertNotIn(REGISTRY_TOKEN, summary + proc.stdout + proc.stderr)

        token_auth = self.server.registry_last_token_auth or ""
        self.assertTrue(token_auth.startswith("Basic "))

    def test_upload_failure_keeps_draft_and_retry_finishes(self) -> None:
        last_name = expected_archive_names()[-1]
        self.server.fail_uploads[last_name] = 1
        proc = self.run_publisher()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("GitHub Release", proc.stderr)
        draft = self.server.draft_release_by_tag(TAG)
        self.assertIsNotNone(draft)
        assert draft is not None
        self.assertTrue(draft["draft"])
        self.assertIsNone(self.server.published_release_by_tag(TAG))
        self.assertEqual(len(draft["assets"]), 4)
        self.assertEqual(self.server.upload_success.get(last_name, 0), 0)
        self.assertTrue(all(payload.get("draft") is not False for payload in self.server.patch_payloads))
        failure_summary = self.summary_text()
        self.assertIn("Отказ публикации", failure_summary)
        self.assertIn("GitHub Release", failure_summary)
        self.assertNotIn(SECRET_TOKEN, failure_summary + proc.stderr)
        self.assertNotIn(REGISTRY_TOKEN, failure_summary + proc.stderr)

        proc2 = self.run_publisher()
        self.assertEqual(proc2.returncode, 0, msg=proc2.stderr)
        releases = self.server.snapshot_all_releases()
        self.assertEqual(len(releases), 1)
        self.assertFalse(releases[0]["draft"])
        self.assertEqual(releases[0]["id"], draft["id"])
        self.assertEqual(len(releases[0]["assets"]), 5)
        for name in expected_archive_names() + ["SHA256SUMS"]:
            self.assertEqual(self.server.upload_success[name], 1)
        self.assertEqual(self.server.upload_attempts[last_name], 2)
        success_summary = self.summary_text()
        self.assertIn(releases[0]["html_url"], success_summary)

    def test_repeat_after_published_is_idempotent_without_mutations(self) -> None:
        first = self.run_publisher()
        self.assertEqual(first.returncode, 0, msg=first.stderr)
        published = self.server.published_release_by_tag(TAG)
        assert published is not None
        mutations_before = list(self.server.github_mutations)
        put_before = list(self.server.registry_puts)
        uploads_before = dict(self.server.upload_success)

        second = self.run_publisher(json_out=True)
        self.assertEqual(second.returncode, 0, msg=second.stderr)
        self.assertEqual(self.server.github_mutations, mutations_before)
        self.assertEqual(self.server.registry_puts, put_before)
        self.assertEqual(self.server.upload_success, uploads_before)
        releases = self.server.snapshot_all_releases()
        self.assertEqual(len(releases), 1)
        self.assertEqual(releases[0]["id"], published["id"])
        self.assertEqual(len(releases[0]["assets"]), 5)
        assert self.last_json_path is not None
        report = json.loads(self.last_json_path.read_text(encoding="utf-8"))
        self.assertTrue(report["release_idempotent"])
        self.assertEqual(report["release_url"], published["html_url"])
        self.assertIn(published["html_url"], self.summary_text())

    def test_existing_draft_is_reused_and_broken_assets_repaired(self) -> None:
        draft_id = self.server.seed_release(
            tag=TAG,
            draft=True,
            name="stale-name",
            body="stale body",
            target_commitish="dev",
        )
        valid_name = expected_archive_names()[0]
        valid_local = self.kit["files"][valid_name]
        self.server.seed_asset(draft_id, valid_name, valid_local["path"].read_bytes())

        broken_state_name = "SHA256SUMS"
        self.server.seed_asset(draft_id, broken_state_name, b"bad", state="starter", size=3)

        wrong_data_name = expected_archive_names()[1]
        wrong_local = self.kit["files"][wrong_data_name]
        wrong_data = bytearray(wrong_local["path"].read_bytes())
        wrong_data[0] ^= 0xFF
        self.server.seed_asset(draft_id, wrong_data_name, bytes(wrong_data), size=wrong_local["size"])

        proc = self.run_publisher()
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        releases = self.server.snapshot_all_releases()
        self.assertEqual(len(releases), 1)
        rel = releases[0]
        self.assertEqual(rel["id"], draft_id)
        self.assertFalse(rel["draft"])
        self.assertEqual(rel["name"], TAG)
        self.assertEqual(rel["body"], self.server.published_release_by_tag(TAG)["body"])
        self.assertIn("glibc 2.36+", rel["body"])
        self.assertEqual({asset["name"] for asset in rel["assets"]}, set(self.kit["files"]))
        self.assertEqual(len(rel["assets"]), 5)
        self.assertEqual(self.server.upload_success.get(valid_name, 0), 0)
        self.assertEqual(self.server.upload_success.get(broken_state_name, 0), 1)
        self.assertEqual(self.server.upload_success.get(wrong_data_name, 0), 1)

    def test_draft_with_extra_foreign_asset_fails_without_publish(self) -> None:
        draft_id = self.server.seed_release(tag=TAG, draft=True, body="stale")
        self.server.seed_asset(draft_id, "unexpected.txt", b"foreign")

        proc = self.run_publisher()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("GitHub Release", proc.stderr)
        rel = self.server.snapshot_release(draft_id)
        self.assertTrue(rel["draft"])
        self.assertEqual([asset["name"] for asset in rel["assets"]], ["unexpected.txt"])
        self.assertEqual(self.server.upload_success, {})
        self.assertTrue(all(payload.get("draft") is not False for payload in self.server.patch_payloads))
        self.assertIn("посторонний ассет", proc.stderr)

    def test_published_release_body_conflict_is_not_overwritten(self) -> None:
        first = self.run_publisher()
        self.assertEqual(first.returncode, 0, msg=first.stderr)
        rel = self.server.published_release_by_tag(TAG)
        assert rel is not None
        self.server.set_release_body(rel["id"], "tampered body")
        mutations_before = list(self.server.github_mutations)

        proc = self.run_publisher()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("Конфликт", proc.stderr)
        self.assertEqual(self.server.github_mutations, mutations_before)
        after = self.server.snapshot_release(rel["id"])
        self.assertEqual(after["body"], "tampered body")
        self.assertFalse(after["draft"])
        failure_summary = self.summary_text()
        self.assertIn("Отказ публикации", failure_summary)
        self.assertIn("GitHub Release", failure_summary)
        self.assertNotIn(SECRET_TOKEN, failure_summary + proc.stderr)

    def test_published_release_tampered_asset_is_conflict(self) -> None:
        first = self.run_publisher()
        self.assertEqual(first.returncode, 0, msg=first.stderr)
        rel = self.server.published_release_by_tag(TAG)
        assert rel is not None
        target_name = expected_archive_names()[2]
        asset_id = self.server.asset_id_by_name(rel["id"], target_name)
        original = self.server.asset_data[asset_id]
        tampered = bytes([original[0] ^ 0xFF]) + original[1:]
        self.server.set_asset_data(asset_id, tampered)
        mutations_before = list(self.server.github_mutations)

        proc = self.run_publisher()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("Конфликт", proc.stderr)
        self.assertEqual(self.server.github_mutations, mutations_before)
        self.assertEqual(self.server.asset_data[asset_id], tampered)

    def test_published_release_missing_asset_is_conflict(self) -> None:
        first = self.run_publisher()
        self.assertEqual(first.returncode, 0, msg=first.stderr)
        rel = self.server.published_release_by_tag(TAG)
        assert rel is not None
        asset_id = self.server.asset_id_by_name(rel["id"], "SHA256SUMS")
        self.server.remove_asset(rel["id"], asset_id)
        mutations_before = list(self.server.github_mutations)

        proc = self.run_publisher()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("Конфликт", proc.stderr)
        self.assertEqual(self.server.github_mutations, mutations_before)

    def test_registry_tag_digest_conflict_stops_without_overwrite(self) -> None:
        alt_raw, _ = make_index_bytes(("amd64", "arm64"), extra_annotation="alternate")
        alt_digest = self.server.seed_tag_manifest(TAG, alt_raw)

        proc = self.run_publisher()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("Конфликт", proc.stderr)
        self.assertEqual(self.server.tag_manifests[TAG][1], alt_digest)
        self.assertEqual(self.server.registry_put_requests(), [])
        self.assertEqual(self.server.snapshot_all_releases(), [])
        self.assertIn("образ GHCR", self.summary_text())
        self.assertIn("отказ публикации", self.summary_text().lower())
        self.assertNotIn(SECRET_TOKEN, proc.stderr + self.summary_text())
        self.assertNotIn(REGISTRY_TOKEN, proc.stderr + self.summary_text())

    def test_registry_missing_platform_stops_before_publish(self) -> None:
        self.server.configure_platforms(("amd64",))
        proc = self.run_publisher(digest=self.server.index_digest)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("linux/arm64", proc.stderr)
        self.assertEqual(self.server.registry_put_requests(), [])
        self.assertEqual(self.server.snapshot_all_releases(), [])
        self.assertEqual(self.server.github_requests(), [])

    def test_draft_found_on_second_page_of_releases_list(self) -> None:
        self.server.list_page_size = 2
        self.server.seed_release(tag="v0.0.1", draft=False, body="old")
        self.server.seed_release(tag="v0.0.2", draft=False, body="old")
        self.server.seed_release(tag="v0.0.3", draft=False, body="old")
        draft_id = self.server.seed_release(tag=TAG, draft=True, body="old")

        proc = self.run_publisher()
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        releases = self.server.snapshot_all_releases()
        self.assertEqual(len(releases), 4)
        rel = self.server.published_release_by_tag(TAG)
        assert rel is not None
        self.assertEqual(rel["id"], draft_id)
        self.assertFalse(rel["draft"])
        self.assertEqual(len(rel["assets"]), 5)
        list_requests = [path for method, path in self.server.github_requests() if "/releases?" in path]
        self.assertGreaterEqual(len(list_requests), 2)

    def test_race_on_create_422_uses_existing_draft(self) -> None:
        self.server.race_create_status = 422
        proc = self.run_publisher()
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        self.assertEqual(self.server.post_release_attempts, 1)
        releases = self.server.snapshot_all_releases()
        self.assertEqual(len(releases), 1)
        self.assertFalse(releases[0]["draft"])
        self.assertEqual(len(releases[0]["assets"]), 5)
        self.assertEqual(len(self.server.upload_success), 5)

    def test_race_on_create_409_uses_existing_draft(self) -> None:
        self.server.race_create_status = 409
        proc = self.run_publisher()
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        self.assertEqual(self.server.post_release_attempts, 1)
        releases = self.server.snapshot_all_releases()
        self.assertEqual(len(releases), 1)
        self.assertFalse(releases[0]["draft"])
        self.assertEqual(len(releases[0]["assets"]), 5)

    def test_concurrent_runs_with_lock_publish_once(self) -> None:
        lock_file = self.root / "publish.lock"
        summary_a = self.root / "summary-a.md"
        summary_b = self.root / "summary-b.md"
        json_a = self.root / "result-a.json"
        json_b = self.root / "result-b.json"
        cmd_a = self.build_cmd(
            summary_path=summary_a,
            json_path=json_a,
            lock_file=lock_file,
        )
        cmd_b = self.build_cmd(
            summary_path=summary_b,
            json_path=json_b,
            lock_file=lock_file,
        )
        env = clean_env({"GH_TOKEN": SECRET_TOKEN})
        proc_a = subprocess.Popen(cmd_a, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        proc_b = subprocess.Popen(cmd_b, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        out_a, err_a = proc_a.communicate(timeout=60)
        out_b, err_b = proc_b.communicate(timeout=60)
        self.assertEqual(proc_a.returncode, 0, msg=f"{out_a}\n{err_a}")
        self.assertEqual(proc_b.returncode, 0, msg=f"{out_b}\n{err_b}")

        releases = self.server.snapshot_all_releases()
        self.assertEqual(len(releases), 1)
        self.assertFalse(releases[0]["draft"])
        self.assertEqual(len(releases[0]["assets"]), 5)
        self.assertTrue(all(count == 1 for count in self.server.upload_success.values()))
        self.assertEqual(self.server.registry_puts, [TAG])
        reports = [
            json.loads(json_a.read_text(encoding="utf-8")),
            json.loads(json_b.read_text(encoding="utf-8")),
        ]
        self.assertEqual(sum(1 for report in reports if report["release_idempotent"]), 1)
        for summary_path in (summary_a, summary_b):
            text = summary_path.read_text(encoding="utf-8")
            self.assertIn(releases[0]["html_url"], text)
            self.assertNotIn(SECRET_TOKEN, text)

    def test_token_failure_summary_has_no_secrets(self) -> None:
        self.server.token_status = 500
        proc = self.run_publisher()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("образ GHCR", proc.stderr)
        summary = self.summary_text()
        self.assertIn("Отказ публикации", summary)
        self.assertIn("образ GHCR", summary)
        for secret in (SECRET_TOKEN, REGISTRY_TOKEN):
            self.assertNotIn(secret, summary + proc.stdout + proc.stderr)
        self.assertEqual(self.server.github_requests(), [])

    def test_local_kit_validation_rejects_bad_inputs_before_network(self) -> None:
        cases: list[tuple[str, Any, str]] = []

        def missing_file(case_root: Path) -> None:
            kit = create_kit(case_root)
            (kit["dir"] / expected_archive_names()[0]).unlink()

        def extra_file(case_root: Path) -> None:
            kit = create_kit(case_root)
            (kit["dir"] / "extra.bin").write_bytes(b"extra")

        def symlink_archive(case_root: Path) -> None:
            kit = create_kit(case_root)
            target = kit["dir"] / expected_archive_names()[0]
            other = kit["dir"] / expected_archive_names()[1]
            target.unlink()
            target.symlink_to(other)

        def empty_archive(case_root: Path) -> None:
            kit = create_kit(case_root)
            (kit["dir"] / expected_archive_names()[0]).write_bytes(b"")

        def crlf_sums(case_root: Path) -> None:
            kit = create_kit(case_root)
            sums = kit["dir"] / "SHA256SUMS"
            sums.write_bytes(sums.read_bytes().replace(b"\n", b"\r\n"))

        def wrong_checksum(case_root: Path) -> None:
            kit = create_kit(case_root)
            sums = kit["dir"] / "SHA256SUMS"
            lines = sums.read_text(encoding="utf-8").splitlines()
            digest, name = lines[0].split("  ", 1)
            flipped = ("0" if digest[0] != "0" else "1") + digest[1:]
            lines[0] = f"{flipped}  {name}"
            sums.write_text("\n".join(lines) + "\n", encoding="utf-8")

        def three_entries(case_root: Path) -> None:
            kit = create_kit(case_root)
            sums = kit["dir"] / "SHA256SUMS"
            lines = sums.read_text(encoding="utf-8").splitlines()
            sums.write_text("\n".join(lines[:3]) + "\n", encoding="utf-8")

        def empty_notes(case_root: Path) -> None:
            kit = create_kit(case_root)
            kit["notes_file"].write_text("   \n", encoding="utf-8")

        cases = [
            ("missing_file", missing_file, "состав"),
            ("extra_file", extra_file, "лишние"),
            ("symlink_archive", symlink_archive, "символической ссылкой"),
            ("empty_archive", empty_archive, "пуст"),
            ("crlf_sums", crlf_sums, "CRLF"),
            ("wrong_checksum", wrong_checksum, "Несовпадение контрольной суммы"),
            ("three_entries", three_entries, "ровно 4"),
            ("empty_notes", empty_notes, "CHANGELOG"),
        ]
        for index, (label, mutate, expected_text) in enumerate(cases):
            with self.subTest(case=label):
                case_root = self.root / f"bad-{index}"
                case_root.mkdir()
                mutate(case_root)
                kit = {
                    "dir": case_root / "kit",
                    "notes_file": case_root / "release-notes.md",
                    "files": {},
                }
                proc = self.run_publisher(kit=kit)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("комплект архивов", proc.stderr.lower())
                self.assertTrue(
                    expected_text.lower() in proc.stderr.lower(),
                    msg=f"{label}: {proc.stderr}",
                )
                self.assertEqual(self.server.requests, [])

    def test_invalid_arguments_rejected_before_network(self) -> None:
        bad_cases = [
            ("v0.2", ["--tag", "v0.2"]),
            ("v01.2.0", ["--tag", "v01.2.0"]),
            ("v0.2.0-rc.1", ["--tag", "v0.2.0-rc.1"]),
        ]
        for label, override in bad_cases:
            with self.subTest(tag=label):
                proc = self.run_publisher(extra_args=override)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("формат тега", proc.stderr.lower())
        for label, extra in (
            ("bad_merge_sha", ["--merge-sha", "abc"]),
            ("bad_parent1", ["--parent1-sha", "g" * 40]),
            ("bad_parent2", ["--parent2-sha", "A" * 40]),
            ("bad_digest", ["--digest", "sha256:abc"]),
            ("bad_repo", ["--github-repo", "no-slash"]),
            ("bad_image", ["--image", "ghcr.io/org/repo:tag"]),
        ):
            with self.subTest(case=label):
                proc = self.run_publisher(extra_args=extra)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("аргументы", proc.stderr.lower())
        self.assertEqual(self.server.requests, [])

    def test_sanitize_text_hides_all_secrets(self) -> None:
        token = "synthetic-secret-value"
        cleaned = MOD.sanitize_text(
            f"Authorization: Bearer {token}; token={token}",
            ["other", token],
        )
        self.assertNotIn(token, cleaned)
        self.assertIn("[REDACTED]", cleaned)

    def test_safe_redirect_drops_authorization_cross_origin(self) -> None:
        handler = MOD.SafeRedirectHandler("HTTP")
        req = MOD.urllib.request.Request(
            "https://api.example.invalid/releases/assets/1",
            headers={"Authorization": "Bearer secret"},
        )
        redirected = handler.redirect_request(
            req,
            None,
            302,
            "Found",
            {},
            "https://objects.example.invalid/blob",
        )
        assert redirected is not None
        header_values = [
            value
            for key, value in list(redirected.headers.items()) + list(redirected.unredirected_hdrs.items())
            if key.lower() == "authorization"
        ]
        self.assertEqual(header_values, [])
        with self.assertRaises(MOD.PublishError):
            handler.redirect_request(
                req,
                None,
                302,
                "Found",
                {},
                "http://api.example.invalid/downgrade",
            )


if __name__ == "__main__":
    unittest.main()
