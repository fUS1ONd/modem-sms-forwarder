#!/usr/bin/env python3
"""Модульные и интеграционные тесты проверки релизного тега и выбора образа GHCR."""

from __future__ import annotations

import hashlib
import http.server
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, urlparse

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT_PATH = REPO_ROOT / "scripts" / "verify-release-tag.py"
CHANGELOG_SCRIPT = REPO_ROOT / "scripts" / "generate-changelog.py"
CLIFF_TOML = REPO_ROOT / "cliff.toml"
REPO_URL = "https://github.com/example-org/modem-sms-forwarder"
GITHUB_REPO = "example-org/modem-sms-forwarder"
IMAGE_NAME = "ghcr.io/example-org/modem-sms-forwarder"
IMAGE_REPO = "example-org/modem-sms-forwarder"
SECRET_TOKEN = "ghp_SyntheticSuperSecretTokenValue123456"
REGISTRY_TOKEN = "registry_SyntheticBearerToken987654"


def clean_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.pop("GH_TOKEN", None)
    env.pop("GITHUB_TOKEN", None)
    env.pop("GITHUB_OUTPUT", None)
    env.pop("GITHUB_STEP_SUMMARY", None)
    env["LANG"] = "C.UTF-8"
    env["LC_ALL"] = "C.UTF-8"
    env["TZ"] = "UTC"
    if extra:
        env.update(extra)
    return env


def git(repo: Path, *args: str, ts: int | None = None) -> str:
    env = clean_env()
    env["GIT_AUTHOR_NAME"] = "Test Maintainer"
    env["GIT_AUTHOR_EMAIL"] = "maintainer@example.invalid"
    env["GIT_COMMITTER_NAME"] = "Test Maintainer"
    env["GIT_COMMITTER_EMAIL"] = "maintainer@example.invalid"
    if ts is not None:
        env["GIT_AUTHOR_DATE"] = f"{ts} +0000"
        env["GIT_COMMITTER_DATE"] = f"{ts} +0000"
    proc = subprocess.run(
        ["git", "-C", str(repo), *args],
        env=env,
        text=True,
        capture_output=True,
    )
    if proc.returncode != 0:
        raise AssertionError(
            f"Команда git {' '.join(args)} завершилась с кодом {proc.returncode}:\n"
            f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
        )
    return proc.stdout.strip()


def run_changelog(repo: Path, *, check: bool = False) -> None:
    cmd = [
        sys.executable,
        str(CHANGELOG_SCRIPT),
        "--repo",
        str(repo),
        "--config",
        str(repo / "cliff.toml"),
        "--output",
        str(repo / "CHANGELOG.md"),
        "--repo-url",
        REPO_URL,
    ]
    if check:
        cmd.append("--check")
    proc = subprocess.run(cmd, env=clean_env(), text=True, capture_output=True)
    if proc.returncode != 0:
        raise AssertionError(f"generate-changelog.py завершился с кодом {proc.returncode}: {proc.stderr}")


def write_cargo(repo: Path, version: str) -> None:
    (repo / "Cargo.toml").write_text(
        f'[package]\nname = "modem-sms-forwarder"\nversion = "{version}"\nedition = "2024"\n',
        encoding="utf-8",
    )


def make_oci_index(
    platforms: list[tuple[str, str, str]],
    include_attestation: bool = True,
) -> tuple[bytes, str]:
    manifests: list[dict[str, Any]] = []
    for os_name, arch, digest in platforms:
        manifests.append(
            {
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": digest,
                "size": 1234,
                "platform": {"os": os_name, "architecture": arch},
            }
        )
    if include_attestation:
        manifests.append(
            {
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "digest": "sha256:" + "f" * 64,
                "size": 567,
                "platform": {"os": "unknown", "architecture": "unknown"},
                "annotations": {"vnd.docker.reference.type": "attestation-manifest"},
            }
        )
    payload = {
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": manifests,
    }
    raw = json.dumps(payload, sort_keys=True).encode("utf-8")
    digest = "sha256:" + hashlib.sha256(raw).hexdigest()
    return raw, digest


AMD64_DIGEST = "sha256:" + "a" * 64
ARM64_DIGEST = "sha256:" + "b" * 64


class MockRegistryAndGitHubServer:
    """Локальный HTTP-сервер, имитирующий GHCR (с Bearer exchange) и GitHub Actions API."""

    def __init__(self) -> None:
        self.requests: list[tuple[str, str, dict[str, str]]] = []
        self.require_ghcr_auth = True
        self.manifest_status = 200
        self.manifest_bytes, self.manifest_digest = make_oci_index(
            [("linux", "amd64", AMD64_DIGEST), ("linux", "arm64", ARM64_DIGEST)]
        )
        self.docker_content_digest_override: str | None = None
        self.omit_docker_content_digest = False
        self.token_status = 200
        self.runs_status = 200
        self.runs_payload: dict[str, Any] = {"workflow_runs": []}
        self.jobs_payload: dict[str, Any] = {"jobs": []}
        self.logs_status = 200
        self.logs_body = ""
        self.logs_redirect = False
        self.captured_auth_headers: list[str] = []

        server_ref = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_GET(self) -> None:
                parsed = urlparse(self.path)
                headers_lower = {k.lower(): v for k, v in self.headers.items()}
                server_ref.requests.append(("GET", self.path, headers_lower))
                if "authorization" in headers_lower:
                    server_ref.captured_auth_headers.append(headers_lower["authorization"])

                if parsed.path == "/token":
                    if server_ref.token_status != 200:
                        self.send_response(server_ref.token_status)
                        self.end_headers()
                        self.wfile.write(b'{"error":"unauthorized"}')
                        return
                    body = json.dumps({"token": REGISTRY_TOKEN}).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return

                manifest_prefix = f"/v2/{IMAGE_REPO}/manifests/"
                if parsed.path.startswith(manifest_prefix):
                    if server_ref.require_ghcr_auth:
                        auth = headers_lower.get("authorization", "")
                        if auth != f"Bearer {REGISTRY_TOKEN}":
                            realm = f"http://127.0.0.1:{server_ref.port}/token"
                            self.send_response(401)
                            self.send_header(
                                "WWW-Authenticate",
                                f'Bearer realm="{realm}",service="ghcr.io",scope="repository:{IMAGE_REPO}:pull"',
                            )
                            self.end_headers()
                            self.wfile.write(b'{"errors":[{"code":"UNAUTHORIZED"}]}')
                            return
                    if server_ref.manifest_status != 200:
                        self.send_response(server_ref.manifest_status)
                        self.end_headers()
                        self.wfile.write(b'{"errors":[{"code":"MANIFEST_UNKNOWN"}]}')
                        return
                    self.send_response(200)
                    self.send_header("Content-Type", "application/vnd.oci.image.index.v1+json")
                    if not server_ref.omit_docker_content_digest:
                        hdr_digest = (
                            server_ref.docker_content_digest_override
                            if server_ref.docker_content_digest_override is not None
                            else server_ref.manifest_digest
                        )
                        self.send_header("Docker-Content-Digest", hdr_digest)
                    self.send_header("Content-Length", str(len(server_ref.manifest_bytes)))
                    self.end_headers()
                    self.wfile.write(server_ref.manifest_bytes)
                    return

                if parsed.path == f"/repos/{GITHUB_REPO}/actions/runs":
                    if server_ref.runs_status != 200:
                        self.send_response(server_ref.runs_status)
                        self.end_headers()
                        self.wfile.write(b'{"message":"api error"}')
                        return
                    qs = parse_qs(parsed.query)
                    head_sha = qs.get("head_sha", [None])[0]
                    filtered = [
                        run
                        for run in server_ref.runs_payload.get("workflow_runs", [])
                        if head_sha is None or run.get("head_sha") == head_sha
                    ]
                    body = json.dumps({"workflow_runs": filtered}).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return

                if parsed.path.startswith(f"/repos/{GITHUB_REPO}/actions/runs/") and parsed.path.endswith("/jobs"):
                    body = json.dumps(server_ref.jobs_payload).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return

                if parsed.path.startswith(f"/repos/{GITHUB_REPO}/actions/jobs/") and parsed.path.endswith("/logs"):
                    if server_ref.logs_redirect:
                        self.send_response(302)
                        self.send_header("Location", f"http://127.0.0.1:{server_ref.port}/blob-logs")
                        self.end_headers()
                        return
                    self._send_logs()
                    return

                if parsed.path == "/blob-logs":
                    self._send_logs()
                    return

                self.send_response(404)
                self.end_headers()

            def _send_logs(self) -> None:
                if server_ref.logs_status != 200:
                    self.send_response(server_ref.logs_status)
                    self.end_headers()
                    self.wfile.write(b"logs unavailable")
                    return
                raw = server_ref.logs_body.encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/plain; charset=utf-8")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        self.base_url = f"http://127.0.0.1:{self.port}"
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    def configure_valid_ci(self, parent2_sha: str, digest: str, *, run_id: int = 1001, log_line: str | None = None) -> None:
        self.runs_payload = {
            "workflow_runs": [
                {
                    "id": run_id,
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
        self.jobs_payload = {
            "jobs": [
                {"id": 101, "name": "check", "status": "completed", "conclusion": "success"},
                {"id": 102, "name": "linux/amd64 (нативно)", "status": "completed", "conclusion": "success"},
                {"id": 103, "name": "linux/arm64 (эмуляция QEMU)", "status": "completed", "conclusion": "success"},
                {"id": 104, "name": "publish", "status": "completed", "conclusion": "success"},
            ]
        }
        if log_line is None:
            log_line = f"Индекс {IMAGE_NAME}@{digest}\n"
        self.logs_body = f"2027-01-01T00:00:00Z Начало публикации\n{log_line}2027-01-01T00:00:05Z Готово\n"

    def close(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)


def build_release_repo(root: Path) -> dict[str, str]:
    repo = root / "repo"
    repo.mkdir()
    git(repo, "init", "-b", "main")
    shutil.copy2(CLIFF_TOML, repo / "cliff.toml")
    write_cargo(repo, "0.1.0")
    (repo / "README.md").write_text("# Тест\n", encoding="utf-8")
    git(repo, "add", "cliff.toml", "Cargo.toml", "README.md")
    git(repo, "commit", "-m", "feat: добавить базовый сервис", ts=1700000100)
    run_changelog(repo)
    git(repo, "add", "CHANGELOG.md")
    git(repo, "commit", "-m", "chore: подготовить выпуск v0.1.0", ts=1700000200)
    git(repo, "tag", "-a", "v0.1.0", "-m", "Выпуск v0.1.0", ts=1700000300)
    parent1_sha = git(repo, "rev-parse", "HEAD")

    git(repo, "checkout", "-b", "dev")
    (repo / "README.md").write_text("# Тест v0.2.0\n", encoding="utf-8")
    git(repo, "add", "README.md")
    git(repo, "commit", "-m", "fix: исправить разбор входящего сообщения", ts=1700000400)
    write_cargo(repo, "0.2.0")
    run_changelog(repo)
    git(repo, "add", "Cargo.toml", "CHANGELOG.md")
    git(repo, "commit", "-m", "chore: подготовить выпуск v0.2.0", ts=1700000500)
    parent2_sha = git(repo, "rev-parse", "HEAD")

    git(repo, "checkout", "main")
    git(
        repo,
        "merge",
        "--no-ff",
        "dev",
        "-m",
        "Merge pull request #99 from example-org/dev\n\nchore: продвинуть dev в main для v0.2.0",
        ts=1700000600,
    )
    merge_sha = git(repo, "rev-parse", "HEAD")
    git(repo, "tag", "-a", "v0.2.0", "-m", "Выпуск v0.2.0", ts=1700000700)

    return {
        "repo": str(repo),
        "parent1_sha": parent1_sha,
        "parent2_sha": parent2_sha,
        "merge_sha": merge_sha,
        "sha_tag": f"sha-{parent2_sha[:7]}",
    }


class VerifyReleaseTagTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory(prefix="verify-release-tag-test-")
        self.root = Path(self.tmp.name)
        self.info = build_release_repo(self.root)
        self.repo = Path(self.info["repo"])
        self.server = MockRegistryAndGitHubServer()
        self.server.configure_valid_ci(self.info["parent2_sha"], self.server.manifest_digest)

    def tearDown(self) -> None:
        self.server.close()
        self.tmp.cleanup()

    def run_verifier(
        self,
        tag: str = "v0.2.0",
        extra_args: list[str] | None = None,
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        cmd = [
            sys.executable,
            str(SCRIPT_PATH),
            "--tag",
            tag,
            "--repo",
            str(self.repo),
            "--repo-url",
            REPO_URL,
            "--github-repo",
            GITHUB_REPO,
            "--image",
            IMAGE_NAME,
            "--ghcr-url",
            self.server.base_url,
            "--github-api-url",
            self.server.base_url,
        ]
        if extra_args:
            cmd.extend(extra_args)
        return subprocess.run(cmd, env=clean_env(extra_env), text=True, capture_output=True)

    def test_valid_release_with_bearer_auth_and_outputs(self) -> None:
        json_out = self.root / "result.json"
        section_out = self.root / "section.md"
        gh_out = self.root / "github_output"
        summary_out = self.root / "summary.md"

        proc = self.run_verifier(
            extra_args=[
                "--json-output",
                str(json_out),
                "--section-output",
                str(section_out),
                "--github-output",
                str(gh_out),
                "--summary-output",
                str(summary_out),
            ],
            extra_env={"GH_TOKEN": SECRET_TOKEN},
        )
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        data = json.loads(json_out.read_text(encoding="utf-8"))
        self.assertEqual(data["tag"], "v0.2.0")
        self.assertEqual(data["version"], "0.2.0")
        self.assertEqual(data["merge_sha"], self.info["merge_sha"])
        self.assertEqual(data["parent1_sha"], self.info["parent1_sha"])
        self.assertEqual(data["parent2_sha"], self.info["parent2_sha"])
        self.assertEqual(data["sha_tag"], self.info["sha_tag"])
        self.assertEqual(data["image"], IMAGE_NAME)
        self.assertEqual(data["digest"], self.server.manifest_digest)
        self.assertEqual(data["platforms"], ["linux/amd64", "linux/arm64"])
        self.assertEqual(data["ci_run_id"], 1001)
        self.assertIn("## v0.2.0 —", data["changelog_section"])
        self.assertIn("исправить разбор входящего сообщения", data["changelog_section"])

        self.assertEqual(section_out.read_text(encoding="utf-8"), data["changelog_section"])

        gh_text = gh_out.read_text(encoding="utf-8")
        self.assertIn(f"digest={self.server.manifest_digest}\n", gh_text)
        self.assertIn(f"sha_tag={self.info['sha_tag']}\n", gh_text)
        self.assertIn("platforms=linux/amd64,linux/arm64\n", gh_text)

        summary_text = summary_out.read_text(encoding="utf-8")
        self.assertIn("v0.2.0", summary_text)
        self.assertIn(self.info["merge_sha"], summary_text)
        self.assertIn(self.info["parent1_sha"], summary_text)
        self.assertIn(self.info["parent2_sha"], summary_text)
        self.assertIn(self.server.manifest_digest, summary_text)
        self.assertIn("linux/amd64", summary_text)
        self.assertIn("linux/arm64", summary_text)
        self.assertIn("1001", summary_text)

        requested_paths = [path for _, path, _ in self.server.requests]
        self.assertTrue(any(f"/manifests/{self.info['sha_tag']}" in p for p in requested_paths))
        self.assertFalse(any("/manifests/dev" in p for p in requested_paths))
        self.assertNotIn(SECRET_TOKEN, proc.stdout + proc.stderr + summary_text + json_out.read_text(encoding="utf-8"))

    def test_valid_release_when_head_differs_from_tag_commit(self) -> None:
        git(self.repo, "checkout", "dev")
        (self.repo / "CHANGELOG.md").write_text("stale local edit\n", encoding="utf-8")
        git(self.repo, "add", "CHANGELOG.md")
        git(self.repo, "commit", "-m", "docs: изменить файл после выпуска", ts=1700000800)

        proc = self.run_verifier()
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        data = json.loads(proc.stdout)
        self.assertEqual(data["tag"], "v0.2.0")
        self.assertEqual(data["digest"], self.server.manifest_digest)

    def test_valid_release_anonymous_ghcr_and_digest_eq_log_and_redirect(self) -> None:
        self.server.require_ghcr_auth = False
        self.server.logs_redirect = True
        self.server.configure_valid_ci(
            self.info["parent2_sha"],
            self.server.manifest_digest,
            run_id=2002,
            log_line=f"digest={self.server.manifest_digest}\n",
        )
        proc = self.run_verifier()
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        data = json.loads(proc.stdout)
        self.assertEqual(data["ci_run_id"], 2002)

    def test_invalid_tag_format_rejected(self) -> None:
        for bad_tag in ("0.2.0", "v01.2.0", "v0.2.0-rc.1", "v0.2", "dev"):
            with self.subTest(tag=bad_tag):
                proc = self.run_verifier(tag=bad_tag)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("формат тега", proc.stderr.lower())

    def test_missing_tag_rejected(self) -> None:
        proc = self.run_verifier(tag="v9.9.9")
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("тег", proc.stderr.lower())

    def test_missing_main_ref_rejected(self) -> None:
        proc = self.run_verifier(extra_args=["--main-ref", "refs/heads/no-such-main"])
        self.assertNotEqual(proc.returncode, 0)

    def test_shallow_repo_rejected(self) -> None:
        shallow_dir = self.root / "shallow"
        subprocess.run(
            ["git", "clone", "--depth", "1", f"file://{self.repo}", str(shallow_dir)],
            env=clean_env(),
            check=True,
            capture_output=True,
        )
        proc = subprocess.run(
            [
                sys.executable,
                str(SCRIPT_PATH),
                "--tag",
                "v0.2.0",
                "--repo",
                str(shallow_dir),
                "--repo-url",
                REPO_URL,
                "--ghcr-url",
                self.server.base_url,
                "--github-api-url",
                self.server.base_url,
            ],
            env=clean_env(),
            text=True,
            capture_output=True,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("shallow", proc.stderr.lower())

    def test_tag_not_in_main_history_rejected(self) -> None:
        git(self.repo, "checkout", "-b", "other", self.info["parent1_sha"])
        (self.repo / "extra.txt").write_text("x\n", encoding="utf-8")
        git(self.repo, "add", "extra.txt")
        git(self.repo, "commit", "-m", "chore: создать стороннюю ветку", ts=1700000900)
        git(self.repo, "merge", "--no-ff", "dev", "-m", "Merge dev into other", ts=1700001000)
        git(self.repo, "tag", "-f", "-a", "v0.2.0", "-m", "Плохой тег", ts=1700001100)

        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("main", proc.stderr.lower())

    def test_non_merge_commit_rejected(self) -> None:
        git(self.repo, "checkout", "main")
        (self.repo / "note.txt").write_text("direct\n", encoding="utf-8")
        git(self.repo, "add", "note.txt")
        git(self.repo, "commit", "-m", "docs: прямой коммит в main", ts=1700001200)
        git(self.repo, "tag", "-f", "-a", "v0.2.0", "-m", "Не merge", ts=1700001300)

        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("родит", proc.stderr.lower())

    def test_tree_mismatch_with_parent2_rejected(self) -> None:
        git(self.repo, "checkout", "-B", "main", self.info["parent1_sha"])
        (self.repo / "conflict.txt").write_text("main side\n", encoding="utf-8")
        git(self.repo, "add", "conflict.txt")
        git(self.repo, "commit", "-m", "docs: изменить main до слияния", ts=1700001400)
        git(self.repo, "merge", "--no-ff", "dev", "-m", "Merge dev with extra file", ts=1700001500)
        git(self.repo, "tag", "-f", "-a", "v0.2.0", "-m", "Разные деревья", ts=1700001600)

        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("дерев", proc.stderr.lower())

    def test_cargo_version_mismatch_rejected(self) -> None:
        git(self.repo, "checkout", "dev")
        write_cargo(self.repo, "0.2.1")
        git(self.repo, "add", "Cargo.toml")
        git(self.repo, "commit", "-m", "chore: обновить версию до 0.2.1", ts=1700001700)
        p2 = git(self.repo, "rev-parse", "HEAD")
        git(self.repo, "checkout", "-B", "main", self.info["parent1_sha"])
        git(self.repo, "merge", "--no-ff", "dev", "-m", "Merge dev", ts=1700001800)
        git(self.repo, "tag", "-f", "-a", "v0.2.0", "-m", "Несовпадение версии", ts=1700001900)
        self.server.configure_valid_ci(p2, self.server.manifest_digest)

        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("верси", proc.stderr.lower())

    def test_stale_changelog_rejected(self) -> None:
        git(self.repo, "checkout", "dev")
        (self.repo / "CHANGELOG.md").write_text("# устаревший журнал\n", encoding="utf-8")
        git(self.repo, "add", "CHANGELOG.md")
        git(self.repo, "commit", "-m", "docs: испортить журнал", ts=1700002000)
        p2 = git(self.repo, "rev-parse", "HEAD")
        git(self.repo, "checkout", "-B", "main", self.info["parent1_sha"])
        git(self.repo, "merge", "--no-ff", "dev", "-m", "Merge dev", ts=1700002100)
        git(self.repo, "tag", "-f", "-a", "v0.2.0", "-m", "Устаревший журнал", ts=1700002200)
        self.server.configure_valid_ci(p2, self.server.manifest_digest)

        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("changelog", proc.stderr.lower())

    def test_ghcr_image_missing_rejected(self) -> None:
        self.server.manifest_status = 404
        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("404", proc.stderr)

    def test_ghcr_digest_header_mismatch_rejected(self) -> None:
        self.server.docker_content_digest_override = "sha256:" + "0" * 64
        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("docker-content-digest", proc.stderr.lower())

    def test_ghcr_missing_arm64_platform_rejected(self) -> None:
        raw, digest = make_oci_index([("linux", "amd64", AMD64_DIGEST)])
        self.server.manifest_bytes = raw
        self.server.manifest_digest = digest
        self.server.configure_valid_ci(self.info["parent2_sha"], digest)

        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("linux/arm64", proc.stderr)

    def test_ci_run_missing_rejected(self) -> None:
        self.server.runs_payload = {"workflow_runs": []}
        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("ci", proc.stderr.lower())

    def test_ci_run_wrong_branch_rejected(self) -> None:
        self.server.runs_payload["workflow_runs"][0]["head_branch"] = "feat/other"
        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)

    def test_ci_job_failed_rejected(self) -> None:
        self.server.jobs_payload["jobs"][2]["conclusion"] = "failure"
        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("arm64", proc.stderr.lower())

    def test_ci_publish_digest_mismatch_rejected(self) -> None:
        wrong_digest = "sha256:" + "9" * 64
        self.server.configure_valid_ci(self.info["parent2_sha"], wrong_digest)
        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("digest", proc.stderr.lower())

    def test_ci_publish_missing_digest_rejected(self) -> None:
        self.server.configure_valid_ci(
            self.info["parent2_sha"],
            self.server.manifest_digest,
            log_line="Публикация завершена без маркера\n",
        )
        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("digest", proc.stderr.lower())

    def test_secret_token_never_leaked_on_failure(self) -> None:
        summary_out = self.root / "fail_summary.md"
        self.server.logs_body = f"leak {SECRET_TOKEN} wrong digest\n"
        proc = self.run_verifier(
            extra_args=["--summary-output", str(summary_out)],
            extra_env={"GH_TOKEN": SECRET_TOKEN},
        )
        self.assertNotEqual(proc.returncode, 0)
        combined = proc.stdout + proc.stderr + summary_out.read_text(encoding="utf-8")
        self.assertNotIn(SECRET_TOKEN, combined)
        self.assertNotIn("Authorization", combined)

    def test_merge_commit_not_on_first_parent_main_rejected(self) -> None:
        # Создаём коммит на боковой ветке, сливаем его в main (тег указывает на внутренний merge-коммит).
        git(self.repo, "checkout", "main")
        (self.repo / "main_after.txt").write_text("after\n", encoding="utf-8")
        git(self.repo, "add", "main_after.txt")
        git(self.repo, "commit", "-m", "docs: добавить коммит в main", ts=1700002300)
        new_main_head = git(self.repo, "rev-parse", "HEAD")

        git(self.repo, "checkout", "-b", "wrapper", self.info["parent1_sha"])
        (self.repo / "wrapper.txt").write_text("wrap\n", encoding="utf-8")
        git(self.repo, "add", "wrapper.txt")
        git(self.repo, "commit", "-m", "chore: обёртка на боковой ветке", ts=1700002400)
        git(self.repo, "merge", "--no-ff", "dev", "-m", "Inner merge dev into wrapper", ts=1700002500)
        inner_merge = git(self.repo, "rev-parse", "HEAD")
        git(self.repo, "tag", "-f", "-a", "v0.2.0", inner_merge, "-m", "Не на first-parent", ts=1700002600)

        git(self.repo, "checkout", "main")
        git(self.repo, "reset", "--hard", new_main_head)
        git(self.repo, "merge", "--no-ff", "wrapper", "-m", "Outer merge wrapper into main", ts=1700002700)

        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("first-parent", proc.stderr.lower())

    def test_real_docker_pull_log_format_ignores_dev_block(self) -> None:
        wrong_dev_digest = "sha256:" + "1" * 64
        sha_tag = self.info["sha_tag"]
        real_logs = (
            f"2027-01-01T00:00:00Z dev: Pulling from {IMAGE_REPO}\n"
            f"2027-01-01T00:00:01Z Digest: {wrong_dev_digest}\n"
            f"2027-01-01T00:00:02Z Status: Downloaded newer image for {IMAGE_NAME}:dev\n"
            f"2027-01-01T00:00:03Z {sha_tag}: Pulling from {IMAGE_REPO}\n"
            f"2027-01-01T00:00:04Z Digest: {self.server.manifest_digest}\n"
            f"2027-01-01T00:00:05Z Status: Downloaded newer image for {IMAGE_NAME}:{sha_tag}\n"
        )
        self.server.configure_valid_ci(
            self.info["parent2_sha"],
            self.server.manifest_digest,
            run_id=3003,
            log_line="",
        )
        self.server.logs_body = real_logs

        proc = self.run_verifier()
        self.assertEqual(proc.returncode, 0, msg=proc.stderr)
        data = json.loads(proc.stdout)
        self.assertEqual(data["ci_run_id"], 3003)

    def test_cross_origin_redirect_strips_authorization_in_verifier(self) -> None:
        received_headers: list[dict[str, str]] = []

        class BlobHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_GET(self) -> None:
                received_headers.append({k.lower(): v for k, v in self.headers.items()})
                raw = f"Индекс {IMAGE_NAME}@{self.server_digest}\n".encode("utf-8")  # type: ignore[attr-defined]
                self.send_response(200)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        BlobHandler.server_digest = self.server.manifest_digest  # type: ignore[attr-defined]
        blob_srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), BlobHandler)
        blob_port = blob_srv.server_address[1]
        blob_thread = threading.Thread(target=blob_srv.serve_forever, daemon=True)
        blob_thread.start()

        orig_do_get = self.server.httpd.RequestHandlerClass.do_GET

        def redirected_do_get(handler: http.server.BaseHTTPRequestHandler) -> None:
            if urlparse(handler.path).path.endswith("/logs"):
                handler.send_response(302)
                handler.send_header("Location", f"http://127.0.0.1:{blob_port}/logs")
                handler.end_headers()
                return
            orig_do_get(handler)

        self.server.httpd.RequestHandlerClass.do_GET = redirected_do_get  # type: ignore[method-assign]
        try:
            proc = self.run_verifier(extra_env={"GH_TOKEN": SECRET_TOKEN})
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertEqual(len(received_headers), 1)
            self.assertNotIn("authorization", received_headers[0])
        finally:
            self.server.httpd.RequestHandlerClass.do_GET = orig_do_get  # type: ignore[method-assign]
            blob_srv.shutdown()
            blob_srv.server_close()
            blob_thread.join(timeout=5)

    def test_invalid_github_repo_rejected(self) -> None:
        for bad_repo in ("../evil", "org/..", "only-one-part", "org/repo/extra"):
            with self.subTest(github_repo=bad_repo):
                proc = self.run_verifier(extra_args=["--github-repo", bad_repo])
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("github-repo", proc.stderr.lower())

    def test_conflicting_duplicate_platform_digests_rejected(self) -> None:
        raw, digest = make_oci_index(
            [
                ("linux", "amd64", AMD64_DIGEST),
                ("linux", "amd64", "sha256:" + "d" * 64),
                ("linux", "arm64", ARM64_DIGEST),
            ]
        )
        self.server.manifest_bytes = raw
        self.server.manifest_digest = digest
        self.server.configure_valid_ci(self.info["parent2_sha"], digest)

        proc = self.run_verifier()
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("конфликт", proc.stderr.lower())

    def test_failure_summary_escapes_backticks_and_newlines(self) -> None:
        summary_out = self.root / "bad_tag_summary.md"
        proc = self.run_verifier(
            tag="bad`tag\ninjected",
            extra_args=["--summary-output", str(summary_out)],
        )
        self.assertNotEqual(proc.returncode, 0)
        summary_text = summary_out.read_text(encoding="utf-8")
        self.assertNotIn("bad`tag", summary_text)
        self.assertNotIn("bad`tag\ninjected", summary_text)


if __name__ == "__main__":
    unittest.main()
