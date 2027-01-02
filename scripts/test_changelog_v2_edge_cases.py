#!/usr/bin/env python3
"""Граничные, генеративные и мутационные проверки подготовки и сверки CHANGELOG.md (#41)."""

from __future__ import annotations

import os
import random
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GENERATOR = ROOT / "scripts" / "generate-changelog.py"
CLIFF_CONFIG = ROOT / "cliff.toml"
SYNTH_URL = "https://github.com/example/synthetic-v2"


def base_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {
        "PATH": os.environ.get("PATH", ""),
        "HOME": os.environ.get("HOME", ""),
        "LANG": "C.UTF-8",
        "LC_ALL": "C.UTF-8",
    }
    if extra:
        env.update(extra)
    return env


def git_run(repo: Path, *args: str, ts: str = "2026-10-01T10:00:00+00:00") -> str:
    env = base_env(
        {
            "GIT_AUTHOR_NAME": "Test Author",
            "GIT_AUTHOR_EMAIL": "test@example.invalid",
            "GIT_COMMITTER_NAME": "Test Author",
            "GIT_COMMITTER_EMAIL": "test@example.invalid",
            "GIT_AUTHOR_DATE": ts,
            "GIT_COMMITTER_DATE": ts,
        }
    )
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
    file_path.parent.mkdir(parents=True, exist_ok=True)
    file_path.write_text(content, encoding="utf-8")
    git_run(repo, "add", filename, ts=ts)
    git_run(repo, "commit", "-m", message, ts=ts)
    return git_run(repo, "rev-parse", "HEAD", ts=ts)


def write_cargo_toml(repo: Path, version: str) -> None:
    content = (
        "[package]\n"
        'name = "modem-sms-forwarder"\n'
        f'version = "{version}"\n'
        'edition = "2024"\n'
    )
    (repo / "Cargo.toml").write_text(content, encoding="utf-8")


def make_pr_merge(
    repo: Path,
    target_branch: str,
    source_branch: str,
    pr_number: int,
    title: str,
    ts: str,
    owner: str = "example",
) -> str:
    git_run(repo, "checkout", target_branch, ts=ts)
    message = f"Merge pull request #{pr_number} from {owner}/{source_branch}\n\n{title}"
    git_run(repo, "merge", "--no-ff", source_branch, "-m", message, ts=ts)
    return git_run(repo, "rev-parse", "HEAD", ts=ts)


def run_generator(
    repo: Path,
    output: Path | None = None,
    repo_url: str | None = SYNTH_URL,
    extra_args: list[str] | None = None,
    env_extra: dict[str, str] | None = None,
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
    return subprocess.run(cmd, env=base_env(env_extra), text=True, capture_output=True)


def extract_release_block(markdown: str, version: str) -> str:
    pattern = re.compile(
        rf"(^## {re.escape(version)} — \d{{4}}-\d{{2}}-\d{{2}}\n.*?)(?=^## |\Z)",
        re.MULTILINE | re.DOTALL,
    )
    match = pattern.search(markdown)
    if match is None:
        raise AssertionError(f"В журнале не найден раздел {version}")
    return match.group(1).rstrip("\n") + "\n"


class ChangelogV2EdgeCaseTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp_path = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    # --- Catching-тесты (кандидаты на тихие дефекты) ---

    def test_promotion_pr_by_service_title_from_non_dev_branch_preserves_direct_commits(self) -> None:
        """PR с документированным заголовком продвижения dev в main из ветки не 'dev' не должен терять прямые коммиты."""
        repo = self.tmp_path / "promo-non-dev"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        write_cargo_toml(repo, "0.1.0")
        git_run(repo, "add", "Cargo.toml")
        git_run(repo, "commit", "-m", "feat: базовый функционал", ts="2026-10-01T10:00:00+00:00")
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts="2026-10-01T10:05:00+00:00")

        git_run(repo, "checkout", "-b", "release/v0.2.0", ts="2026-10-02T10:00:00+00:00")
        direct_sha = make_commit(
            repo,
            "feature.txt",
            "ok\n",
            "feat: важное прямое изменение выпуска",
            "2026-10-02T11:00:00+00:00",
        )
        write_cargo_toml(repo, "0.2.0")
        git_run(repo, "add", "Cargo.toml")
        git_run(repo, "commit", "-m", "chore: подготовить выпуск v0.2.0", ts="2026-10-02T12:00:00+00:00")

        make_pr_merge(
            repo,
            "main",
            "release/v0.2.0",
            20,
            "chore: продвинуть dev в main для v0.2.0",
            "2026-10-03T10:00:00+00:00",
        )
        git_run(repo, "tag", "-a", "v0.2.0", "-m", "v0.2.0", ts="2026-10-03T10:05:00+00:00")

        out = self.tmp_path / "promo-non-dev.md"
        res = run_generator(repo, out)
        self.assertEqual(res.returncode, 0, f"stderr: {res.stderr}")
        v020 = extract_release_block(out.read_text(encoding="utf-8"), "v0.2.0")
        self.assertIn("важное прямое изменение выпуска", v020)
        self.assertIn(f"/commit/{direct_sha})", v020)
        self.assertNotIn("/pull/20)", v020)

    def test_orphan_release_tag_without_common_ancestor_fails_and_preserves_file(self) -> None:
        """Тег v0.2.0 на несвязанной orphan-ветке (без общего предка с v0.1.0) должен падать как неоднозначная граница."""
        repo = self.tmp_path / "orphan-tag"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        write_cargo_toml(repo, "0.1.0")
        git_run(repo, "add", "Cargo.toml")
        git_run(repo, "commit", "-m", "feat: первая ветка", ts="2026-10-01T10:00:00+00:00")
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts="2026-10-01T10:05:00+00:00")

        git_run(repo, "checkout", "--orphan", "unrelated", ts="2026-10-02T10:00:00+00:00")
        write_cargo_toml(repo, "0.2.0")
        git_run(repo, "add", "Cargo.toml")
        git_run(repo, "commit", "-m", "feat: несвязанная история", ts="2026-10-02T10:00:00+00:00")
        git_run(repo, "tag", "-a", "v0.2.0", "-m", "v0.2.0", ts="2026-10-02T10:05:00+00:00")

        out = self.tmp_path / "orphan-tag.md"
        sentinel = b"KEEP ORPHAN TAG\n"
        out.write_bytes(sentinel)

        res = run_generator(repo, out)
        self.assertNotEqual(res.returncode, 0, "Тег v0.2.0 без общего предка с v0.1.0 прошёл без ошибки")
        self.assertIn("общего предка", res.stderr)
        self.assertEqual(out.read_bytes(), sentinel)

    def test_invalid_utf8_cargo_toml_fails_with_changelog_error_without_traceback(self) -> None:
        """Невалидный UTF-8 в Cargo.toml должен давать понятную ошибку ChangelogError, а не сырой traceback."""
        repo = self.tmp_path / "bad-utf8-cargo"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        make_commit(repo, "a.txt", "1\n", "feat: старт", "2026-10-01T10:00:00+00:00")
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts="2026-10-01T10:05:00+00:00")
        (repo / "Cargo.toml").write_bytes(b"\xff\xfe[package]\nversion = \"0.2.0\"\n")

        out = self.tmp_path / "bad-utf8.md"
        sentinel = b"KEEP UTF8\n"
        out.write_bytes(sentinel)

        res = run_generator(repo, out)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("Ошибка генерации CHANGELOG.md:", res.stderr)
        self.assertNotIn("Traceback (most recent call last):", res.stderr)
        self.assertEqual(out.read_bytes(), sentinel)

    def test_leading_zero_version_in_cargo_toml_is_rejected(self) -> None:
        """Версия с ведущими нулями (0.02.0) нарушает SemVer X.Y.Z и не должна приниматься."""
        repo = self.tmp_path / "leading-zero"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        write_cargo_toml(repo, "0.1.0")
        git_run(repo, "add", "Cargo.toml")
        git_run(repo, "commit", "-m", "feat: старт", ts="2026-10-01T10:00:00+00:00")
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts="2026-10-01T10:05:00+00:00")
        write_cargo_toml(repo, "0.02.0")
        git_run(repo, "add", "Cargo.toml")
        git_run(repo, "commit", "-m", "feat: вторая версия", ts="2026-10-02T10:00:00+00:00")

        out = self.tmp_path / "leading-zero.md"
        sentinel = b"KEEP LEADING ZERO\n"
        out.write_bytes(sentinel)

        res = run_generator(repo, out)
        self.assertNotEqual(res.returncode, 0, "Версия '0.02.0' с ведущим нулём не была отклонена")
        self.assertEqual(out.read_bytes(), sentinel)

    # --- Property-based (генеративный) тест многоверсионного жизненного цикла ---

    def test_pbt_multi_release_lifecycle_sections_and_check_invariants(self) -> None:
        """На случайных графах из 3 релизов (v0.1.0 -> v0.2.0 -> v0.3.0) выполняются инварианты жизненного цикла, --section и --check."""
        regular_types = ["feat", "fix", "docs", "chore", "ci", "build", "refactor"]
        for seed in (41, 82, 123):
            rng = random.Random(seed)
            repo = self.tmp_path / f"pbt-v2-{seed}"
            repo.mkdir()
            git_run(repo, "init", "-b", "main")

            pr_num = 1
            step = 0

            def next_ts() -> str:
                nonlocal step
                step += 1
                day = 1 + (step // 18)
                hour = step % 18
                return f"2026-10-{day:02d}T{hour:02d}:00:00+00:00"

            write_cargo_toml(repo, "0.0.1")
            git_run(repo, "add", "Cargo.toml")
            git_run(repo, "commit", "-m", "chore: инициализировать репозиторий", ts=next_ts())
            git_run(repo, "checkout", "-b", "dev", ts=next_ts())

            release_versions = ["0.1.0", "0.2.0", "0.3.0"]
            expected_prs_by_rel: dict[str, set[int]] = {}
            forbidden_prs_by_rel: dict[str, set[int]] = {}
            expected_direct_by_rel: dict[str, set[str]] = {}
            forbidden_markers: set[str] = set()

            for idx, ver in enumerate(release_versions):
                tag_name = f"v{ver}"
                expected_prs_by_rel[tag_name] = set()
                forbidden_prs_by_rel[tag_name] = set()
                expected_direct_by_rel[tag_name] = set()

                git_run(repo, "checkout", "dev", ts=next_ts())

                # 1-2 листовых PR (один может быть вложен в сводный)
                if rng.choice([True, False]):
                    bundle = f"feat/bundle-{idx}"
                    git_run(repo, "checkout", "-b", bundle, "dev", ts=next_ts())
                    leaf = f"feat/leaf-{idx}"
                    git_run(repo, "checkout", "-b", leaf, bundle, ts=next_ts())
                    inner_marker = f"inner-{seed}-{idx}"
                    make_commit(repo, f"in_{idx}.txt", inner_marker, f"fix: {inner_marker}", next_ts())
                    forbidden_markers.add(inner_marker)
                    leaf_pr = pr_num
                    pr_num += 1
                    make_pr_merge(
                        repo,
                        bundle,
                        leaf,
                        leaf_pr,
                        f"{rng.choice(regular_types)}: листовой PR {leaf_pr} релиза {ver}",
                        next_ts(),
                    )
                    expected_prs_by_rel[tag_name].add(leaf_pr)
                    bundle_pr = pr_num
                    pr_num += 1
                    make_pr_merge(repo, "dev", bundle, bundle_pr, f"feat: сводный PR {bundle_pr}", next_ts())
                    forbidden_prs_by_rel[tag_name].add(bundle_pr)
                else:
                    leaf = f"feat/direct-pr-{idx}"
                    git_run(repo, "checkout", "-b", leaf, "dev", ts=next_ts())
                    inner_marker = f"inner-direct-{seed}-{idx}"
                    make_commit(repo, f"ind_{idx}.txt", inner_marker, f"refactor: {inner_marker}", next_ts())
                    forbidden_markers.add(inner_marker)
                    leaf_pr = pr_num
                    pr_num += 1
                    make_pr_merge(
                        repo,
                        "dev",
                        leaf,
                        leaf_pr,
                        f"{rng.choice(regular_types)}: PR {leaf_pr} релиза {ver}",
                        next_ts(),
                    )
                    expected_prs_by_rel[tag_name].add(leaf_pr)

                # Прямой коммит на dev
                direct_type = rng.choice(regular_types)
                d_sha = make_commit(
                    repo,
                    f"dir_{idx}.txt",
                    f"{seed}-{idx}",
                    f"{direct_type}: прямое изменение {idx} для {ver}",
                    next_ts(),
                )
                expected_direct_by_rel[tag_name].add(d_sha)

                # Подготовка версии через листовой служебный PR
                prep_branch = f"chore/prep-{ver}"
                git_run(repo, "checkout", "-b", prep_branch, "dev", ts=next_ts())
                write_cargo_toml(repo, ver)
                git_run(repo, "add", "Cargo.toml")
                prep_inner = f"bump-cargo-{seed}-{idx}"
                git_run(repo, "commit", "-m", f"chore: {prep_inner}", ts=next_ts())
                forbidden_markers.add(prep_inner)
                prep_pr = pr_num
                pr_num += 1
                make_pr_merge(repo, "dev", prep_branch, prep_pr, f"chore: подготовить выпуск {tag_name}", next_ts())
                forbidden_prs_by_rel[tag_name].add(prep_pr)

                # Состояние A: на dev до слияния в main и до тега
                out_dev = self.tmp_path / f"pbt-{seed}-{ver}-dev.md"
                r_dev = run_generator(repo, out_dev, env_extra={"TZ": "America/New_York", "LANG": "C"})
                self.assertEqual(r_dev.returncode, 0, f"seed={seed} ver={ver} dev stderr: {r_dev.stderr}")
                bytes_dev = out_dev.read_bytes()

                # Состояние B: продвижение dev -> main (merge-коммит main НЕ в предках dev)
                promo_pr = pr_num
                pr_num += 1
                make_pr_merge(
                    repo,
                    "main",
                    "dev",
                    promo_pr,
                    f"chore: продвинуть dev в main для {tag_name}",
                    f"2026-11-{idx + 1:02d}T12:00:00+00:00",
                )
                forbidden_prs_by_rel[tag_name].add(promo_pr)

                out_main = self.tmp_path / f"pbt-{seed}-{ver}-main.md"
                r_main = run_generator(repo, out_main, env_extra={"TZ": "Asia/Tokyo"})
                self.assertEqual(r_main.returncode, 0, f"seed={seed} ver={ver} main stderr: {r_main.stderr}")
                self.assertEqual(out_main.read_bytes(), bytes_dev, f"seed={seed} ver={ver}: расхождение dev vs main")

                # Состояние C: после постановки аннотированного тега в другой день
                git_run(
                    repo,
                    "tag",
                    "-a",
                    tag_name,
                    "-m",
                    f"chore: выпустить {tag_name}",
                    ts=f"2026-12-{idx + 1:02d}T23:55:00+00:00",
                )
                out_tag = self.tmp_path / f"pbt-{seed}-{ver}-tag.md"
                r_tag = run_generator(repo, out_tag, env_extra={"TZ": "Pacific/Kiritimati"})
                self.assertEqual(r_tag.returncode, 0, f"seed={seed} ver={ver} tag stderr: {r_tag.stderr}")
                self.assertEqual(out_tag.read_bytes(), bytes_dev, f"seed={seed} ver={ver}: расхождение dev vs tag")

                # Проверка --check на точном совпадении
                r_chk = run_generator(repo, out_tag, extra_args=["--check"])
                self.assertEqual(r_chk.returncode, 0, f"seed={seed} ver={ver} --check stderr: {r_chk.stderr}")

            # Итоговая проверка всех 3 разделов через --section и --check --section
            final_full = (self.tmp_path / f"pbt-{seed}-0.3.0-tag.md").read_text(encoding="utf-8")
            self.assertLess(final_full.index("## v0.3.0"), final_full.index("## v0.2.0"))
            self.assertLess(final_full.index("## v0.2.0"), final_full.index("## v0.1.0"))
            self.assertIn(f"{SYNTH_URL}/compare/v0.1.0...v0.2.0", final_full)
            self.assertIn(f"{SYNTH_URL}/compare/v0.2.0...v0.3.0", final_full)

            for marker in forbidden_markers:
                self.assertNotIn(marker, final_full)

            for ver in release_versions:
                tag_name = f"v{ver}"
                expected_block = extract_release_block(final_full, tag_name)
                r_sec = run_generator(repo, output=None, extra_args=["--section", tag_name])
                self.assertEqual(r_sec.returncode, 0, f"seed={seed} --section {tag_name} stderr: {r_sec.stderr}")
                self.assertEqual(r_sec.stdout, expected_block)

                sec_file = self.tmp_path / f"pbt-{seed}-{tag_name}-sec.md"
                sec_file.write_text(expected_block, encoding="utf-8")
                r_sec_chk = run_generator(repo, sec_file, extra_args=["--section", tag_name, "--check"])
                self.assertEqual(r_sec_chk.returncode, 0, f"stderr: {r_sec_chk.stderr}")

                for pr_id in expected_prs_by_rel[tag_name]:
                    self.assertEqual(expected_block.count(f"/pull/{pr_id})"), 1)
                for pr_id in forbidden_prs_by_rel[tag_name]:
                    self.assertNotIn(f"/pull/{pr_id})", expected_block)
                for sha in expected_direct_by_rel[tag_name]:
                    self.assertEqual(expected_block.count(f"/commit/{sha})"), 1)

    # --- Минимальные тесты, убивающие выживших мутантов (M1, M2, M6, M8) ---

    def test_service_title_with_trailing_suffix_is_not_excluded(self) -> None:
        """Коммит с суффиксом после 'chore: подготовить выпуск vX.Y.Z' не является служебным и сохраняется (убивает M1)."""
        repo = self.tmp_path / "m1-suffix"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        sha = make_commit(
            repo,
            "README.md",
            "doc\n",
            "chore: подготовить выпуск v0.1.0 и обновить README",
            "2026-10-01T10:00:00+00:00",
        )
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts="2026-10-01T10:05:00+00:00")

        out = self.tmp_path / "m1.md"
        res = run_generator(repo, out)
        self.assertEqual(res.returncode, 0, f"stderr: {res.stderr}")
        content = out.read_text(encoding="utf-8")
        self.assertIn("подготовить выпуск v0.1.0 и обновить README", content)
        self.assertIn(f"/commit/{sha})", content)

    def test_non_string_cargo_version_fails_with_changelog_error(self) -> None:
        """Нестроковое поле [package].version в Cargo.toml должно давать ChangelogError без traceback (убивает M2)."""
        repo = self.tmp_path / "m2-non-string"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        (repo / "Cargo.toml").write_text('[package]\nname = "demo"\nversion = { workspace = true }\n', encoding="utf-8")
        git_run(repo, "add", "Cargo.toml")
        git_run(repo, "commit", "-m", "feat: старт", ts="2026-10-01T10:00:00+00:00")
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts="2026-10-01T10:05:00+00:00")

        out = self.tmp_path / "m2.md"
        sentinel = b"KEEP M2\n"
        out.write_bytes(sentinel)

        res = run_generator(repo, out)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("Ошибка генерации CHANGELOG.md:", res.stderr)
        self.assertNotIn("Traceback (most recent call last):", res.stderr)
        self.assertEqual(out.read_bytes(), sentinel)

    def test_check_mode_detects_trailing_newline_drift(self) -> None:
        """Режим --check обязан ловить потерю конечного перевода строки без перезаписи файла (убивает M6)."""
        out = self.tmp_path / "m6.md"
        res_gen = run_generator(ROOT, out, repo_url="https://github.com/fUS1ONd/modem-sms-forwarder")
        self.assertEqual(res_gen.returncode, 0, f"stderr: {res_gen.stderr}")
        without_eof_nl = out.read_bytes().rstrip(b"\n")
        out.write_bytes(without_eof_nl)

        res_chk = run_generator(
            ROOT,
            out,
            repo_url="https://github.com/fUS1ONd/modem-sms-forwarder",
            extra_args=["--check"],
        )
        self.assertNotEqual(res_chk.returncode, 0, "--check пропустил отсутствие конечного перевода строки")
        self.assertEqual(out.read_bytes(), without_eof_nl)

    def test_check_with_section_without_output_fails_with_changelog_error(self) -> None:
        """Комбинация --check --section без --output должна давать ChangelogError, а не AssertionError (убивает M8)."""
        res = run_generator(
            ROOT,
            output=None,
            repo_url="https://github.com/fUS1ONd/modem-sms-forwarder",
            extra_args=["--check", "--section", "v0.1.0"],
        )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("Ошибка генерации CHANGELOG.md:", res.stderr)
        self.assertNotIn("Traceback (most recent call last):", res.stderr)


if __name__ == "__main__":
    unittest.main()
