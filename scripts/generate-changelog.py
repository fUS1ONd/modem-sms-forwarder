#!/usr/bin/env python3
"""Строит детерминированный контекст из локальной истории Git и рендерит CHANGELOG.md через git-cliff."""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
from dataclasses import dataclass
from pathlib import Path

PR_MERGE_RE = re.compile(r"^Merge pull request #(\d+) from ([^\s]+)$")
SEMVER_TAG_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
CONVENTIONAL_RE = re.compile(r"^([a-z]+)(?:\(([^)]+)\))?(!)?:\s+(.+)$")
EXPECTED_GIT_CLIFF_VERSION = "2.14.2"

FIELD_SEP = "\x1f"
RECORD_SEP = "\x1e"


class ChangelogError(RuntimeError):
    """Ошибка проверки или формирования истории изменений."""


@dataclass(frozen=True)
class CommitInfo:
    sha: str
    parents: tuple[str, ...]
    author_name: str
    author_email: str
    author_ts: int
    committer_name: str
    committer_email: str
    committer_ts: int
    subject: str
    body: str


@dataclass(frozen=True)
class TagInfo:
    name: str
    version_key: tuple[int, int, int]
    commit_sha: str
    timestamp: int


def clean_subprocess_env() -> dict[str, str]:
    env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    env["LANG"] = "C.UTF-8"
    env["LC_ALL"] = "C.UTF-8"
    env["TZ"] = "UTC"
    return env


def run_git(
    repo: Path,
    *args: str,
    stdin_data: str | None = None,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(
        ["git", "-C", str(repo), *args],
        input=stdin_data,
        env=clean_subprocess_env(),
        text=True,
        capture_output=True,
    )
    if check and proc.returncode != 0:
        raise ChangelogError(f"Команда git {' '.join(args)} завершилась с кодом {proc.returncode}")
    return proc


def load_type_groups(config_path: Path) -> dict[str, str]:
    if not config_path.is_file():
        raise ChangelogError(f"Не найден файл конфигурации: {config_path}")
    try:
        data = tomllib.loads(config_path.read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as exc:
        raise ChangelogError(f"Не удалось прочитать конфигурацию {config_path}: {exc}") from exc
    parsers = (data.get("git") or {}).get("commit_parsers")
    if not isinstance(parsers, list) or not parsers:
        raise ChangelogError("В конфигурации cliff.toml отсутствует непустой список [git].commit_parsers")
    type_groups: dict[str, str] = {}
    for item in parsers:
        if not isinstance(item, dict):
            continue
        pattern = item.get("message")
        group = item.get("group")
        if not isinstance(pattern, str) or not isinstance(group, str):
            continue
        match = re.fullmatch(r"\^([a-z]+)", pattern)
        if not match:
            raise ChangelogError(f"Неподдерживаемый шаблон типа в [git].commit_parsers: {pattern!r}")
        commit_type = match.group(1)
        if commit_type in type_groups:
            raise ChangelogError(f"Дублирующийся тип '{commit_type}' в [git].commit_parsers")
        type_groups[commit_type] = group
    if not type_groups:
        raise ChangelogError("В конфигурации cliff.toml не найдены правила соответствия типов разделам")
    return type_groups


def verify_git_cliff_version() -> None:
    if shutil.which("git-cliff") is None:
        raise ChangelogError("Не найден бинарь git-cliff в PATH; установите закреплённую версию из CONTRIBUTING.md")
    proc = subprocess.run(
        ["git-cliff", "--version"],
        env=clean_subprocess_env(),
        text=True,
        capture_output=True,
    )
    if proc.returncode != 0:
        raise ChangelogError(f"Команда git-cliff --version завершилась с кодом {proc.returncode}")
    version_line = proc.stdout.strip()
    expected = f"git-cliff {EXPECTED_GIT_CLIFF_VERSION}"
    if version_line != expected:
        raise ChangelogError(f"Ожидалась версия {expected}, найдена: {version_line or 'пустой вывод'}")


def ensure_full_history(repo: Path) -> None:
    shallow = run_git(repo, "rev-parse", "--is-shallow-repository").stdout.strip()
    if shallow == "true":
        raise ChangelogError(
            "История Git неполная (shallow clone); получите полную историю (git fetch --unshallow) и повторите запуск"
        )


def resolve_repo_url(repo: Path, explicit: str | None) -> str:
    if explicit:
        return explicit.rstrip("/")
    proc = run_git(repo, "config", "--get", "remote.origin.url", check=False)
    if proc.returncode != 0 or not proc.stdout.strip():
        raise ChangelogError("Не задан remote.origin.url и не передан --repo-url")
    raw = proc.stdout.strip()
    https_match = re.match(r"^https://github\.com/([^/]+/[^/]+?)(?:\.git)?/?$", raw)
    if https_match:
        return f"https://github.com/{https_match.group(1)}"
    ssh_match = re.match(r"^git@github\.com:([^/]+/[^/]+?)(?:\.git)?$", raw)
    if ssh_match:
        return f"https://github.com/{ssh_match.group(1)}"
    raise ChangelogError("Не удалось определить GitHub URL из remote.origin.url; передайте --repo-url явно")


def read_release_tags(repo: Path) -> list[TagInfo]:
    fmt = FIELD_SEP.join(
        [
            "%(refname:short)",
            "%(objecttype)",
            "%(objectname)",
            "%(*objecttype)",
            "%(*objectname)",
            "%(taggerdate:unix)",
            "%(*committerdate:unix)",
            "%(committerdate:unix)",
        ]
    )
    out = run_git(repo, "for-each-ref", f"--format={fmt}", "refs/tags").stdout
    tags: list[TagInfo] = []
    seen_commits: dict[str, str] = {}
    for line in out.splitlines():
        if not line:
            continue
        parts = line.split(FIELD_SEP)
        if len(parts) != 8:
            raise ChangelogError("Не удалось разобрать метаданные тегов Git")
        name, obj_type, obj_sha, peeled_type, peeled_sha, tagger_ts, peeled_ts, commit_ts = parts
        match = SEMVER_TAG_RE.match(name)
        if not match:
            continue
        if obj_type == "tag":
            if peeled_type != "commit":
                raise ChangelogError(f"Тег выпуска {name} должен указывать на коммит, получено: {peeled_type or 'неизвестно'}")
            target_sha = peeled_sha
            raw_ts = tagger_ts or peeled_ts
        elif obj_type == "commit":
            target_sha = obj_sha
            raw_ts = commit_ts
        else:
            raise ChangelogError(f"Тег выпуска {name} должен указывать на коммит, получено: {obj_type}")
        if not target_sha or not raw_ts:
            raise ChangelogError(f"Не удалось определить коммит или дату для тега {name}")
        if target_sha in seen_commits:
            raise ChangelogError(
                f"Неоднозначная граница версий: теги {seen_commits[target_sha]} и {name} указывают на один коммит"
            )
        seen_commits[target_sha] = name
        version_key = (int(match.group(1)), int(match.group(2)), int(match.group(3)))
        tags.append(TagInfo(name=name, version_key=version_key, commit_sha=target_sha, timestamp=int(raw_ts)))
    if not tags:
        raise ChangelogError("В репозитории не найдено ни одного тега выпуска формата vX.Y.Z")
    tags.sort(key=lambda tag: tag.version_key)
    return tags


def load_commits(repo: Path, shas: list[str]) -> dict[str, CommitInfo]:
    if not shas:
        return {}
    fmt = FIELD_SEP.join(["%H", "%P", "%an", "%ae", "%at", "%cn", "%ce", "%ct", "%s", "%b"]) + RECORD_SEP
    raw = run_git(
        repo,
        "log",
        "--no-walk",
        "--stdin",
        "--no-notes",
        f"--format={fmt}",
        stdin_data="\n".join(shas) + "\n",
    ).stdout
    commits: dict[str, CommitInfo] = {}
    for record in raw.split(RECORD_SEP):
        record = record.strip("\n")
        if not record:
            continue
        parts = record.split(FIELD_SEP, 9)
        if len(parts) != 10:
            raise ChangelogError("Не удалось разобрать запись коммита из Git")
        sha, parents_raw, an, ae, at, cn, ce, ct, subject, body = parts
        parents = tuple(p for p in parents_raw.split() if p)
        commits[sha] = CommitInfo(
            sha=sha,
            parents=parents,
            author_name=an,
            author_email=ae,
            author_ts=int(at),
            committer_name=cn,
            committer_email=ce,
            committer_ts=int(ct),
            subject=subject.strip(),
            body=body,
        )
    missing = set(shas) - set(commits)
    if missing:
        raise ChangelogError("Не удалось загрузить метаданные части коммитов выпуска")
    return commits


def ancestors_in_set(roots: tuple[str, ...], commits: dict[str, CommitInfo]) -> set[str]:
    visited: set[str] = set()
    stack = [sha for sha in roots if sha in commits]
    while stack:
        current = stack.pop()
        if current in visited:
            continue
        visited.add(current)
        for parent in commits[current].parents:
            if parent in commits and parent not in visited:
                stack.append(parent)
    return visited


def first_nonempty_line(text: str) -> str:
    for line in text.splitlines():
        stripped = line.strip()
        if stripped:
            return stripped
    return ""


def parse_conventional(raw_title: str, label: str, type_groups: dict[str, str]) -> tuple[str, str | None, bool, str]:
    match = CONVENTIONAL_RE.match(raw_title)
    if not match:
        raise ChangelogError(f"Некорректный формат заголовка у {label}: ожидается '<тип>: <результат>'")
    commit_type, scope, breaking_mark, description = match.groups()
    group = type_groups.get(commit_type)
    if group is None:
        raise ChangelogError(f"Неизвестный тип коммита '{commit_type}' у {label}")
    cleaned = description.strip()
    if not cleaned:
        raise ChangelogError(f"Пустое описание после типа у {label}")
    return group, scope, bool(breaking_mark), cleaned


def is_release_branch(source_ref: str) -> bool:
    return source_ref == "dev" or source_ref.split("/", 1)[-1] == "dev"


def build_commit_entry(
    commit: CommitInfo,
    raw_title: str,
    pr_number: int | None,
    label: str,
    type_groups: dict[str, str],
) -> dict[str, object]:
    group, scope, breaking, message = parse_conventional(raw_title, label, type_groups)
    empty_forge = {
        "username": None,
        "pr_author": None,
        "pr_title": None,
        "pr_number": None,
        "pr_numbers": [],
        "pr_labels": [],
        "is_first_time": False,
    }
    github = dict(empty_forge)
    if pr_number is not None:
        github["pr_number"] = pr_number
        github["pr_numbers"] = [pr_number]
        github["pr_title"] = message
    return {
        "id": commit.sha,
        "message": message,
        "body": None,
        "footers": [],
        "group": group,
        "breaking_description": None,
        "breaking": breaking,
        "scope": scope,
        "links": [],
        "author": {
            "name": commit.author_name,
            "email": commit.author_email,
            "timestamp": commit.author_ts,
        },
        "committer": {
            "name": commit.committer_name,
            "email": commit.committer_email,
            "timestamp": commit.committer_ts,
        },
        "conventional": True,
        "merge_commit": len(commit.parents) >= 2,
        "extra": {
            "pr_number": pr_number,
        },
        "github": github,
        "gitlab": dict(empty_forge),
        "gitea": dict(empty_forge),
        "bitbucket": dict(empty_forge),
        "azure_devops": dict(empty_forge),
        "raw_message": raw_title,
    }


def collect_release_entries(
    repo: Path,
    tag: TagInfo,
    prev_tag: TagInfo | None,
    type_groups: dict[str, str],
) -> list[dict[str, object]]:
    rev_range = tag.commit_sha if prev_tag is None else f"{prev_tag.commit_sha}..{tag.commit_sha}"
    shas = [line.strip() for line in run_git(repo, "rev-list", "--topo-order", rev_range).stdout.splitlines() if line.strip()]
    commits = load_commits(repo, shas)

    pr_merges: dict[str, tuple[int, str]] = {}
    side_branches: dict[str, set[str]] = {}
    for sha, commit in commits.items():
        if len(commit.parents) < 2:
            continue
        match = PR_MERGE_RE.match(commit.subject)
        if not match:
            continue
        pr_number = int(match.group(1))
        source_ref = match.group(2)
        pr_merges[sha] = (pr_number, source_ref)
        first_anc = ancestors_in_set((commit.parents[0],), commits)
        other_anc = ancestors_in_set(commit.parents[1:], commits)
        side_branches[sha] = other_anc - first_anc

    # Сводным считается PR, чья боковая ветка включает хотя бы один другой merge-коммит PR.
    # Выпускным считается PR продвижения ветки dev в main либо с префиксом release:.
    # Внутренние коммиты любого PR без вложенных PR (включая листовые release:-PR) подавляются.
    excluded_prs: set[str] = set()
    internal_of_leaf_prs: set[str] = set()
    for sha, (pr_number, source_ref) in pr_merges.items():
        nested_prs = side_branches[sha].intersection(pr_merges)
        if not nested_prs:
            internal_of_leaf_prs.update(side_branches[sha])
        title_line = first_nonempty_line(commits[sha].body)
        if nested_prs or is_release_branch(source_ref) or title_line.startswith("release:"):
            excluded_prs.add(sha)

    leaf_prs = set(pr_merges) - excluded_prs

    selected: list[tuple[int, str, dict[str, object]]] = []
    for sha in leaf_prs:
        commit = commits[sha]
        pr_number, _ = pr_merges[sha]
        title = first_nonempty_line(commit.body)
        if not title:
            raise ChangelogError(
                f"У PR #{pr_number} ({sha[:7]}) отсутствует описание заголовка в сообщении слияния"
            )
        entry = build_commit_entry(commit, title, pr_number, f"PR #{pr_number} ({sha[:7]})", type_groups)
        selected.append((commit.committer_ts, sha, entry))

    for sha, commit in commits.items():
        if len(commit.parents) >= 2:
            continue
        if sha in internal_of_leaf_prs:
            continue
        if commit.subject.startswith("release:"):
            continue
        entry = build_commit_entry(commit, commit.subject, None, f"коммита {sha[:7]}", type_groups)
        selected.append((commit.committer_ts, sha, entry))

    # Стабильный хронологический порядок от ранних изменений к поздним; SHA снимает ничьи.
    selected.sort(key=lambda item: (item[0], item[1]))
    return [entry for _, _, entry in selected]


def empty_release_stub(tag: TagInfo) -> dict[str, object]:
    return {
        "version": tag.name,
        "message": None,
        "commits": [],
        "commit_id": tag.commit_sha,
        "timestamp": tag.timestamp,
        "previous": None,
        "repository": None,
        "commit_range": None,
        "submodule_commits": {},
        "statistics": None,
        "extra": None,
        "bump_type": None,
        "github": {"contributors": []},
        "gitlab": {"contributors": []},
        "gitea": {"contributors": []},
        "bitbucket": {"contributors": []},
        "azure_devops": {"contributors": []},
    }


def build_context(repo: Path, repo_url: str, type_groups: dict[str, str]) -> list[dict[str, object]]:
    tags = read_release_tags(repo)
    releases: list[dict[str, object]] = []
    prev_tag: TagInfo | None = None
    for tag in tags:
        if prev_tag is not None:
            anc = run_git(
                repo,
                "merge-base",
                "--is-ancestor",
                tag.commit_sha,
                prev_tag.commit_sha,
                check=False,
            )
            if anc.returncode == 0:
                raise ChangelogError(
                    f"Неоднозначная граница версий: тег {tag.name} указывает на предка {prev_tag.name}"
                )
            if anc.returncode != 1:
                raise ChangelogError(f"Не удалось проверить порядок тегов {prev_tag.name} и {tag.name}")
        entries = collect_release_entries(repo, tag, prev_tag, type_groups)
        releases.append(
            {
                "version": tag.name,
                "message": None,
                "commits": entries,
                "commit_id": tag.commit_sha,
                "timestamp": tag.timestamp,
                "previous": empty_release_stub(prev_tag) if prev_tag is not None else None,
                "repository": None,
                "commit_range": None,
                "submodule_commits": {},
                "statistics": None,
                "extra": {"repo_url": repo_url},
                "bump_type": None,
                "github": {"contributors": []},
                "gitlab": {"contributors": []},
                "gitea": {"contributors": []},
                "bitbucket": {"contributors": []},
                "azure_devops": {"contributors": []},
            }
        )
        prev_tag = tag
    releases.reverse()
    return releases


def render_changelog(context: list[dict[str, object]], config_path: Path, output_path: Path) -> None:
    verify_git_cliff_version()
    if not config_path.is_file():
        raise ChangelogError(f"Не найден файл конфигурации: {config_path}")

    output_path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output_path.parent, prefix=".changelog-build-") as work_dir:
        work_path = Path(work_dir)
        context_path = work_path / "context.json"
        rendered_path = work_path / "CHANGELOG.md"
        context_path.write_text(json.dumps(context, ensure_ascii=False, sort_keys=True), encoding="utf-8")

        proc = subprocess.run(
            [
                "git-cliff",
                "--offline",
                "--config",
                str(config_path),
                "--from-context",
                str(context_path),
                "--output",
                str(rendered_path),
            ],
            env=clean_subprocess_env(),
            text=True,
            capture_output=True,
        )
        if proc.returncode != 0:
            raise ChangelogError(f"git-cliff завершился с кодом {proc.returncode}: {proc.stderr.strip()}")
        if not rendered_path.is_file() or rendered_path.stat().st_size == 0:
            raise ChangelogError("git-cliff сформировал пустой CHANGELOG.md")

        # Атомарная замена в той же директории защищает прежний файл от частичной перезаписи.
        with rendered_path.open("rb") as rendered_file:
            os.fsync(rendered_file.fileno())
        os.chmod(rendered_path, 0o644)
        os.replace(rendered_path, output_path)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Генерация CHANGELOG.md из локальной истории Git через git-cliff")
    parser.add_argument("--repo", type=Path, default=Path("."), help="Путь к Git-репозиторию")
    parser.add_argument("--config", type=Path, default=Path("cliff.toml"), help="Путь к конфигурации cliff.toml")
    parser.add_argument("--output", type=Path, default=Path("CHANGELOG.md"), help="Путь к выходному CHANGELOG.md")
    parser.add_argument("--repo-url", default=None, help="HTTPS URL репозитория GitHub для формирования ссылок")
    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    repo = args.repo.resolve()
    config_path = args.config.resolve()
    output_path = args.output.resolve()
    try:
        ensure_full_history(repo)
        repo_url = resolve_repo_url(repo, args.repo_url)
        type_groups = load_type_groups(config_path)
        context = build_context(repo, repo_url, type_groups)
        render_changelog(context, config_path, output_path)
    except ChangelogError as exc:
        print(f"Ошибка генерации CHANGELOG.md: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
