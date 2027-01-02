#!/usr/bin/env python3
"""Catching-, property-based и mutant-killer тесты для scripts/verify-release-tag.py."""

from __future__ import annotations

import hashlib
import http.server
import importlib.util
import json
import os
import random
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "verify-release-tag.py"

SPEC = importlib.util.spec_from_file_location("verify_release_tag", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
MOD = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = MOD
SPEC.loader.exec_module(MOD)


AMD64_DIGEST = "sha256:" + "a" * 64
ARM64_DIGEST = "sha256:" + "b" * 64
INDEX_DIGEST = "sha256:" + "c" * 64


def _serve_once(handler_cls: type[http.server.BaseHTTPRequestHandler]) -> tuple[http.server.ThreadingHTTPServer, threading.Thread, int]:
    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler_cls)
    port = httpd.server_address[1]
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()
    return httpd, thread, port


def _stop_server(httpd: http.server.ThreadingHTTPServer, thread: threading.Thread) -> None:
    httpd.shutdown()
    httpd.server_close()
    thread.join(timeout=5)


def _git(repo: Path, *args: str) -> str:
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(
        {
            "LANG": "C.UTF-8",
            "LC_ALL": "C.UTF-8",
            "TZ": "UTC",
            "GIT_AUTHOR_NAME": "Test",
            "GIT_AUTHOR_EMAIL": "test@example.invalid",
            "GIT_COMMITTER_NAME": "Test",
            "GIT_COMMITTER_EMAIL": "test@example.invalid",
        }
    )
    proc = subprocess.run(["git", "-C", str(repo), *args], env=env, text=True, capture_output=True, check=True)
    return proc.stdout.strip()


class EdgeCaseCatchingTests(unittest.TestCase):
    """Красные catching-тесты на реальные дефекты контрактов и инвариантов."""

    def test_extract_image_repo_rejects_dot_path_traversal_segments(self) -> None:
        """Путь репозитория OCI не должен принимать сегменты '.' и '..' (path traversal в URL GHCR)."""
        for bad_image in (
            "ghcr.io/../other",
            "ghcr.io/org/..",
            "ghcr.io/./repo",
            "ghcr.io/org/.",
        ):
            with self.subTest(image=bad_image):
                with self.assertRaises(MOD.VerificationError):
                    MOD.extract_image_repo(bad_image)

    def test_parse_bearer_challenge_ignores_trailing_second_scheme_realm(self) -> None:
        """RFC 7235: второй challenge (Basic realm=...) не должен перезаписывать realm от Bearer."""
        header = (
            'Bearer realm="https://ghcr.io/token", service="ghcr.io", '
            'scope="repository:org/repo:pull", Basic realm="https://attacker.invalid/steal"'
        )
        realm, params = MOD.parse_bearer_challenge(header)
        self.assertEqual(realm, "https://ghcr.io/token")
        self.assertEqual(params.get("service"), "ghcr.io")

    def test_extract_ci_digests_matches_mixed_case_image_like_extract_image_repo(self) -> None:
        """extract_image_repo нормализует регистр образа, и extract_ci_digests должен находить lowercase-образ в логах."""
        mixed_image = "ghcr.io/fUS1ONd/modem-sms-forwarder"
        self.assertEqual(MOD.extract_image_repo(mixed_image), "fus1ond/modem-sms-forwarder")
        log_text = f"Индекс ghcr.io/fus1ond/modem-sms-forwarder@{INDEX_DIGEST}\n"
        digests = MOD.extract_ci_digests(log_text, mixed_image)
        self.assertEqual(digests, [INDEX_DIGEST])

    def test_extract_ci_digests_prefers_exact_image_digest_over_generic_digest_eq(self) -> None:
        """Посторонний digest=... (слой/платформа) не должен перебивать явную ссылку image@sha256:..."""
        image = "ghcr.io/example-org/modem-sms-forwarder"
        log_text = (
            f'level=info msg="copying platform manifest" digest={AMD64_DIGEST}\n'
            f"published {image}@{INDEX_DIGEST}\n"
        )
        digests = MOD.extract_ci_digests(log_text, image)
        self.assertEqual(digests, [INDEX_DIGEST])

    def test_verify_ci_publication_rejects_run_when_second_matching_platform_job_failed(self) -> None:
        """Если в прогоне два задания под linux/amd64 и второе упало, прогон нельзя считать успешным."""
        parent2_sha = "1" * 40
        image = "ghcr.io/example-org/modem-sms-forwarder"
        github_repo = "example-org/modem-sms-forwarder"

        runs_payload = {
            "workflow_runs": [
                {
                    "id": 5001,
                    "head_sha": parent2_sha,
                    "head_branch": "dev",
                    "event": "push",
                    "status": "completed",
                    "conclusion": "success",
                    "path": ".github/workflows/ci.yml",
                    "run_attempt": 1,
                }
            ]
        }
        jobs_payload = {
            "jobs": [
                {"id": 1, "name": "check", "status": "completed", "conclusion": "success"},
                {"id": 2, "name": "linux/amd64 (нативно)", "status": "completed", "conclusion": "success"},
                {"id": 3, "name": "linux/amd64 (доп)", "status": "completed", "conclusion": "failure"},
                {"id": 4, "name": "linux/arm64 (эмуляция QEMU)", "status": "completed", "conclusion": "success"},
                {"id": 5, "name": "publish", "status": "completed", "conclusion": "success"},
            ]
        }
        logs_body = f"Индекс {image}@{INDEX_DIGEST}\n"

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_GET(self) -> None:
                path = urlparse(self.path).path
                if path.endswith("/actions/runs"):
                    raw = json.dumps(runs_payload).encode("utf-8")
                elif path.endswith("/jobs"):
                    raw = json.dumps(jobs_payload).encode("utf-8")
                elif path.endswith("/logs"):
                    raw = logs_body.encode("utf-8")
                else:
                    self.send_response(404)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        httpd, thread, port = _serve_once(Handler)
        try:
            with self.assertRaises(MOD.VerificationError):
                MOD.verify_ci_publication(
                    f"http://127.0.0.1:{port}",
                    github_repo,
                    parent2_sha,
                    ".github/workflows/ci.yml",
                    image,
                    INDEX_DIGEST,
                    None,
                    [],
                )
        finally:
            _stop_server(httpd, thread)


class MutantKillerTests(unittest.TestCase):
    """Минимальные тесты, убивающие выживших неэквивалентных мутантов (M1–M7)."""

    def test_m1_cross_origin_redirect_strips_authorization_header(self) -> None:
        """M1: при редиректе на другой origin (порт) заголовок Authorization должен сбрасываться."""
        received_target_headers: list[dict[str, str]] = []

        class TargetHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_GET(self) -> None:
                received_target_headers.append({k.lower(): v for k, v in self.headers.items()})
                self.send_response(200)
                self.send_header("Content-Length", "2")
                self.end_headers()
                self.wfile.write(b"ok")

        target_srv, target_thread, target_port = _serve_once(TargetHandler)

        class SourceHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_GET(self) -> None:
                self.send_response(302)
                self.send_header("Location", f"http://127.0.0.1:{target_port}/blob")
                self.end_headers()

        source_srv, source_thread, source_port = _serve_once(SourceHandler)
        try:
            status, _, body = MOD.http_get(
                f"http://127.0.0.1:{source_port}/logs",
                {"Authorization": "Bearer secret_token_xyz"},
                stage="CI",
                secrets=["secret_token_xyz"],
            )
            self.assertEqual(status, 200)
            self.assertEqual(body, b"ok")
            self.assertNotIn("authorization", received_target_headers[0])
        finally:
            _stop_server(source_srv, source_thread)
            _stop_server(target_srv, target_thread)

    def test_m2_fetch_ghcr_rejects_dev_and_non_sha7_tags(self) -> None:
        """M2: fetch_and_verify_ghcr_index запрещает запрос по тегу dev или отличному от sha-<7>."""
        payload = {
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": AMD64_DIGEST,
                    "size": 100,
                    "platform": {"os": "linux", "architecture": "amd64"},
                },
                {
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": ARM64_DIGEST,
                    "size": 100,
                    "platform": {"os": "linux", "architecture": "arm64"},
                },
            ],
        }
        raw = json.dumps(payload).encode("utf-8")
        hdr_digest = "sha256:" + hashlib.sha256(raw).hexdigest()

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_GET(self) -> None:
                self.send_response(200)
                self.send_header("Docker-Content-Digest", hdr_digest)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        httpd, thread, port = _serve_once(Handler)
        try:
            for forbidden_tag in ("dev", "latest", "sha-123456", "sha-12345678", "v0.2.0"):
                with self.subTest(sha_tag=forbidden_tag):
                    with self.assertRaises(MOD.VerificationError):
                        MOD.fetch_and_verify_ghcr_index(
                            f"http://127.0.0.1:{port}",
                            "ghcr.io/example-org/modem-sms-forwarder",
                            forbidden_tag,
                            None,
                            [],
                        )
        finally:
            _stop_server(httpd, thread)

    def test_m3_fetch_ghcr_rejects_invalid_platform_digest_in_index(self) -> None:
        """M3: невалидный digest у платформы в OCI-индексе должен отклоняться."""
        payload = {
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": "sha256:not-a-valid-digest",
                    "size": 100,
                    "platform": {"os": "linux", "architecture": "amd64"},
                },
                {
                    "mediaType": "application/vnd.oci.image.manifest.v1+json",
                    "digest": ARM64_DIGEST,
                    "size": 100,
                    "platform": {"os": "linux", "architecture": "arm64"},
                },
            ],
        }
        raw = json.dumps(payload).encode("utf-8")
        hdr_digest = "sha256:" + hashlib.sha256(raw).hexdigest()

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_GET(self) -> None:
                self.send_response(200)
                self.send_header("Docker-Content-Digest", hdr_digest)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        httpd, thread, port = _serve_once(Handler)
        try:
            with self.assertRaises(MOD.VerificationError):
                MOD.fetch_and_verify_ghcr_index(
                    f"http://127.0.0.1:{port}",
                    "ghcr.io/example-org/modem-sms-forwarder",
                    "sha-1234567",
                    None,
                    [],
                )
        finally:
            _stop_server(httpd, thread)

    def test_m4_m5_verify_ci_rejects_non_push_event_and_wrong_workflow_path(self) -> None:
        """M4/M5: verify_ci_publication должен отклонять прогоны с event != push или другим workflow path."""
        parent2_sha = "2" * 40
        image = "ghcr.io/example-org/modem-sms-forwarder"
        github_repo = "example-org/modem-sms-forwarder"

        for case, overrides in (
            ("wrong_event", {"event": "workflow_dispatch"}),
            ("wrong_path", {"path": ".github/workflows/other.yml"}),
        ):
            with self.subTest(case=case):
                run_obj = {
                    "id": 7001,
                    "head_sha": parent2_sha,
                    "head_branch": "dev",
                    "event": "push",
                    "status": "completed",
                    "conclusion": "success",
                    "path": ".github/workflows/ci.yml",
                    "run_attempt": 1,
                    **overrides,
                }
                jobs_payload = {
                    "jobs": [
                        {"id": 1, "name": "check", "status": "completed", "conclusion": "success"},
                        {"id": 2, "name": "linux/amd64 (нативно)", "status": "completed", "conclusion": "success"},
                        {"id": 3, "name": "linux/arm64 (эмуляция QEMU)", "status": "completed", "conclusion": "success"},
                        {"id": 4, "name": "publish", "status": "completed", "conclusion": "success"},
                    ]
                }

                class Handler(http.server.BaseHTTPRequestHandler):
                    def log_message(self, format: str, *args: Any) -> None:
                        return

                    def do_GET(self) -> None:
                        path = urlparse(self.path).path
                        if path.endswith("/actions/runs"):
                            raw = json.dumps({"workflow_runs": [run_obj]}).encode("utf-8")
                        elif path.endswith("/jobs"):
                            raw = json.dumps(jobs_payload).encode("utf-8")
                        elif path.endswith("/logs"):
                            raw = f"Индекс {image}@{INDEX_DIGEST}\n".encode("utf-8")
                        else:
                            self.send_response(404)
                            self.end_headers()
                            return
                        self.send_response(200)
                        self.send_header("Content-Length", str(len(raw)))
                        self.end_headers()
                        self.wfile.write(raw)

                httpd, thread, port = _serve_once(Handler)
                try:
                    with self.assertRaises(MOD.VerificationError):
                        MOD.verify_ci_publication(
                            f"http://127.0.0.1:{port}",
                            github_repo,
                            parent2_sha,
                            ".github/workflows/ci.yml",
                            image,
                            INDEX_DIGEST,
                            None,
                            [],
                        )
                finally:
                    _stop_server(httpd, thread)

    def test_m6_check_git_topology_rejects_octopus_merge(self) -> None:
        """M6: merge-коммит с 3 родителями (octopus merge) должен отклоняться даже при совпадении дерева с parent2."""
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            repo.mkdir()
            _git(repo, "init", "-b", "main")
            (repo / "base.txt").write_text("base\n", encoding="utf-8")
            _git(repo, "add", "base.txt")
            _git(repo, "commit", "-m", "feat: base")

            _git(repo, "checkout", "-b", "dev")
            (repo / "dev.txt").write_text("dev\n", encoding="utf-8")
            _git(repo, "add", "dev.txt")
            _git(repo, "commit", "-m", "feat: dev")

            _git(repo, "checkout", "-b", "side", "main")
            _git(repo, "commit", "--allow-empty", "-m", "chore: empty side")

            _git(repo, "checkout", "main")
            _git(repo, "merge", "--no-ff", "dev", "side", "-m", "Octopus merge")
            _git(repo, "tag", "-a", "v0.2.0", "-m", "v0.2.0")

            with self.assertRaises(MOD.VerificationError):
                MOD.check_git_topology(repo, "v0.2.0", "refs/heads/main")

    def test_m7_write_github_output_rejects_newlines_and_bad_keys(self) -> None:
        """M7: write_github_output запрещает переводы строк в значениях и некорректные ключи."""
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "gh_out"
            for bad_val in ("abc\ndef", "abc\rdef", "a\r\nb"):
                with self.subTest(val=bad_val):
                    with self.assertRaises(MOD.VerificationError):
                        MOD.write_github_output(out, {"digest": bad_val})
            for bad_key in ("UPPER", "bad-key", "key=val", ""):
                with self.subTest(key=bad_key):
                    with self.assertRaises(MOD.VerificationError):
                        MOD.write_github_output(out, {bad_key: "ok"})


class PropertyBasedTests(unittest.TestCase):
    """Параметризованные (property-based) тесты на чистом unittest без внешних зависимостей."""

    def test_property_sanitize_text_never_leaks_any_secret(self) -> None:
        """Свойство: после sanitize_text ни один непустой секрет не встречается в результате."""
        rng = random.Random(42)
        alphabet = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-:/."
        for _ in range(100):
            secrets = [
                "".join(rng.choices(alphabet, k=rng.randint(8, 24)))
                for _ in range(rng.randint(1, 4))
            ]
            chunks = ["".join(rng.choices(alphabet + " \n", k=rng.randint(0, 20))) for _ in range(5)]
            raw = secrets[0].join(chunks) + " " + " ".join(secrets)
            sanitized = MOD.sanitize_text(raw, secrets)
            for secret in secrets:
                self.assertNotIn(secret, sanitized)

    def test_property_parse_bearer_challenge_roundtrip_valid_params(self) -> None:
        """Свойство: любой корректный Bearer-заголовок с realm/service/scope разбирается точно."""
        rng = random.Random(1337)
        for _ in range(80):
            host = f"registry-{rng.randint(1, 999)}.example.invalid"
            path = f"/v{rng.randint(1, 3)}/token"
            realm = f"https://{host}{path}"
            service = f"ghcr-{rng.randint(1, 99)}.io"
            scope = f"repository:org{rng.randint(1, 9)}/app{rng.randint(1, 9)}:pull"
            sep = rng.choice([",", ", ", " , "])
            header = f'Bearer realm="{realm}"{sep}service="{service}"{sep}scope="{scope}"'
            parsed_realm, params = MOD.parse_bearer_challenge(header)
            self.assertEqual(parsed_realm, realm)
            self.assertEqual(params["service"], service)
            self.assertEqual(params["scope"], scope)

    def test_property_extract_image_repo_never_allows_tag_or_digest_or_scheme(self) -> None:
        """Свойство: extract_image_repo отклоняет теги, @digest, схемы и пути без слэша."""
        rng = random.Random(77)
        for _ in range(60):
            org = f"org{rng.randint(1, 50)}"
            repo = f"repo{rng.randint(1, 50)}"
            tag = f"v{rng.randint(0, 9)}.{rng.randint(0, 9)}.{rng.randint(0, 9)}"
            for bad in (
                f"ghcr.io/{org}/{repo}:{tag}",
                f"ghcr.io/{org}/{repo}@{INDEX_DIGEST}",
                f"https://ghcr.io/{org}/{repo}",
                f"{repo}",
            ):
                with self.assertRaises(MOD.VerificationError):
                    MOD.extract_image_repo(bad)


if __name__ == "__main__":
    unittest.main()
