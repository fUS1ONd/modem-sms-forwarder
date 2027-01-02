#!/usr/bin/env python3
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "check-commit-titles.py"


def run_checker(*args, env=None, cwd=None):
    merged_env = os.environ.copy()
    merged_env.pop("PR_TITLE", None)
    if env is not None:
        merged_env.update(env)
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        capture_output=True,
        text=True,
        env=merged_env,
        cwd=cwd,
        check=False,
    )


def git(cwd: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=cwd,
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def init_repo(path: Path) -> None:
    git(path, "init", "-b", "main")
    git(path, "config", "user.name", "Test User")
    git(path, "config", "user.email", "test@example.com")


def commit_file(path: Path, filename: str, content: str, message: str) -> str:
    target = path / filename
    target.write_text(content, encoding="utf-8")
    git(path, "add", filename)
    git(path, "commit", "-m", message)
    return git(path, "rev-parse", "HEAD")


class ValidTitlesTest(unittest.TestCase):
    def test_accepts_all_allowed_types(self):
        titles = [
            "feat: добавлена пересылка SMS",
            "fix: устранено дублирование уведомлений",
            "docs: описана установка через Compose",
            "refactor: упрощена обработка очереди",
            "perf: ускорена сверка ящика",
            "test: добавлены тесты таймеров",
            "build: обновлён базовый образ",
            "ci: добавлена проверка заголовков PR",
            "chore: обновлены правила репозитория",
            "style: отформатирован модуль конфигурации",
            "revert: отменено изменение маршрута",
        ]
        for title in titles:
            with self.subTest(title=title):
                result = run_checker("--pr-title", title)
                self.assertEqual(result.returncode, 0, msg=result.stderr or result.stdout)

    def test_accepts_title_from_env_with_special_characters(self):
        title = "fix: учтены кавычки 'a' \"b\" $(id) `uname` и пробелы"
        result = run_checker("--pr-title-env", "PR_TITLE", env={"PR_TITLE": title})
        self.assertEqual(result.returncode, 0, msg=result.stderr or result.stdout)

    def test_accepts_multiline_pr_title_when_first_line_valid(self):
        title = "docs: обновлено руководство\n\nСекретное тело не должно попасть в вывод"
        result = run_checker(env={"PR_TITLE": title})
        self.assertEqual(result.returncode, 0, msg=result.stderr or result.stdout)


class InvalidTitlesTest(unittest.TestCase):
    def test_rejects_invalid_separator(self):
        cases = [
            "feat:добавлена проверка",
            "feat - добавлена проверка",
            "feat : добавлена проверка",
            "добавлена проверка без типа",
            "feat:",
            "feat:\tдобавлена проверка",
        ]
        for title in cases:
            with self.subTest(title=title):
                result = run_checker("--pr-title", title)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("неверный разделитель", result.stderr)

    def test_rejects_unknown_type(self):
        cases = [
            "feature: добавлена проверка",
            "FEAT: добавлена проверка",
            "feat!: изменено поведение",
            "feat(cli): добавлена проверка",
            "unknown: текст",
        ]
        for title in cases:
            with self.subTest(title=title):
                result = run_checker("--pr-title", title)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("неизвестный тип", result.stderr)

    def test_rejects_empty_description(self):
        cases = [
            "feat: ",
            "feat:    ",
            "",
            "   ",
            "\nfeat: текст на второй строке",
        ]
        for title in cases:
            with self.subTest(title=title):
                result = run_checker("--pr-title", title)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("пустое описание", result.stderr)

    def test_rejects_trailing_period(self):
        cases = [
            "feat: добавлена проверка.",
            "fix: устранена ошибка.   ",
        ]
        for title in cases:
            with self.subTest(title=title):
                result = run_checker("--pr-title", title)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("точка в конце", result.stderr)

    def test_fix_after_failure_passes(self):
        bad = run_checker("--pr-title", "feat: добавлена проверка.")
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("точка в конце", bad.stderr)

        good = run_checker("--pr-title", "feat: добавлена проверка")
        self.assertEqual(good.returncode, 0, msg=good.stderr or good.stdout)


class CommitRangeTest(unittest.TestCase):
    def test_skips_old_history_and_merges_and_validates_new_commits(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            init_repo(repo)

            # Старая история до base содержит некорректные заголовки.
            commit_file(repo, "a.txt", "1\n", "Initial bad commit.")
            base = commit_file(repo, "b.txt", "2\n", "bad-separator")

            # Ветка PR с корректным коммитом и merge-коммитом.
            git(repo, "checkout", "-b", "feat/sample")
            commit_file(repo, "c.txt", "3\n", "feat: добавлена тестовая функция")

            # Вливаем побочную ветку merge-коммитом с нестандартным сообщением.
            git(repo, "checkout", "-b", "side", base)
            commit_file(repo, "d.txt", "4\n", "fix: исправлена синтетическая ошибка")
            git(repo, "checkout", "feat/sample")
            git(repo, "merge", "--no-ff", "side", "-m", "Custom merge commit.")

            head_ok = git(repo, "rev-parse", "HEAD")
            ok_result = run_checker("--commit-range", f"{base}..{head_ok}", cwd=repo)
            self.assertEqual(ok_result.returncode, 0, msg=ok_result.stderr or ok_result.stdout)

            # Машинное сообщение слияния в обычном коммите также пропускается.
            head_machine = commit_file(
                repo,
                "e.txt",
                "5\n",
                "Merge branch 'dev' into feat/sample",
            )
            machine_result = run_checker("--commit-range", f"{base}..{head_machine}", cwd=repo)
            self.assertEqual(
                machine_result.returncode, 0, msg=machine_result.stderr or machine_result.stdout
            )

            # Новый некорректный коммит должен отклоняться с указанием SHA и причины, без тела.
            secret_body = "TOP_SECRET_BODY_DO_NOT_PRINT"
            (repo / "f.txt").write_text("6\n", encoding="utf-8")
            git(repo, "add", "f.txt")
            git(repo, "commit", "-m", "bad: неверный заголовок", "-m", secret_body)
            bad_sha = git(repo, "rev-parse", "HEAD")

            bad_result = run_checker("--commit-range", f"{base}..{bad_sha}", cwd=repo)
            self.assertNotEqual(bad_result.returncode, 0)
            self.assertIn(bad_sha, bad_result.stderr)
            self.assertIn("неизвестный тип", bad_result.stderr)
            self.assertNotIn(secret_body, bad_result.stderr)
            self.assertNotIn(secret_body, bad_result.stdout)

    def test_empty_and_merge_only_range_passes(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            init_repo(repo)
            base = commit_file(repo, "a.txt", "1\n", "chore: старт")

            empty_result = run_checker("--commit-range", f"{base}..{base}", cwd=repo)
            self.assertEqual(
                empty_result.returncode, 0, msg=empty_result.stderr or empty_result.stdout
            )

            git(repo, "checkout", "-b", "t3/topic")
            commit_file(repo, "b.txt", "2\n", "docs: добавлена заметка")
            git(repo, "checkout", "main")
            git(repo, "merge", "--no-ff", "t3/topic", "-m", "Merge pull request #1 from test/t3")
            merged = git(repo, "rev-parse", "HEAD")

            merge_only_result = run_checker(
                "--commit-range", f"{merged}^2..{merged}", cwd=repo
            )
            self.assertEqual(
                merge_only_result.returncode,
                0,
                msg=merge_only_result.stderr or merge_only_result.stdout,
            )

    def test_pr_branches_into_multiple_base_branches(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            init_repo(repo)
            root = commit_file(repo, "base.txt", "0\n", "chore: базовый коммит")

            for base_branch in ("feat/changelog", "dev", "main"):
                if base_branch != "main":
                    git(repo, "checkout", "-b", base_branch, root)
                else:
                    git(repo, "checkout", "main")
                base_sha = git(repo, "rev-parse", "HEAD")

                for head_prefix in ("feat", "t3"):
                    head_branch = f"{head_prefix}/check-{base_branch.replace('/', '-')}"
                    with self.subTest(base=base_branch, head=head_branch):
                        git(repo, "checkout", "-b", head_branch, base_sha)
                        head_sha = commit_file(
                            repo,
                            f"{head_branch.replace('/', '_')}.txt",
                            "ok\n",
                            "ci: проверена связка веток",
                        )
                        result = run_checker(
                            "--pr-title",
                            "ci: проверена связка веток",
                            "--commit-range",
                            f"{base_sha}..{head_sha}",
                            cwd=repo,
                        )
                        self.assertEqual(
                            result.returncode, 0, msg=result.stderr or result.stdout
                        )


if __name__ == "__main__":
    unittest.main()
