#!/usr/bin/env python3
"""Краевые случаи, catching-тесты и тесты-убийцы мутантов для scripts/publish-release.py."""

from __future__ import annotations

import hashlib
import http.server
import importlib.util
import json
import os
import random
import string
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "publish-release.py"

MOD_SPEC = importlib.util.spec_from_file_location("publish_release_edge", SCRIPT_PATH)
assert MOD_SPEC is not None and MOD_SPEC.loader is not None
MOD = importlib.util.module_from_spec(MOD_SPEC)
sys.modules[MOD_SPEC.name] = MOD
MOD_SPEC.loader.exec_module(MOD)

TAG = "v0.2.0"
GITHUB_REPO = "example-org/modem-sms-forwarder"
IMAGE = "ghcr.io/example-org/modem-sms-forwarder"
IMAGE_REPO = "example-org/modem-sms-forwarder"
MERGE_SHA = "1" * 40
PARENT1_SHA = "2" * 40
PARENT2_SHA = "3" * 40
SECRET_TOKEN = "ghp_SyntheticEdgeCaseSecretToken998877"
MEDIA_TYPE_INDEX = "application/vnd.oci.image.index.v1+json"
MEDIA_TYPE_MANIFEST = "application/vnd.oci.image.manifest.v1+json"


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_digest(data: bytes) -> str:
    return f"sha256:{sha256_hex(data)}"


def make_local_kit(base: Path, tag: str = TAG) -> Any:
    kit_dir = base / "kit"
    kit_dir.mkdir(parents=True, exist_ok=True)
    archive_names = MOD.expected_archive_names(tag)
    sums_lines: list[str] = []
    for name in archive_names:
        payload = f"SYNTHETIC-{name}\n".encode("utf-8") * 4
        path = kit_dir / name
        path.write_bytes(payload)
        sums_lines.append(f"{sha256_hex(payload)}  {name}\n")
    (kit_dir / "SHA256SUMS").write_text("".join(sums_lines), encoding="utf-8")
    notes_file = base / "release-notes.md"
    notes_file.write_text("## v0.2.0\n\n- Изменение\n", encoding="utf-8")
    return MOD.validate_local_kit(kit_dir, notes_file, tag)


def make_index(arches: tuple[str, ...] = ("amd64", "arm64")) -> tuple[bytes, str, dict[str, bytes]]:
    platform_manifests: dict[str, bytes] = {}
    manifests: list[dict[str, Any]] = []
    for arch in arches:
        raw_m = json.dumps(
            {
                "schemaVersion": 2,
                "mediaType": MEDIA_TYPE_MANIFEST,
                "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": "sha256:" + "0" * 64},
                "layers": [],
                "annotations": {"arch": arch},
            },
            sort_keys=True,
        ).encode("utf-8")
        digest = sha256_digest(raw_m)
        platform_manifests[digest] = raw_m
        manifests.append(
            {
                "mediaType": MEDIA_TYPE_MANIFEST,
                "digest": digest,
                "size": len(raw_m),
                "platform": {"os": "linux", "architecture": arch},
            }
        )
    raw_index = json.dumps(
        {"schemaVersion": 2, "mediaType": MEDIA_TYPE_INDEX, "manifests": manifests},
        sort_keys=True,
    ).encode("utf-8")
    return raw_index, sha256_digest(raw_index), platform_manifests


class MiniHTTPServer:
    """Минимальный локальный HTTP-сервер с пользовательским обработчиком."""

    def __init__(self, handler_fn: Any) -> None:
        self.requests: list[tuple[str, str, dict[str, str]]] = []
        self._lock = threading.Lock()
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0"

            def log_message(self, format: str, *args: Any) -> None:
                return

            def _dispatch(self, method: str) -> None:
                headers_lower = {k.lower(): v for k, v in self.headers.items()}
                length = int(self.headers.get("Content-Length") or 0)
                body = self.rfile.read(length) if length > 0 else b""
                with parent._lock:
                    parent.requests.append((method, self.path, headers_lower))
                    status, resp_headers, resp_body = handler_fn(method, self.path, headers_lower, body)
                self.send_response(status)
                for k, v in resp_headers.items():
                    self.send_header(k, v)
                self.send_header("Content-Length", str(len(resp_body)))
                self.end_headers()
                if resp_body:
                    self.wfile.write(resp_body)

            def do_GET(self) -> None:
                self._dispatch("GET")

            def do_PUT(self) -> None:
                self._dispatch("PUT")

            def do_POST(self) -> None:
                self._dispatch("POST")

            def do_PATCH(self) -> None:
                self._dispatch("PATCH")

            def do_DELETE(self) -> None:
                self._dispatch("DELETE")

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def close(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)


class CatchingEdgeCaseTests(unittest.TestCase):
    """Красные catching-тесты, фиксирующие реальные дефекты в scripts/publish-release.py."""

    def test_verify_release_assets_rejects_asset_without_download_url(self) -> None:
        # Класс 2: verify_release_assets не должен тихо пропускать проверку содержимого ассета без URL.
        with tempfile.TemporaryDirectory(prefix="edge-kit-") as tmp:
            kit = make_local_kit(Path(tmp))
            client = MOD.GitHubClient(
                "https://api.example.invalid",
                GITHUB_REPO,
                SECRET_TOKEN,
                [SECRET_TOKEN],
                TAG,
                MERGE_SHA,
            )
            rel = {
                "id": 1,
                "draft": False,
                "assets": [
                    {
                        "id": idx + 1,
                        "name": name,
                        "state": "uploaded",
                        "size": local.size,
                    }
                    for idx, (name, local) in enumerate(sorted(kit.files.items()))
                ],
            }
            with self.assertRaises(MOD.PublishError):
                MOD.verify_release_assets(client, rel, kit, published=True)

    def test_promote_registry_index_checks_platforms_before_putting_tag(self) -> None:
        # Класс 1/2: при отсутствии манифеста одной из платформ PUT версионного тега не должен выполняться.
        raw_index, index_digest, platform_manifests = make_index(("amd64", "arm64"))
        missing_digest = next(
            d for d, raw in platform_manifests.items() if b'"arm64"' in raw
        )
        puts: list[str] = []

        def handle(method: str, path: str, headers: dict[str, str], body: bytes) -> tuple[int, dict[str, str], bytes]:
            prefix = f"/v2/{IMAGE_REPO}/manifests/"
            ref = path[len(prefix):] if path.startswith(prefix) else ""
            if method == "GET":
                if ref == index_digest:
                    return 200, {"Content-Type": MEDIA_TYPE_INDEX, "Docker-Content-Digest": index_digest}, raw_index
                if ref == TAG and TAG in puts:
                    return 200, {"Content-Type": MEDIA_TYPE_INDEX, "Docker-Content-Digest": index_digest}, raw_index
                if ref == missing_digest:
                    return 404, {"Content-Type": "application/json"}, b'{"errors":[{"code":"MANIFEST_UNKNOWN"}]}'
                if ref in platform_manifests:
                    return 200, {"Content-Type": MEDIA_TYPE_MANIFEST, "Docker-Content-Digest": ref}, platform_manifests[ref]
                return 404, {"Content-Type": "application/json"}, b'{"errors":[{"code":"MANIFEST_UNKNOWN"}]}'
            if method == "PUT":
                puts.append(ref)
                return 201, {"Docker-Content-Digest": sha256_digest(body)}, b"{}"
            return 405, {}, b""

        srv = MiniHTTPServer(handle)
        try:
            with self.assertRaises(MOD.PublishError):
                MOD.promote_registry_index(
                    srv.base_url,
                    IMAGE,
                    IMAGE_REPO,
                    TAG,
                    index_digest,
                    SECRET_TOKEN,
                    [SECRET_TOKEN],
                )
            self.assertEqual(
                puts,
                [],
                msg="PUT версионного тега в GHCR выполнен до проверки доступности манифестов обеих платформ",
            )
        finally:
            srv.close()

    def test_download_asset_rejects_https_to_http_downgrade_without_sending_token(self) -> None:
        # Класс 2: download_asset при https API не должен отправлять Authorization по открытому http.
        srv = MiniHTTPServer(lambda m, p, h, b: (200, {}, b"leaked"))
        try:
            client = MOD.GitHubClient(
                "https://api.example.invalid",
                GITHUB_REPO,
                SECRET_TOKEN,
                [SECRET_TOKEN],
                TAG,
                MERGE_SHA,
            )
            asset = {
                "id": 42,
                "name": "SHA256SUMS",
                "url": f"{srv.base_url}/repos/{GITHUB_REPO}/releases/assets/42",
            }
            with self.assertRaises(MOD.PublishError):
                MOD.download_asset(client, asset)
            self.assertEqual(
                srv.requests,
                [],
                msg="Токен Authorization был отправлен по незашифрованному HTTP при downgrade",
            )
        finally:
            srv.close()

    def test_list_releases_rejects_cross_origin_next_link_without_sending_token(self) -> None:
        # Класс 2: пагинация Link rel="next" не должна отправлять Authorization на чужой origin.
        foreign_srv = MiniHTTPServer(lambda m, p, h, b: (200, {"Content-Type": "application/json"}, b"[]"))
        api_srv = MiniHTTPServer(
            lambda m, p, h, b: (
                200,
                {
                    "Content-Type": "application/json",
                    "Link": f'<{foreign_srv.base_url}/steal-token?page=2>; rel="next"',
                },
                b"[]",
            )
        )
        try:
            client = MOD.GitHubClient(
                api_srv.base_url,
                GITHUB_REPO,
                SECRET_TOKEN,
                [SECRET_TOKEN],
                TAG,
                MERGE_SHA,
            )
            with self.assertRaises(MOD.PublishError):
                MOD.list_releases(client)
            leaked = [
                h.get("authorization")
                for _, _, h in foreign_srv.requests
                if h.get("authorization")
            ]
            self.assertEqual(
                leaked,
                [],
                msg="Токен Authorization отправлен на чужой origin по заголовку Link",
            )
        finally:
            api_srv.close()
            foreign_srv.close()

    def test_parse_next_link_ignores_prefix_rel_value(self) -> None:
        # Класс 1: rel="next-page" не должен ложно матчиться как rel="next".
        header = (
            '<https://api.example.invalid/wrong?page=2>; rel="next-page", '
            '<https://api.example.invalid/right?page=2>; rel="next"'
        )
        self.assertEqual(MOD.parse_next_link(header), "https://api.example.invalid/right?page=2")
        self.assertIsNone(MOD.parse_next_link('<https://api.example.invalid/wrong?page=2>; rel="next-page"'))

    def test_resolve_release_state_prefers_published_over_draft_for_same_tag(self) -> None:
        # Класс 2: при наличии published и draft в списке релизов нельзя выбирать draft для повторной публикации.
        releases_payload = json.dumps(
            [
                {"id": 10, "tag_name": TAG, "draft": True, "body": "draft"},
                {"id": 11, "tag_name": TAG, "draft": False, "body": "published"},
            ]
        ).encode("utf-8")

        def handle(method: str, path: str, headers: dict[str, str], body: bytes) -> tuple[int, dict[str, str], bytes]:
            parsed = urlparse(path)
            if parsed.path.endswith(f"/releases/tags/{TAG}"):
                return 404, {"Content-Type": "application/json"}, b'{"message":"Not Found"}'
            if parsed.path.endswith("/releases"):
                return 200, {"Content-Type": "application/json"}, releases_payload
            return 404, {}, b""

        srv = MiniHTTPServer(handle)
        try:
            client = MOD.GitHubClient(
                srv.base_url,
                GITHUB_REPO,
                SECRET_TOKEN,
                [SECRET_TOKEN],
                TAG,
                MERGE_SHA,
            )
            state = MOD.resolve_release_state(client)
            self.assertIsNotNone(state)
            assert state is not None
            self.assertEqual(state[0], "published")
            self.assertEqual(state[1]["id"], 11)
        finally:
            srv.close()

    def test_publish_draft_release_rejects_missing_draft_flag_in_response(self) -> None:
        # Класс 1: publish_draft_release должен требовать явного draft=False в ответе PATCH.
        srv = MiniHTTPServer(
            lambda m, p, h, b: (
                200,
                {"Content-Type": "application/json"},
                json.dumps({"id": 77, "tag_name": TAG, "html_url": "https://github.com/o/r/releases/tag/v0.2.0"}).encode("utf-8"),
            )
        )
        try:
            client = MOD.GitHubClient(
                srv.base_url,
                GITHUB_REPO,
                SECRET_TOKEN,
                [SECRET_TOKEN],
                TAG,
                MERGE_SHA,
            )
            with self.assertRaises(MOD.PublishError):
                MOD.publish_draft_release(client, 77, "body")
        finally:
            srv.close()

    def test_failure_summary_sanitizes_secret_inside_invalid_tag(self) -> None:
        # Класс 2: секрет из GH_TOKEN не должен утекать в GITHUB_STEP_SUMMARY через невалидный --tag.
        with tempfile.TemporaryDirectory(prefix="edge-summary-") as tmp:
            root = Path(tmp)
            kit = make_local_kit(root)
            summary_path = root / "summary.md"
            old_gh = os.environ.get("GH_TOKEN")
            os.environ["GH_TOKEN"] = SECRET_TOKEN
            try:
                rc = MOD.main(
                    [
                        "--tag",
                        f"bad-{SECRET_TOKEN}",
                        "--merge-sha",
                        MERGE_SHA,
                        "--parent1-sha",
                        PARENT1_SHA,
                        "--parent2-sha",
                        PARENT2_SHA,
                        "--digest",
                        "sha256:" + "a" * 64,
                        "--archives-dir",
                        str(root / "kit"),
                        "--release-notes-file",
                        str(root / "release-notes.md"),
                        "--summary-output",
                        str(summary_path),
                    ]
                )
            finally:
                if old_gh is None:
                    os.environ.pop("GH_TOKEN", None)
                else:
                    os.environ["GH_TOKEN"] = old_gh
            self.assertEqual(rc, 1)
            summary_text = summary_path.read_text(encoding="utf-8")
            self.assertNotIn(SECRET_TOKEN, summary_text)


class MutationKillerTests(unittest.TestCase):
    """Минимальные тесты, убивающие выживших неэквивалентных мутантов M1–M8."""

    def test_mutation_m1_check_digest_header_rejects_mismatch(self) -> None:
        expected = "sha256:" + "a" * 64
        wrong = "sha256:" + "b" * 64
        with self.assertRaises(MOD.PublishError):
            MOD.check_digest_header({"docker-content-digest": wrong}, expected, "test")

    def test_mutation_m2_parse_index_manifest_rejects_conflicting_platform_digest(self) -> None:
        payload = {
            "schemaVersion": 2,
            "mediaType": MEDIA_TYPE_INDEX,
            "manifests": [
                {"digest": "sha256:" + "1" * 64, "platform": {"os": "linux", "architecture": "amd64"}},
                {"digest": "sha256:" + "2" * 64, "platform": {"os": "linux", "architecture": "amd64"}},
                {"digest": "sha256:" + "3" * 64, "platform": {"os": "linux", "architecture": "arm64"}},
            ],
        }
        raw = json.dumps(payload).encode("utf-8")
        with self.assertRaises(MOD.PublishError):
            MOD.parse_index_manifest(raw, sha256_digest(raw), "conflict")

    def test_mutation_m3_validate_local_kit_rejects_duplicate_sha256sums_entry(self) -> None:
        with tempfile.TemporaryDirectory(prefix="edge-dup-") as tmp:
            root = Path(tmp)
            make_local_kit(root)
            sums_path = root / "kit" / "SHA256SUMS"
            lines = sums_path.read_text(encoding="utf-8").splitlines()
            lines[1] = lines[0]
            sums_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
            with self.assertRaises(MOD.PublishError) as ctx:
                MOD.validate_local_kit(root / "kit", root / "release-notes.md", TAG)
            self.assertIn("Дублирующаяся", ctx.exception.safe_message)

    def test_mutation_m4_exchange_registry_token_rejects_https_to_http_downgrade(self) -> None:
        srv = MiniHTTPServer(
            lambda m, p, h, b: (200, {"Content-Type": "application/json"}, b'{"token":"tok"}')
        )
        try:
            with self.assertRaises(MOD.PublishError) as ctx:
                MOD.exchange_registry_token(
                    f'Bearer realm="{srv.base_url}/token",service="ghcr.io"',
                    SECRET_TOKEN,
                    [SECRET_TOKEN],
                    stage=MOD.STAGE_GHCR,
                    ghcr_scheme="https",
                )
            self.assertIn("https на http", ctx.exception.safe_message)
            self.assertEqual(srv.requests, [])
        finally:
            srv.close()

    def test_mutation_m5_upload_asset_rejects_https_to_http_downgrade(self) -> None:
        srv = MiniHTTPServer(lambda m, p, h, b: (201, {"Content-Type": "application/json"}, b"{}"))
        try:
            with tempfile.TemporaryDirectory(prefix="edge-up-") as tmp:
                kit = make_local_kit(Path(tmp))
                local = kit.files["SHA256SUMS"]
                client = MOD.GitHubClient(
                    "https://api.example.invalid",
                    GITHUB_REPO,
                    SECRET_TOKEN,
                    [SECRET_TOKEN],
                    TAG,
                    MERGE_SHA,
                )
                with self.assertRaises(MOD.PublishError) as ctx:
                    MOD.upload_asset(client, f"{srv.base_url}/assets{{?name,label}}", local)
                self.assertIn("https на http", ctx.exception.safe_message)
                self.assertEqual(srv.requests, [])
        finally:
            srv.close()

    def test_mutation_m6_upload_asset_rejects_local_file_modified_after_validation(self) -> None:
        with tempfile.TemporaryDirectory(prefix="edge-toctou-") as tmp:
            kit = make_local_kit(Path(tmp))
            local = kit.files["SHA256SUMS"]
            original = local.path.read_bytes()
            local.path.write_bytes(bytes([original[0] ^ 0xFF]) + original[1:])
            client = MOD.GitHubClient(
                "http://127.0.0.1:1",
                GITHUB_REPO,
                SECRET_TOKEN,
                [SECRET_TOKEN],
                TAG,
                MERGE_SHA,
            )
            with self.assertRaises(MOD.PublishError) as ctx:
                MOD.upload_asset(client, "http://127.0.0.1:1/assets{?name,label}", local)
            self.assertIn("изменился", ctx.exception.safe_message)

    def test_mutation_m7_list_releases_rejects_pagination_cycle(self) -> None:
        srv_box: list[MiniHTTPServer] = []

        def handle(method: str, path: str, headers: dict[str, str], body: bytes) -> tuple[int, dict[str, str], bytes]:
            self_url = f"{srv_box[0].base_url}{path}"
            return (
                200,
                {"Content-Type": "application/json", "Link": f'<{self_url}>; rel="next"'},
                b"[]",
            )

        srv = MiniHTTPServer(handle)
        srv_box.append(srv)
        try:
            client = MOD.GitHubClient(
                srv.base_url,
                GITHUB_REPO,
                SECRET_TOKEN,
                [SECRET_TOKEN],
                TAG,
                MERGE_SHA,
            )
            with self.assertRaises(MOD.PublishError) as ctx:
                MOD.list_releases(client)
            self.assertIn("цикл", ctx.exception.safe_message.lower())
        finally:
            srv.close()

    def test_mutation_m8_ensure_draft_fields_rejects_draft_turned_published(self) -> None:
        srv = MiniHTTPServer(
            lambda m, p, h, b: (
                200,
                {"Content-Type": "application/json"},
                json.dumps({"id": 55, "draft": False, "name": TAG, "body": "new", "target_commitish": MERGE_SHA}).encode("utf-8"),
            )
        )
        try:
            client = MOD.GitHubClient(
                srv.base_url,
                GITHUB_REPO,
                SECRET_TOKEN,
                [SECRET_TOKEN],
                TAG,
                MERGE_SHA,
            )
            draft = {"id": 55, "draft": True, "name": "old", "body": "old", "target_commitish": "old"}
            with self.assertRaises(MOD.PublishError) as ctx:
                MOD.ensure_draft_fields(client, draft, "new")
            self.assertIn("черновиком", ctx.exception.safe_message)
        finally:
            srv.close()


class PropertyTests(unittest.TestCase):
    """Детерминированные property-based тесты (без внешних зависимостей)."""

    def test_pbt_normalize_image_and_repo_is_idempotent(self) -> None:
        rng = random.Random(20270102)
        alphabet = string.ascii_letters + string.digits
        for _ in range(100):
            host = f"Reg{rng.randint(1, 9)}.Example.IO"
            if rng.random() < 0.5:
                host += f":{rng.randint(1, 65535)}"
            seg1 = "".join(rng.choices(alphabet, k=rng.randint(2, 10)))
            seg2 = "".join(rng.choices(alphabet, k=rng.randint(2, 10)))
            raw = f"  {host}/{seg1}/{seg2}  "
            norm_img, repo_path = MOD.normalize_image_and_repo(raw)
            norm_img2, repo_path2 = MOD.normalize_image_and_repo(norm_img)
            self.assertEqual((norm_img, repo_path), (norm_img2, repo_path2))
            self.assertEqual(norm_img, norm_img.lower())
            self.assertTrue(norm_img.endswith(f"/{repo_path}"))

    def test_pbt_sanitize_text_never_leaves_nonempty_secrets(self) -> None:
        rng = random.Random(20270103)
        chars = string.ascii_letters + string.digits + "_-"
        for _ in range(100):
            secrets = ["".join(rng.choices(chars, k=rng.randint(10, 24))) for _ in range(rng.randint(1, 4))]
            text = " / ".join(secrets) + " tail " + secrets[0]
            cleaned = MOD.sanitize_text(text, secrets)
            for secret in secrets:
                self.assertNotIn(secret, cleaned)


if __name__ == "__main__":
    unittest.main()
