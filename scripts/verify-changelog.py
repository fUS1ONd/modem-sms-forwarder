#!/usr/bin/env python3
"""Проверки генерации CHANGELOG.md на реальной истории v0.1.0 и синтетических графах Git."""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GENERATOR = ROOT / "scripts" / "generate-changelog.py"
CLIFF_CONFIG = ROOT / "cliff.toml"
CHANGELOG = ROOT / "CHANGELOG.md"
REPO_URL = "https://github.com/fUS1ONd/modem-sms-forwarder"

EXPECTED_V010_PRS = [
    (14, "edeacc0cedb3e485571bbe4d7b4d5df36de2a9e5", "Новые возможности", "добавь проверку конфигурации и вывод версии без сети"),
    (15, "3f4faf7346b36c396d6f9d95492e56b44d6bba8f", "Новые возможности", "добавить разовую проверку модема HiLink"),
    (17, "456e2afe3af064ecc7bcf482b0da7e1fc2daef4d", "Новые возможности", "добавить тестовую отправку в Telegram через SOCKS5"),
    (19, "29ff1a1d13a9da1270852b6d7c763d8cb67bd620", "Новые возможности", "пересылать непрочитанные и новые SMS через очередь в памяти"),
    (20, "534a0c16697e2465e52217a19f30205578af091a", "Новые возможности", "сверять многостраничный ящик и догонять SMS после восстановления модема"),
    (21, "9d2abc86eb96a83afbf161bf5f55163d96e8f48a", "Новые возможности", "сохранить порядок SMS при сбоях Telegram и сообщить о восстановлении доставки"),
    (22, "546240cd61d9e81efe67895f8bb0ffa031bc959d", "Новые возможности", "предупредить о заполнении памяти модема и новых SMS на SIM"),
    (23, "ea0e1a3edb7175c6fb6cb2607092e03dbddeb4ce", "Новые возможности", "сообщать о длительных сбоях приёма SMS и восстановлении"),
    (25, "a3dc7cd26626a1cdf23550e55a4a7b9cac99fc49", "Документация", "подготовить документацию и репетицию развёртывания готового образа"),
    (16, "915dfdb02943368e8223bcda507d51fd57e6eac6", "Автоматизация и CI", "добавить образы amd64 и arm64, Compose и публикацию dev в GHCR"),
]

EXPECTED_V010_DIRECT = (
    "4ece935e768309ad5ec0032ca737cd7ebc65611f",
    "Обслуживание",
    "подготовь репозиторий и правила работы с задачами",
)

FORBIDDEN_PRS = [18, 24, 26, 27]
FORBIDDEN_INTERNAL_SNIPPETS = [
    "уточни диагностику конфигурации",
    "сохранить токен HiLink",
    "усилить проверки контейнера",
    "заменить установку PyYAML",
    "освобождать отклонённые SMS",
    "уточнить повторы сессии",
    "заверши сбой доставки",
    "повторять доставку уведомлений",
    "отформатировать тест граничного случая",
    "опиши установку и замену готового образа",
    "Merge pull request",
    "продвинуть проверенный dev в main",
    "базовый CLI, клиентов HiLink",
    "реализовать цикл пересылки SMS",
    "добавить документацию развёртывания и настроить команду",
    "compare/",
]


def clean_env() -> dict[str, str]:
    env = {
        "PATH": os.environ.get("PATH", ""),
        "HOME": os.environ.get("HOME", ""),
        "LANG": "C.UTF-8",
        "LC_ALL": "C.UTF-8",
    }
    return env


def run_generator(repo: Path, output: Path, repo_url: str | None = None) -> subprocess.CompletedProcess[str]:
    cmd = [
        sys.executable,
        str(GENERATOR),
        "--repo",
        str(repo),
        "--config",
        str(CLIFF_CONFIG),
        "--output",
        str(output),
    ]
    if repo_url is not None:
        cmd.extend(["--repo-url", repo_url])
    return subprocess.run(cmd, env=clean_env(), text=True, capture_output=True)


def parse_sections(markdown: str) -> list[tuple[str, list[str]]]:
    sections: list[tuple[str, list[str]]] = []
    current_heading: str | None = None
    current_items: list[str] = []
    for line in markdown.splitlines():
        if line.startswith("### "):
            if current_heading is not None:
                sections.append((current_heading, current_items))
            current_heading = line[4:].strip()
            current_items = []
        elif line.startswith("- ") and current_heading is not None:
            current_items.append(line[2:])
    if current_heading is not None:
        sections.append((current_heading, current_items))
    return sections


def git_run(repo: Path, *args: str, env_extra: dict[str, str] | None = None) -> str:
    env = {
        **clean_env(),
        "GIT_AUTHOR_NAME": "Test Author",
        "GIT_AUTHOR_EMAIL": "test@example.invalid",
        "GIT_COMMITTER_NAME": "Test Author",
        "GIT_COMMITTER_EMAIL": "test@example.invalid",
        **(env_extra or {}),
    }
    proc = subprocess.run(
        ["git", "-C", str(repo), *args],
        env=env,
        text=True,
        capture_output=True,
        check=True,
    )
    return proc.stdout.strip()


def make_commit(repo: Path, filename: str, content: str, message: str, ts: str) -> str:
    file_path = repo / filename
    file_path.write_text(content, encoding="utf-8")
    git_run(repo, "add", filename)
    git_run(
        repo,
        "commit",
        "-m",
        message,
        env_extra={"GIT_AUTHOR_DATE": ts, "GIT_COMMITTER_DATE": ts},
    )
    return git_run(repo, "rev-parse", "HEAD")


def make_pr_merge(repo: Path, target_branch: str, source_branch: str, pr_number: int, title: str, ts: str) -> str:
    git_run(repo, "checkout", target_branch)
    message = f"Merge pull request #{pr_number} from example/{source_branch}\n\n{title}"
    git_run(
        repo,
        "merge",
        "--no-ff",
        source_branch,
        "-m",
        message,
        env_extra={"GIT_AUTHOR_DATE": ts, "GIT_COMMITTER_DATE": ts},
    )
    return git_run(repo, "rev-parse", "HEAD")


class ChangelogTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp_path = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_committed_v010_changelog_matches_acceptance_criteria(self) -> None:
        self.assertTrue(CHANGELOG.exists(), "Отсутствует CHANGELOG.md")
        content = CHANGELOG.read_text(encoding="utf-8")

        self.assertIn("## v0.1.0 — 2027-01-01", content)
        self.assertNotIn("compare/", content)
        self.assertNotIn("\n\n\n", content, "В CHANGELOG.md обнаружены лишние пустые строки")

        sections = parse_sections(content)
        self.assertEqual(
            [heading for heading, _ in sections],
            ["Новые возможности", "Документация", "Автоматизация и CI", "Обслуживание"],
        )
        for heading, items in sections:
            self.assertTrue(items, f"Обнаружен пустой раздел: {heading}")

        by_section = {heading: items for heading, items in sections}
        all_items = [item for _, items in sections for item in items]
        self.assertEqual(len(all_items), len(EXPECTED_V010_PRS) + 1)

        for pr_number, full_sha, section, text in EXPECTED_V010_PRS:
            short_sha = full_sha[:7]
            expected_item = (
                f"{text} "
                f"([#{pr_number}]({REPO_URL}/pull/{pr_number}), "
                f"[{short_sha}]({REPO_URL}/commit/{full_sha}))"
            )
            self.assertEqual(all_items.count(expected_item), 1, f"Ожидался ровно 1 пункт для PR #{pr_number}")
            self.assertIn(expected_item, by_section[section])

        direct_sha, direct_section, direct_text = EXPECTED_V010_DIRECT
        expected_direct = f"{direct_text} ([{direct_sha[:7]}]({REPO_URL}/commit/{direct_sha}))"
        self.assertEqual(all_items.count(expected_direct), 1)
        self.assertIn(expected_direct, by_section[direct_section])
        self.assertNotIn("/pull/", expected_direct)

        for pr_number in FORBIDDEN_PRS:
            self.assertNotIn(f"/pull/{pr_number})", content)
            self.assertNotIn(f"#{pr_number}]", content)

        for snippet in FORBIDDEN_INTERNAL_SNIPPETS:
            self.assertNotIn(snippet, content, f"Неожиданный фрагмент в CHANGELOG.md: {snippet}")

        for item in all_items:
            self.assertIsNone(re.match(r"^(feat|fix|docs|ci|chore|style|refactor|perf|test|build|revert):", item))

    def test_v010_generation_is_byte_identical_on_repeat(self) -> None:
        out1 = self.tmp_path / "out1.md"
        out2 = self.tmp_path / "out2.md"

        r1 = run_generator(ROOT, out1, repo_url=REPO_URL)
        self.assertEqual(r1.returncode, 0, f"stderr: {r1.stderr}\nstdout: {r1.stdout}")
        r2 = run_generator(ROOT, out2, repo_url=REPO_URL)
        self.assertEqual(r2.returncode, 0, f"stderr: {r2.stderr}\nstdout: {r2.stdout}")

        b1 = out1.read_bytes()
        b2 = out2.read_bytes()
        self.assertEqual(b1, b2, "Повторный запуск дал разный результат")
        self.assertEqual(b1, CHANGELOG.read_bytes(), "CHANGELOG.md отличается от свежего результата генерации")

    def test_synthetic_history_handles_nested_prs_and_direct_commits(self) -> None:
        repo = self.tmp_path / "synthetic"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")

        root_sha = make_commit(repo, "README.md", "init\n", "chore: создать каркас проекта", "2026-10-01T10:00:00+00:00")

        git_run(repo, "checkout", "-b", "feat/bundle")
        git_run(repo, "checkout", "-b", "feat/item-1")
        make_commit(repo, "a.txt", "1\n", "feat: добавить шаг 1", "2026-10-01T11:00:00+00:00")
        make_commit(repo, "a.txt", "2\n", "fix: внутреннее исправление первого PR", "2026-10-01T11:10:00+00:00")
        pr1_sha = make_pr_merge(repo, "feat/bundle", "feat/item-1", 1, "feat: добавить первую функцию", "2026-10-01T12:00:00+00:00")

        git_run(repo, "checkout", "-b", "feat/item-2")
        make_commit(repo, "b.txt", "1\n", "fix: внутреннее исправление второго PR", "2026-10-01T12:30:00+00:00")
        pr2_sha = make_pr_merge(repo, "feat/bundle", "feat/item-2", 2, "fix: исправить граничный случай", "2026-10-01T13:00:00+00:00")

        git_run(repo, "checkout", "feat/bundle")
        bundle_direct_sha = make_commit(
            repo,
            "bundle.txt",
            "direct\n",
            "chore: прямой коммит в сводной ветке",
            "2026-10-01T13:30:00+00:00",
        )

        git_run(repo, "checkout", "-b", "dev", root_sha)
        make_pr_merge(repo, "dev", "feat/bundle", 3, "feat: сводное слияние первых двух задач", "2026-10-01T14:00:00+00:00")
        direct_sha = make_commit(repo, "docs.md", "d\n", "docs: описать локальный запуск", "2026-10-01T14:30:00+00:00")

        make_pr_merge(repo, "main", "dev", 4, "release: продвинуть dev в main", "2026-10-01T15:00:00+00:00")
        git_run(
            repo,
            "tag",
            "-a",
            "v0.1.0",
            "-m",
            "release: выпустить v0.1.0",
            env_extra={"GIT_COMMITTER_DATE": "2026-10-01T15:05:00+00:00"},
        )

        synth_url = "https://github.com/example/synthetic"
        out = self.tmp_path / "synthetic-changelog.md"
        res = run_generator(repo, out, repo_url=synth_url)
        self.assertEqual(res.returncode, 0, f"stderr: {res.stderr}\nstdout: {res.stdout}")
        content = out.read_text(encoding="utf-8")

        self.assertIn("## v0.1.0 — 2026-10-01", content)
        self.assertNotIn("compare/", content)
        self.assertNotIn("\n\n\n", content)

        sections = parse_sections(content)
        self.assertEqual(
            [heading for heading, _ in sections],
            ["Новые возможности", "Исправления", "Документация", "Обслуживание"],
        )
        all_items = [item for _, items in sections for item in items]
        self.assertEqual(len(all_items), 5)

        self.assertIn(
            f"добавить первую функцию ([#1]({synth_url}/pull/1), [{pr1_sha[:7]}]({synth_url}/commit/{pr1_sha}))",
            all_items,
        )
        self.assertIn(
            f"исправить граничный случай ([#2]({synth_url}/pull/2), [{pr2_sha[:7]}]({synth_url}/commit/{pr2_sha}))",
            all_items,
        )
        self.assertIn(
            f"описать локальный запуск ([{direct_sha[:7]}]({synth_url}/commit/{direct_sha}))",
            all_items,
        )
        self.assertIn(
            f"прямой коммит в сводной ветке ([{bundle_direct_sha[:7]}]({synth_url}/commit/{bundle_direct_sha}))",
            all_items,
        )
        self.assertIn(
            f"создать каркас проекта ([{root_sha[:7]}]({synth_url}/commit/{root_sha}))",
            all_items,
        )
        for forbidden in ("#3", "#4", "сводное слияние", "продвинуть dev в main", "внутреннее исправление"):
            self.assertNotIn(forbidden, content)

        # Повторный запуск даёт побайтово тот же результат.
        out_repeat = self.tmp_path / "synthetic-changelog-repeat.md"
        res2 = run_generator(repo, out_repeat, repo_url=synth_url)
        self.assertEqual(res2.returncode, 0, f"stderr: {res2.stderr}\nstdout: {res2.stdout}")
        self.assertEqual(out.read_bytes(), out_repeat.read_bytes())

    def test_shallow_repo_fails_without_modifying_existing_file(self) -> None:
        source_repo = self.tmp_path / "shallow-source"
        source_repo.mkdir()
        git_run(source_repo, "init", "-b", "main")
        make_commit(source_repo, "a.txt", "1\n", "chore: создать проект", "2026-10-01T10:00:00+00:00")
        make_commit(source_repo, "b.txt", "2\n", "feat: добавить файл", "2026-10-01T11:00:00+00:00")
        git_run(
            source_repo,
            "tag",
            "-a",
            "v0.1.0",
            "-m",
            "release: v0.1.0",
            env_extra={"GIT_COMMITTER_DATE": "2026-10-01T11:05:00+00:00"},
        )

        shallow_repo = self.tmp_path / "shallow"
        subprocess.run(
            ["git", "clone", "--depth", "1", "--branch", "v0.1.0", source_repo.as_uri(), str(shallow_repo)],
            env=clean_env(),
            check=True,
            capture_output=True,
            text=True,
        )
        output = shallow_repo / "CHANGELOG.md"
        sentinel = b"EXISTING CHANGELOG SENTINEL\n"
        output.write_bytes(sentinel)

        res = run_generator(shallow_repo, output, repo_url=REPO_URL)
        self.assertNotEqual(res.returncode, 0, "Ожидался ненулевой код на shallow-репозитории")
        self.assertIn("shallow", res.stderr)
        self.assertEqual(output.read_bytes(), sentinel, "Прежний CHANGELOG.md был перезаписан")

    def test_missing_pr_body_fails_without_modifying_existing_file_and_hides_body(self) -> None:
        repo = self.tmp_path / "bad-pr"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        make_commit(repo, "README.md", "init\n", "chore: создать проект", "2026-10-01T10:00:00+00:00")
        git_run(repo, "checkout", "-b", "feat/no-body")
        make_commit(repo, "a.txt", "1\n", "feat: добавить файл", "2026-10-01T11:00:00+00:00")
        git_run(repo, "checkout", "main")
        git_run(
            repo,
            "merge",
            "--no-ff",
            "feat/no-body",
            "-m",
            "Merge pull request #7 from example/feat/no-body",
            env_extra={"GIT_AUTHOR_DATE": "2026-10-01T12:00:00+00:00", "GIT_COMMITTER_DATE": "2026-10-01T12:00:00+00:00"},
        )
        git_run(
            repo,
            "tag",
            "-a",
            "v0.1.0",
            "-m",
            "release: v0.1.0",
            env_extra={"GIT_COMMITTER_DATE": "2026-10-01T12:05:00+00:00"},
        )

        output = self.tmp_path / "kept.md"
        sentinel = b"KEEP ME\n"
        output.write_bytes(sentinel)

        res = run_generator(repo, output, repo_url="https://github.com/example/bad")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("отсутствует описание заголовка", res.stderr)
        self.assertEqual(output.read_bytes(), sentinel)

    def test_unknown_commit_type_fails_without_printing_raw_body(self) -> None:
        repo = self.tmp_path / "bad-type"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        make_commit(
            repo,
            "README.md",
            "init\n",
            "magic: секретный-текст-не-выводить\n\nSECRET_RAW_BODY_TOKEN",
            "2026-10-01T10:00:00+00:00",
        )
        git_run(
            repo,
            "tag",
            "-a",
            "v0.1.0",
            "-m",
            "release: v0.1.0",
            env_extra={"GIT_COMMITTER_DATE": "2026-10-01T12:05:00+00:00"},
        )

        output = self.tmp_path / "kept-type.md"
        sentinel = b"KEEP TYPE\n"
        output.write_bytes(sentinel)

        res = run_generator(repo, output, repo_url="https://github.com/example/bad")
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("Неизвестный тип коммита 'magic'", res.stderr)
        self.assertEqual(output.read_bytes(), sentinel)
        combined = res.stdout + res.stderr
        self.assertNotIn("SECRET_RAW_BODY_TOKEN", combined)
        self.assertNotIn("секретный-текст-не-выводить", combined)


if __name__ == "__main__":
    unittest.main()
