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
TITLE_CHECKER = ROOT / "scripts" / "check-commit-titles.py"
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


def run_generator(
    repo: Path,
    output: Path | None = None,
    repo_url: str | None = None,
    extra_args: list[str] | None = None,
) -> subprocess.CompletedProcess[str]:
    cmd = [
        sys.executable,
        str(GENERATOR),
        "--repo",
        str(repo),
        "--config",
        str(CLIFF_CONFIG),
    ]
    if output is not None:
        cmd.extend(["--output", str(output)])
    if repo_url is not None:
        cmd.extend(["--repo-url", repo_url])
    if extra_args:
        cmd.extend(extra_args)
    return subprocess.run(cmd, env=clean_env(), text=True, capture_output=True)


def run_title_check(pr_title: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(TITLE_CHECKER), "--pr-title", pr_title],
        env=clean_env(),
        text=True,
        capture_output=True,
    )


def write_cargo_toml(repo: Path, version: str) -> None:
    content = (
        "[package]\n"
        'name = "modem-sms-forwarder"\n'
        f'version = "{version}"\n'
        'edition = "2024"\n'
    )
    (repo / "Cargo.toml").write_text(content, encoding="utf-8")


def extract_release_block(markdown: str, version: str) -> str:
    pattern = re.compile(
        rf"(^## {re.escape(version)} — \d{{4}}-\d{{2}}-\d{{2}}\n.*?)(?=^## |\Z)",
        re.MULTILINE | re.DOTALL,
    )
    match = pattern.search(markdown)
    if match is None:
        raise AssertionError(f"В журнале не найден раздел {version}")
    return match.group(1).rstrip("\n") + "\n"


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
        self.assertNotIn("\n\n\n", content, "В CHANGELOG.md обнаружены лишние пустые строки")

        v010_marker = "## v0.1.0 — 2027-01-01"
        v010_start = content.index(v010_marker)
        next_release = content.find("\n## ", v010_start + len(v010_marker))
        v010_content = content[v010_start:] if next_release == -1 else content[v010_start:next_release]

        self.assertNotIn("compare/", v010_content)

        sections = parse_sections(v010_content)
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
            self.assertNotIn(snippet, v010_content, f"Неожиданный фрагмент в разделе v0.1.0 CHANGELOG.md: {snippet}")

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

    def test_v020_lifecycle_is_byte_identical_across_dev_main_and_tag(self) -> None:
        repo = self.tmp_path / "two-versions"
        repo.mkdir()
        synth_url = "https://github.com/example/two-versions"
        git_run(repo, "init", "-b", "main")

        write_cargo_toml(repo, "0.1.0")
        git_run(repo, "add", "Cargo.toml")
        git_run(
            repo,
            "commit",
            "-m",
            "chore: создать каркас проекта",
            env_extra={"GIT_AUTHOR_DATE": "2026-10-01T10:00:00+00:00", "GIT_COMMITTER_DATE": "2026-10-01T10:00:00+00:00"},
        )
        root_sha = git_run(repo, "rev-parse", "HEAD")

        git_run(repo, "checkout", "-b", "dev", root_sha)
        git_run(repo, "checkout", "-b", "feat/v1")
        make_commit(repo, "v1.txt", "1\n", "feat: функция первой версии", "2026-10-01T11:00:00+00:00")
        v1_pr_sha = make_pr_merge(repo, "dev", "feat/v1", 1, "feat: добавить первую версию", "2026-10-01T12:00:00+00:00")

        # v0.1.0 стоит на merge-коммите main, который НЕ входит в историю предков dev.
        make_pr_merge(repo, "main", "dev", 2, "release: продвинуть dev в main", "2026-10-02T12:00:00+00:00")
        git_run(
            repo,
            "tag",
            "-a",
            "v0.1.0",
            "-m",
            "release: выпустить v0.1.0",
            env_extra={"GIT_COMMITTER_DATE": "2026-10-03T12:00:00+00:00"},
        )

        # Новая разработка продолжается на dev без слияния merge-коммита main обратно.
        git_run(repo, "checkout", "dev")

        # Вложенные PR внутри сводного PR.
        git_run(repo, "checkout", "-b", "feat/bundle-v2")
        git_run(repo, "checkout", "-b", "feat/nested-v2")
        make_commit(repo, "n.txt", "1\n", "fix: черновая правка внутри PR", "2026-10-05T10:00:00+00:00")
        nested_pr_sha = make_pr_merge(
            repo,
            "feat/bundle-v2",
            "feat/nested-v2",
            3,
            "feat: добавить поддержку второй версии",
            "2026-10-05T11:00:00+00:00",
        )
        make_pr_merge(
            repo,
            "dev",
            "feat/bundle-v2",
            4,
            "feat: сводное слияние второй версии",
            "2026-10-05T12:00:00+00:00",
        )

        # Прямой коммит и обычные технические изменения обязаны сохраняться.
        direct_ci_sha = make_commit(repo, "ci.txt", "1\n", "ci: ускорить сборку в CI", "2026-10-05T13:00:00+00:00")
        direct_build_sha = make_commit(repo, "build.txt", "1\n", "build: обновить скрипт сборки", "2026-10-05T13:10:00+00:00")
        direct_refactor_sha = make_commit(repo, "ref.txt", "1\n", "refactor: упростить разбор ответа", "2026-10-05T13:20:00+00:00")
        direct_chore_sha = make_commit(repo, "deps.txt", "1\n", "chore: обновить зависимости", "2026-10-05T13:30:00+00:00")

        # Служебный PR подготовки версии совместим с проверкой заголовков #39.
        prep_title = "chore: подготовить выпуск v0.2.0"
        title_res = run_title_check(prep_title)
        self.assertEqual(title_res.returncode, 0, f"Заголовок {prep_title!r} должен проходить check-commit-titles.py: {title_res.stderr}")

        git_run(repo, "checkout", "-b", "chore/prepare-v0.2.0")
        write_cargo_toml(repo, "0.2.0")
        git_run(repo, "add", "Cargo.toml")
        git_run(
            repo,
            "commit",
            "-m",
            "chore: обновить версию в Cargo.toml",
            env_extra={"GIT_AUTHOR_DATE": "2026-10-08T10:00:00+00:00", "GIT_COMMITTER_DATE": "2026-10-08T10:00:00+00:00"},
        )
        make_commit(repo, "CHANGELOG.md", "draft\n", "chore: обновить журнал изменений", "2026-10-08T10:05:00+00:00")
        make_pr_merge(
            repo,
            "dev",
            "chore/prepare-v0.2.0",
            5,
            prep_title,
            "2026-10-08T11:00:00+00:00",
        )

        # Состояние 1: на ветке dev до слияния в main и до постановки тега v0.2.0.
        out_dev = self.tmp_path / "dev.md"
        res_dev = run_generator(repo, out_dev, repo_url=synth_url)
        self.assertEqual(res_dev.returncode, 0, f"stderr: {res_dev.stderr}\nstdout: {res_dev.stdout}")
        dev_text = out_dev.read_text(encoding="utf-8")

        # Повторный запуск не меняет файл.
        out_dev_repeat = self.tmp_path / "dev-repeat.md"
        res_repeat = run_generator(repo, out_dev_repeat, repo_url=synth_url)
        self.assertEqual(res_repeat.returncode, 0, f"stderr: {res_repeat.stderr}")
        self.assertEqual(out_dev.read_bytes(), out_dev_repeat.read_bytes())

        # Дата выпуска детерминирована по последнему включённому изменению (2026-10-05), а не по PR подготовки (2026-10-08).
        self.assertIn("## v0.2.0 — 2026-10-05", dev_text)
        self.assertIn("## v0.1.0 — 2026-10-01", dev_text)
        self.assertIn(f"[Полное сравнение изменений]({synth_url}/compare/v0.1.0...v0.2.0)", dev_text)
        # Между разделами ровно одна пустая строка, без склейки и без тройных переводов строк.
        self.assertNotIn("\n\n\n", dev_text)
        self.assertRegex(dev_text, r"\)\n\n## v0\.1\.0 — 2026-10-01\n")

        v020_dev_block = extract_release_block(dev_text, "v0.2.0")
        v010_dev_block = extract_release_block(dev_text, "v0.1.0")

        # Проверяем содержимое v0.2.0: нет старого v0.1.0, сводных и служебных PR/коммитов, но есть обычные технические.
        self.assertIn(f"([#3]({synth_url}/pull/3), [{nested_pr_sha[:7]}]({synth_url}/commit/{nested_pr_sha}))", v020_dev_block)
        self.assertIn(f"ускорить сборку в CI ([{direct_ci_sha[:7]}]({synth_url}/commit/{direct_ci_sha}))", v020_dev_block)
        self.assertIn(f"обновить скрипт сборки ([{direct_build_sha[:7]}]({synth_url}/commit/{direct_build_sha}))", v020_dev_block)
        self.assertIn(f"упростить разбор ответа ([{direct_refactor_sha[:7]}]({synth_url}/commit/{direct_refactor_sha}))", v020_dev_block)
        self.assertIn(f"обновить зависимости ([{direct_chore_sha[:7]}]({synth_url}/commit/{direct_chore_sha}))", v020_dev_block)
        for forbidden in (
            v1_pr_sha[:7],
            root_sha[:7],
            "#1",
            "#2",
            "#4",
            "#5",
            "сводное слияние",
            "черновая правка",
            "подготовить выпуск v0.2.0",
            "обновить версию в Cargo.toml",
            "обновить журнал изменений",
        ):
            self.assertNotIn(forbidden, v020_dev_block)

        # Состояние 2: после слияния dev -> main (в другой день), до постановки тега.
        promo_title = "chore: продвинуть dev в main для v0.2.0"
        self.assertEqual(run_title_check(promo_title).returncode, 0)
        make_pr_merge(repo, "main", "dev", 6, promo_title, "2026-10-12T09:00:00+00:00")
        out_main = self.tmp_path / "main.md"
        res_main = run_generator(repo, out_main, repo_url=synth_url)
        self.assertEqual(res_main.returncode, 0, f"stderr: {res_main.stderr}")
        main_text = out_main.read_text(encoding="utf-8")
        self.assertEqual(extract_release_block(main_text, "v0.2.0"), v020_dev_block)
        self.assertEqual(extract_release_block(main_text, "v0.1.0"), v010_dev_block)
        self.assertEqual(out_main.read_bytes(), out_dev.read_bytes())

        # Состояние 3: после постановки тега v0.2.0 (в ещё более поздний день).
        git_run(
            repo,
            "tag",
            "-a",
            "v0.2.0",
            "-m",
            "chore: выпустить v0.2.0",
            env_extra={"GIT_COMMITTER_DATE": "2026-11-20T18:30:00+00:00"},
        )
        out_tag = self.tmp_path / "tag.md"
        res_tag = run_generator(repo, out_tag, repo_url=synth_url)
        self.assertEqual(res_tag.returncode, 0, f"stderr: {res_tag.stderr}")
        tag_text = out_tag.read_text(encoding="utf-8")
        self.assertEqual(extract_release_block(tag_text, "v0.2.0"), v020_dev_block)
        self.assertEqual(extract_release_block(tag_text, "v0.1.0"), v010_dev_block)
        self.assertEqual(out_tag.read_bytes(), out_dev.read_bytes())

    def test_check_mode_detects_drift_without_overwriting_or_leaking_content(self) -> None:
        out = self.tmp_path / "check.md"
        res_gen = run_generator(ROOT, out, repo_url=REPO_URL)
        self.assertEqual(res_gen.returncode, 0, f"stderr: {res_gen.stderr}")
        original = out.read_bytes()

        res_ok = run_generator(ROOT, out, repo_url=REPO_URL, extra_args=["--check"])
        self.assertEqual(res_ok.returncode, 0, f"stderr: {res_ok.stderr}")
        self.assertEqual(out.read_bytes(), original)

        secret_marker = "SECRET_MANUAL_EDIT_TOKEN"
        drifted = original + f"\n- {secret_marker}\n".encode("utf-8")
        out.write_bytes(drifted)

        res_drift = run_generator(ROOT, out, repo_url=REPO_URL, extra_args=["--check"])
        self.assertNotEqual(res_drift.returncode, 0)
        self.assertEqual(out.read_bytes(), drifted, "Режим --check не должен перезаписывать файл")
        combined = res_drift.stdout + res_drift.stderr
        self.assertIn("расходится", combined)
        self.assertNotIn(secret_marker, combined)

        missing = self.tmp_path / "does-not-exist.md"
        res_missing = run_generator(ROOT, missing, repo_url=REPO_URL, extra_args=["--check"])
        self.assertNotEqual(res_missing.returncode, 0)
        self.assertFalse(missing.exists(), "Режим --check не должен создавать отсутствующий файл")

    def test_section_mode_extracts_exact_release_markdown_and_rejects_missing_version(self) -> None:
        full_text = CHANGELOG.read_text(encoding="utf-8")
        expected_v010 = extract_release_block(full_text, "v0.1.0")

        res_stdout = run_generator(ROOT, repo_url=REPO_URL, extra_args=["--section", "v0.1.0"])
        self.assertEqual(res_stdout.returncode, 0, f"stderr: {res_stdout.stderr}")
        self.assertEqual(res_stdout.stdout, expected_v010)
        self.assertNotIn("# История изменений", res_stdout.stdout)

        # Проверяем на двух версиях (предстоящая v0.2.0 и тегованная v0.1.0).
        repo = self.tmp_path / "section-two-versions"
        repo.mkdir()
        synth_url = "https://github.com/example/sections"
        git_run(repo, "init", "-b", "main")
        write_cargo_toml(repo, "0.1.0")
        git_run(repo, "add", "Cargo.toml")
        git_run(
            repo,
            "commit",
            "-m",
            "feat: первая функция",
            env_extra={"GIT_AUTHOR_DATE": "2026-10-01T10:00:00+00:00", "GIT_COMMITTER_DATE": "2026-10-01T10:00:00+00:00"},
        )
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", env_extra={"GIT_COMMITTER_DATE": "2026-10-01T10:05:00+00:00"})
        write_cargo_toml(repo, "0.2.0")
        git_run(repo, "add", "Cargo.toml")
        git_run(
            repo,
            "commit",
            "-m",
            "fix: исправление во второй версии",
            env_extra={"GIT_AUTHOR_DATE": "2026-10-02T10:00:00+00:00", "GIT_COMMITTER_DATE": "2026-10-02T10:00:00+00:00"},
        )

        full_out = self.tmp_path / "sections-full.md"
        self.assertEqual(run_generator(repo, full_out, repo_url=synth_url).returncode, 0)
        synth_full = full_out.read_text(encoding="utf-8")

        for version in ("v0.2.0", "v0.1.0"):
            sec_out = self.tmp_path / f"section-{version}.md"
            res_sec = run_generator(repo, sec_out, repo_url=synth_url, extra_args=["--section", version])
            self.assertEqual(res_sec.returncode, 0, f"stderr: {res_sec.stderr}")
            self.assertEqual(res_sec.stdout, "")
            self.assertEqual(sec_out.read_text(encoding="utf-8"), extract_release_block(synth_full, version))

        kept = self.tmp_path / "section-kept.md"
        sentinel = b"KEEP SECTION\n"
        kept.write_bytes(sentinel)
        res_not_found = run_generator(repo, kept, repo_url=synth_url, extra_args=["--section", "v9.9.9"])
        self.assertNotEqual(res_not_found.returncode, 0)
        self.assertIn("не найдена", res_not_found.stderr)
        self.assertEqual(kept.read_bytes(), sentinel)

        res_bad_fmt = run_generator(repo, kept, repo_url=synth_url, extra_args=["--section", "0.1.0"])
        self.assertNotEqual(res_bad_fmt.returncode, 0)
        self.assertIn("vX.Y.Z", res_bad_fmt.stderr)
        self.assertEqual(kept.read_bytes(), sentinel)

    def test_ambiguous_target_version_boundaries_fail_and_preserve_existing_file(self) -> None:
        synth_url = "https://github.com/example/boundaries"
        sentinel = b"KEEP BOUNDARY\n"

        # 1. Версия в Cargo.toml меньше последнего тега.
        repo_lower = self.tmp_path / "lower-version"
        repo_lower.mkdir()
        git_run(repo_lower, "init", "-b", "main")
        write_cargo_toml(repo_lower, "0.1.0")
        git_run(repo_lower, "add", "Cargo.toml")
        git_run(repo_lower, "commit", "-m", "feat: старт", env_extra={"GIT_AUTHOR_DATE": "2026-10-01T10:00:00+00:00", "GIT_COMMITTER_DATE": "2026-10-01T10:00:00+00:00"})
        git_run(repo_lower, "tag", "-a", "v0.2.0", "-m", "v0.2.0", env_extra={"GIT_COMMITTER_DATE": "2026-10-01T10:05:00+00:00"})
        out_lower = self.tmp_path / "lower.md"
        out_lower.write_bytes(sentinel)
        res_lower = run_generator(repo_lower, out_lower, repo_url=synth_url)
        self.assertNotEqual(res_lower.returncode, 0)
        self.assertIn("меньше последнего тега", res_lower.stderr)
        self.assertEqual(out_lower.read_bytes(), sentinel)

        # 2. Некорректный формат версии в Cargo.toml.
        repo_invalid = self.tmp_path / "invalid-version"
        repo_invalid.mkdir()
        git_run(repo_invalid, "init", "-b", "main")
        write_cargo_toml(repo_invalid, "0.2.0-rc.1")
        git_run(repo_invalid, "add", "Cargo.toml")
        git_run(repo_invalid, "commit", "-m", "feat: старт", env_extra={"GIT_AUTHOR_DATE": "2026-10-01T10:00:00+00:00", "GIT_COMMITTER_DATE": "2026-10-01T10:00:00+00:00"})
        out_invalid = self.tmp_path / "invalid.md"
        out_invalid.write_bytes(sentinel)
        res_invalid = run_generator(repo_invalid, out_invalid, repo_url=synth_url)
        self.assertNotEqual(res_invalid.returncode, 0)
        self.assertIn("Некорректный формат версии", res_invalid.stderr)
        self.assertEqual(out_invalid.read_bytes(), sentinel)

        # 3. HEAD является предком последнего тега при большей версии в Cargo.toml.
        repo_anc = self.tmp_path / "head-ancestor"
        repo_anc.mkdir()
        git_run(repo_anc, "init", "-b", "main")
        write_cargo_toml(repo_anc, "0.2.0")
        git_run(repo_anc, "add", "Cargo.toml")
        git_run(repo_anc, "commit", "-m", "feat: первый", env_extra={"GIT_AUTHOR_DATE": "2026-10-01T10:00:00+00:00", "GIT_COMMITTER_DATE": "2026-10-01T10:00:00+00:00"})
        old_sha = git_run(repo_anc, "rev-parse", "HEAD")
        make_commit(repo_anc, "b.txt", "2\n", "feat: второй", "2026-10-01T11:00:00+00:00")
        git_run(repo_anc, "tag", "-a", "v0.1.0", "-m", "v0.1.0", env_extra={"GIT_COMMITTER_DATE": "2026-10-01T11:05:00+00:00"})
        git_run(repo_anc, "checkout", old_sha)
        out_anc = self.tmp_path / "anc.md"
        out_anc.write_bytes(sentinel)
        res_anc = run_generator(repo_anc, out_anc, repo_url=synth_url)
        self.assertNotEqual(res_anc.returncode, 0)
        self.assertIn("предком", res_anc.stderr)
        self.assertEqual(out_anc.read_bytes(), sentinel)

        # 4. HEAD не имеет общего предка с последним тегом (orphan-ветка).
        repo_orphan = self.tmp_path / "orphan-head"
        repo_orphan.mkdir()
        git_run(repo_orphan, "init", "-b", "main")
        write_cargo_toml(repo_orphan, "0.1.0")
        git_run(repo_orphan, "add", "Cargo.toml")
        git_run(repo_orphan, "commit", "-m", "feat: база", env_extra={"GIT_AUTHOR_DATE": "2026-10-01T10:00:00+00:00", "GIT_COMMITTER_DATE": "2026-10-01T10:00:00+00:00"})
        git_run(repo_orphan, "tag", "-a", "v0.1.0", "-m", "v0.1.0", env_extra={"GIT_COMMITTER_DATE": "2026-10-01T10:05:00+00:00"})
        git_run(repo_orphan, "checkout", "--orphan", "other")
        write_cargo_toml(repo_orphan, "0.2.0")
        git_run(repo_orphan, "add", "Cargo.toml")
        git_run(repo_orphan, "commit", "-m", "feat: чужая история", env_extra={"GIT_AUTHOR_DATE": "2026-10-02T10:00:00+00:00", "GIT_COMMITTER_DATE": "2026-10-02T10:00:00+00:00"})
        out_orphan = self.tmp_path / "orphan.md"
        out_orphan.write_bytes(sentinel)
        res_orphan = run_generator(repo_orphan, out_orphan, repo_url=synth_url)
        self.assertNotEqual(res_orphan.returncode, 0)
        self.assertIn("общего предка", res_orphan.stderr)
        self.assertEqual(out_orphan.read_bytes(), sentinel)

    def test_first_untagged_version_and_direct_dev_promotion_preserve_changes(self) -> None:
        synth_url = "https://github.com/example/direct-dev"
        repo = self.tmp_path / "direct-dev"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        write_cargo_toml(repo, "0.1.0")
        git_run(repo, "add", "Cargo.toml")
        git_run(repo, "commit", "-m", "feat: первый запуск без тега", env_extra={"GIT_AUTHOR_DATE": "2026-10-01T10:00:00+00:00", "GIT_COMMITTER_DATE": "2026-10-01T10:00:00+00:00"})

        # Когда тегов ещё нет, берётся целевая версия из Cargo.toml без ссылки сравнения.
        out_untagged = self.tmp_path / "untagged.md"
        res_untagged = run_generator(repo, out_untagged, repo_url=synth_url)
        self.assertEqual(res_untagged.returncode, 0, f"stderr: {res_untagged.stderr}")
        untagged_text = out_untagged.read_text(encoding="utf-8")
        self.assertIn("## v0.1.0 — 2026-10-01", untagged_text)
        self.assertNotIn("compare/", untagged_text)
        self.assertIn("первый запуск без тега", untagged_text)

        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", env_extra={"GIT_COMMITTER_DATE": "2026-10-01T10:05:00+00:00"})

        # Прямые коммиты на dev (без вложенных PR), включая похожий обычный chore:.
        git_run(repo, "checkout", "-b", "dev")
        direct_feat = make_commit(repo, "feat.txt", "1\n", "feat: прямое изменение на dev", "2026-10-02T10:00:00+00:00")
        direct_chore_keep = make_commit(
            repo,
            "doc.txt",
            "1\n",
            "chore: подготовить документацию релиза",
            "2026-10-02T10:10:00+00:00",
        )
        write_cargo_toml(repo, "0.2.0")
        git_run(repo, "add", "Cargo.toml")
        git_run(
            repo,
            "commit",
            "-m",
            "chore: подготовить выпуск v0.2.0",
            env_extra={"GIT_AUTHOR_DATE": "2026-10-02T11:00:00+00:00", "GIT_COMMITTER_DATE": "2026-10-02T11:00:00+00:00"},
        )
        self.assertEqual(run_title_check("chore: подготовить выпуск v0.2.0").returncode, 0)
        self.assertEqual(run_title_check("chore: выпустить v0.2.0").returncode, 0)
        self.assertEqual(run_title_check("chore: продвинуть dev в main").returncode, 0)

        out_dev = self.tmp_path / "direct-dev.md"
        self.assertEqual(run_generator(repo, out_dev, repo_url=synth_url).returncode, 0)
        make_pr_merge(repo, "main", "dev", 1, "chore: продвинуть dev в main", "2026-10-03T10:00:00+00:00")
        out_main = self.tmp_path / "direct-main.md"
        res_main = run_generator(repo, out_main, repo_url=synth_url)
        self.assertEqual(res_main.returncode, 0, f"stderr: {res_main.stderr}")

        main_text = out_main.read_text(encoding="utf-8")
        self.assertEqual(out_main.read_bytes(), out_dev.read_bytes())
        v020 = extract_release_block(main_text, "v0.2.0")
        self.assertIn(direct_feat[:7], v020)
        self.assertIn("подготовить документацию релиза", v020)
        self.assertIn(direct_chore_keep[:7], v020)
        self.assertNotIn("подготовить выпуск v0.2.0", v020)
        self.assertNotIn("продвинуть dev в main", v020)


if __name__ == "__main__":
    unittest.main()
