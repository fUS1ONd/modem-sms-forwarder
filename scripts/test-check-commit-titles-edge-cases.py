#!/usr/bin/env python3
"""Краевые, генеративные и мутационные тесты для scripts/check-commit-titles.py."""

import importlib.util
import os
import random
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts" / "check-commit-titles.py"


def load_checker_module():
    prev_dont_write_bytecode = sys.dont_write_bytecode
    sys.dont_write_bytecode = True
    try:
        spec = importlib.util.spec_from_file_location("check_commit_titles", SCRIPT)
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module
    finally:
        sys.dont_write_bytecode = prev_dont_write_bytecode


CHECKER = load_checker_module()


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


def extract_documented_types(doc_path: Path) -> tuple[str, ...]:
    text = doc_path.read_text(encoding="utf-8")
    match = re.search(r"Допустимые типы:\s*([^\n]+(?:\n[^\n]+)?)\.", text)
    if match is None:
        raise AssertionError(f"Не найден список допустимых типов в {doc_path}")
    return tuple(re.findall(r"`([a-z]+)`", match.group(1)))


class CatchingEdgeCasesTest(unittest.TestCase):
    """Catching-тесты на реальные дефекты контракта и инвариантов."""

    def test_ordinary_commit_starting_with_merge_word_must_not_bypass_validation(self):
        # Класс 1: обычный однородительский коммит со словом 'Merge ' в начале
        # не является машинным сообщением слияния и не должен молча пропускаться.
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            init_repo(repo)
            base = commit_file(repo, "a.txt", "1\n", "chore: старт")

            head = commit_file(repo, "b.txt", "2\n", "Merge my changes.")
            result = run_checker("--commit-range", f"{base}..{head}", cwd=repo)
            self.assertNotEqual(
                result.returncode,
                0,
                msg="Обычный коммит 'Merge my changes.' ошибочно пропущен как машинное слияние",
            )

    def test_commit_range_with_three_dots_must_be_rejected_as_invalid_format(self):
        # Класс 1: диапазон с тремя точками (<base>...<head>) — это symmetric difference,
        # а не <base>..<head>; скрипт должен отвергать его как неверный формат диапазона,
        # а не проверять старую историю на ветке base.
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            init_repo(repo)
            root = commit_file(repo, "a.txt", "1\n", "chore: корень")
            base = commit_file(repo, "b.txt", "2\n", "chore: валидный коммит на base")

            git(repo, "checkout", "-b", "feat/topic", root)
            head = commit_file(repo, "c.txt", "3\n", "feat: валидный коммит на ветке")

            result = run_checker("--commit-range", f"{base}...{head}", cwd=repo)
            self.assertNotEqual(
                result.returncode,
                0,
                msg="Диапазон с тремя точками base...head принят вместо ошибки формата",
            )
            self.assertIn("неверный формат диапазона", result.stderr)

    def test_unicode_line_separator_and_record_separator_must_not_truncate_trailing_period(self):
        # Класс 2: разделители строк Unicode (\u2028) и ASCII RS (\x1e) в заголовке коммита
        # или PR не должны молча обрезать хвост с точкой.
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            init_repo(repo)
            base = commit_file(repo, "a.txt", "1\n", "chore: старт")

            for idx, subject in enumerate(
                (
                    "feat: валидный\u2028.",
                    "feat: валидный\x1e.",
                ),
                start=1,
            ):
                with self.subTest(subject=subject):
                    head = commit_file(repo, f"f{idx}.txt", f"{idx}\n", subject)
                    result = run_checker("--commit-range", f"{base}..{head}", cwd=repo)
                    self.assertNotEqual(
                        result.returncode,
                        0,
                        msg=f"Коммит {subject!r} молча прошёл проверку из-за обрезки строки",
                    )
                    base = head

        for pr_title in ("feat: описание\r.", "feat: описание\u2028."):
            with self.subTest(pr_title=pr_title):
                result = run_checker("--pr-title", pr_title)
                self.assertNotEqual(
                    result.returncode,
                    0,
                    msg=f"Заголовок PR {pr_title!r} молча прошёл проверку из-за обрезки по splitlines()",
                )

    def test_missing_space_after_type_with_later_colon_space_reports_separator_error(self):
        # Класс 1: при известном типе и пропущенном пробеле после ':' наличие ': ' позже
        # в тексте не должно подменять диагностику на 'неизвестный тип'.
        result = run_checker("--pr-title", "feat:проверка: детали")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("неверный разделитель", result.stderr)


class PropertyBasedTitleValidationTest(unittest.TestCase):
    """Генеративные свойства валидатора заголовков на stdlib random."""

    def test_property_generated_valid_titles_and_single_violation_mutations(self):
        rng = random.Random(20260101)
        words = [
            "добавлена",
            "проверка",
            "устранено",
            "дублирование",
            "SMS",
            "Compose",
            "v1.2.3",
            "SOCKS5",
            "HiLink",
            "модуль",
            "(draft)",
            "a:b",
            "тест: детали",
        ]
        unknown_types = ["feature", "bugfix", "hotfix", "FEAT", "Fix", "feat!", "feat(ci)", "misc"]

        for _ in range(150):
            commit_type = rng.choice(CHECKER.ALLOWED_TYPES)
            body_words = [rng.choice(words) for _ in range(rng.randint(1, 5))]
            desc = " ".join(body_words)
            if desc.rstrip().endswith("."):
                desc += " ок"
            valid_title = f"{commit_type}: {desc}"

            self.assertIsNone(
                CHECKER.validate_title(valid_title),
                msg=f"Валидный заголовок отклонён: {valid_title!r}",
            )

            # Мутация 1: точка в конце + 0..3 пробела всегда диагностируется как точка.
            with_dot = valid_title + "." + (" " * rng.randint(0, 3))
            dot_err = CHECKER.validate_title(with_dot)
            self.assertIsNotNone(dot_err)
            self.assertIn("точка в конце", dot_err)

            # Мутация 2: неизвестный тип (без пробелов) всегда диагностируется как неизвестный тип.
            bad_type = rng.choice(unknown_types)
            unknown_err = CHECKER.validate_title(f"{bad_type}: {desc}")
            self.assertIsNotNone(unknown_err)
            self.assertIn("неизвестный тип", unknown_err)

            # Мутация 3: лишний пробел перед ': ' всегда диагностируется как неверный разделитель.
            sep_err = CHECKER.validate_title(f"{commit_type} : {desc}")
            self.assertIsNotNone(sep_err)
            self.assertIn("неверный разделитель", sep_err)

    def test_property_accepted_single_line_title_obeys_format_invariant(self):
        rng = random.Random(20260102)
        fragments = [
            *CHECKER.ALLOWED_TYPES,
            "unknown",
            "FEAT",
            ": ",
            ":",
            " : ",
            ":\t",
            " ",
            "описание",
            "v1.0",
            ".",
            "...",
            "\t",
        ]

        for _ in range(250):
            candidate = "".join(rng.choice(fragments) for _ in range(rng.randint(0, 6)))
            first_result = CHECKER.validate_title(candidate)
            second_result = CHECKER.validate_title(candidate)
            self.assertEqual(first_result, second_result)

            if first_result is None:
                matched_type = next(
                    (t for t in CHECKER.ALLOWED_TYPES if candidate.startswith(f"{t}: ")),
                    None,
                )
                self.assertIsNotNone(
                    matched_type,
                    msg=f"Принят заголовок без допустимого префикса '<type>: ': {candidate!r}",
                )
                remainder = candidate[len(matched_type) + 2 :]
                self.assertTrue(
                    remainder.strip(),
                    msg=f"Принят заголовок с пустым описанием: {candidate!r}",
                )
                self.assertFalse(
                    candidate.rstrip().endswith("."),
                    msg=f"Принят заголовок с точкой в конце: {candidate!r}",
                )


class MutantKillingRegressionTest(unittest.TestCase):
    """Минимальные тесты, убивающие выживших неэквивалентных мутантов."""

    def test_kills_m2_internal_whitespace_in_type_reports_separator_error(self):
        result = run_checker("--pr-title", "fe at: описание")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("неверный разделитель", result.stderr)

    def test_kills_m4_commit_range_without_double_dot_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            init_repo(repo)
            commit_file(repo, "a.txt", "1\n", "chore: старт")
            result = run_checker("--commit-range", "HEAD", cwd=repo)
            self.assertEqual(result.returncode, 1)
            self.assertIn("неверный формат диапазона", result.stderr)

    def test_kills_m5_commit_range_with_empty_base_or_head_fails(self):
        for bad_range in ("HEAD..", "..HEAD", ".."):
            with self.subTest(bad_range=bad_range):
                result = run_checker("--commit-range", bad_range)
                self.assertEqual(result.returncode, 1)
                self.assertIn("неверный формат диапазона", result.stderr)

    def test_kills_m6_nonexistent_sha_in_commit_range_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            init_repo(repo)
            commit_file(repo, "a.txt", "1\n", "chore: старт")
            missing = "0" * 40
            result = run_checker("--commit-range", f"{missing}..HEAD", cwd=repo)
            self.assertEqual(result.returncode, 1)
            self.assertIn("не удалось получить коммиты диапазона", result.stderr)

    def test_kills_m7_conflicting_pr_title_and_env_flags_return_exit_code_2(self):
        result = run_checker(
            "--pr-title",
            "feat: проверка",
            "--pr-title-env",
            "PR_TITLE",
            env={"PR_TITLE": "feat: проверка"},
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("нельзя одновременно указать", result.stderr)

    def test_kills_m8_missing_pr_title_env_var_returns_exit_code_2(self):
        result = run_checker("--pr-title-env", "UNSET_PR_TITLE_FOR_TEST")
        self.assertEqual(result.returncode, 2)
        self.assertIn("не задана", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_kills_m10_allowed_types_consistent_with_agents_and_contributing_docs(self):
        agents_types = extract_documented_types(ROOT / "AGENTS.md")
        contributing_types = extract_documented_types(ROOT / "CONTRIBUTING.md")
        self.assertEqual(CHECKER.ALLOWED_TYPES, agents_types)
        self.assertEqual(CHECKER.ALLOWED_TYPES, contributing_types)


if __name__ == "__main__":
    unittest.main()
