#!/usr/bin/env python3
"""Проверка формата заголовков PR и новых обычных коммитов."""

import argparse
import os
import re
import subprocess
import sys
from typing import Optional

ALLOWED_TYPES = (
    "feat",
    "fix",
    "docs",
    "refactor",
    "perf",
    "test",
    "build",
    "ci",
    "chore",
    "style",
    "revert",
)

ALLOWED_TYPES_TEXT = ", ".join(ALLOWED_TYPES)
FORMAT_HINT = "Ожидается формат: <type>: <результат по-русски> без точки в конце."
MACHINE_MERGE_RE = re.compile(
    r"^Merge (?:pull request #\d+|branch |remote-tracking branch |tag |commit |made by )"
)


def first_line(text: str) -> str:
    if not text:
        return ""
    # Режем только по LF (с учётом CRLF), чтобы \r в середине строки и Unicode-разделители
    # не обрезали заголовок и не скрывали конечную точку.
    line = text.split("\n", 1)[0]
    if line.endswith("\r"):
        line = line[:-1]
    return line


def validate_title(raw_title: str) -> Optional[str]:
    title = first_line(raw_title)

    if not title or not title.strip():
        return f"пустое описание (заголовок не должен быть пустым). {FORMAT_HINT}"

    if ": " not in title:
        return (
            "неверный разделитель (после типа требуется двоеточие и пробел ': '). "
            f"{FORMAT_HINT}"
        )

    commit_type, description = title.split(": ", 1)

    if ":" in commit_type:
        return (
            "неверный разделитель (после типа требуется двоеточие и пробел ': '). "
            f"{FORMAT_HINT}"
        )

    if any(ch.isspace() for ch in commit_type):
        return (
            "неверный разделитель (лишний пробел перед ': ' или внутри типа). "
            f"{FORMAT_HINT}"
        )

    if commit_type not in ALLOWED_TYPES:
        return (
            f"неизвестный тип '{commit_type}' (допустимые типы: {ALLOWED_TYPES_TEXT}). "
            f"{FORMAT_HINT}"
        )

    if not description.strip():
        return f"пустое описание после '{commit_type}: '. {FORMAT_HINT}"

    if description.rstrip().endswith("."):
        return f"точка в конце заголовка недопустима. {FORMAT_HINT}"

    return None


def read_commit_range(commit_range: str) -> list[tuple[str, str]]:
    if ".." not in commit_range or "..." in commit_range:
        raise ValueError(
            f"неверный формат диапазона '{commit_range}' (ожидается <base>..<head>)"
        )

    base, head = commit_range.split("..", 1)
    if (
        not base
        or not head
        or ".." in head
        or base.startswith("-")
        or head.startswith("-")
    ):
        raise ValueError(
            f"неверный формат диапазона '{commit_range}' (ожидается <base>..<head>)"
        )

    proc = subprocess.run(
        [
            "git",
            "log",
            "--no-merges",
            "--format=%H%x1f%s%x00",
            "--end-of-options",
            f"{base}..{head}",
        ],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if proc.returncode != 0:
        detail = proc.stderr.strip() or proc.stdout.strip() or "ошибка git log"
        raise RuntimeError(f"не удалось получить коммиты диапазона '{commit_range}': {detail}")

    commits: list[tuple[str, str]] = []
    for record in proc.stdout.split("\x00"):
        record = record.lstrip("\n")
        if not record or "\x1f" not in record:
            continue
        sha, subject = record.split("\x1f", 1)
        commits.append((sha.strip(), subject))
    return commits


def check_pr_title(pr_title: str) -> int:
    error = validate_title(pr_title)
    if error is None:
        return 0
    shown = first_line(pr_title)
    print(f"Ошибка заголовка PR: {error}", file=sys.stderr)
    print(f"  Заголовок: {shown!r}", file=sys.stderr)
    return 1


def check_commit_range(commit_range: str) -> int:
    try:
        commits = read_commit_range(commit_range)
    except (ValueError, RuntimeError, OSError) as exc:
        print(f"Ошибка проверки коммитов: {exc}", file=sys.stderr)
        return 1

    errors: list[tuple[str, str, str]] = []
    for sha, subject in commits:
        if MACHINE_MERGE_RE.match(subject):
            continue
        error = validate_title(subject)
        if error is not None:
            errors.append((sha, subject, error))

    if not errors:
        return 0

    for sha, subject, error in errors:
        print(f"Ошибка коммита {sha}: {error}", file=sys.stderr)
        print(f"  Заголовок: {subject!r}", file=sys.stderr)
    return 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Проверяет заголовки PR и новых обычных коммитов."
    )
    parser.add_argument(
        "--pr-title",
        dest="pr_title",
        default=None,
        help="Проверить указанный заголовок PR.",
    )
    parser.add_argument(
        "--pr-title-env",
        dest="pr_title_env",
        default=None,
        help="Имя переменной окружения с заголовком PR.",
    )
    parser.add_argument(
        "--commit-range",
        dest="commit_range",
        default=None,
        help="Проверить новые обычные коммиты в диапазоне <base>..<head>.",
    )
    return parser


def main(argv: Optional[list[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    has_pr_title_arg = args.pr_title is not None
    has_pr_title_env = args.pr_title_env is not None
    has_commit_range = args.commit_range is not None

    if has_pr_title_arg and has_pr_title_env:
        print(
            "Ошибка запуска: нельзя одновременно указать --pr-title и --pr-title-env.",
            file=sys.stderr,
        )
        return 2

    if not (has_pr_title_arg or has_pr_title_env or has_commit_range):
        if "PR_TITLE" in os.environ:
            has_pr_title_env = True
            args.pr_title_env = "PR_TITLE"
        else:
            print(
                "Ошибка запуска: укажите --pr-title, --pr-title-env, --commit-range "
                "или задайте переменную окружения PR_TITLE.",
                file=sys.stderr,
            )
            return 2

    exit_code = 0

    if has_pr_title_arg:
        if check_pr_title(args.pr_title) != 0:
            exit_code = 1
    elif has_pr_title_env:
        if args.pr_title_env not in os.environ:
            print(
                f"Ошибка запуска: переменная окружения '{args.pr_title_env}' не задана.",
                file=sys.stderr,
            )
            return 2
        if check_pr_title(os.environ[args.pr_title_env]) != 0:
            exit_code = 1

    if has_commit_range:
        if check_commit_range(args.commit_range) != 0:
            exit_code = 1

    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
