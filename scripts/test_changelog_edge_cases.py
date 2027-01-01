#!/usr/bin/env python3
"""Граничные, генеративные и мутационные проверки scripts/generate-changelog.py."""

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
SYNTH_URL = "https://github.com/example/synthetic"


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
    output: Path,
    repo_url: str | None = SYNTH_URL,
    env_extra: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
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
    return subprocess.run(cmd, env=base_env(env_extra), text=True, capture_output=True)


class ChangelogEdgeCaseTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(dir=ROOT)
        self.tmp_path = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    # --- Красные catching-тесты (реальные тихие дефекты) ---

    def test_feature_branch_ending_with_dev_is_not_treated_as_release_promotion(self) -> None:
        """PR из ветки feat/dev не является продвижением dev -> main и не должен пропадать."""
        repo = self.tmp_path / "feat-dev-branch"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        make_commit(repo, "README.md", "init\n", "chore: создать проект", "2026-10-01T10:00:00+00:00")

        git_run(repo, "checkout", "-b", "feat/dev")
        make_commit(repo, "a.txt", "1\n", "feat: внутренний коммит ветки feat/dev", "2026-10-01T11:00:00+00:00")
        make_commit(repo, "b.txt", "2\n", "fix: внутренняя правка ветки feat/dev", "2026-10-01T11:10:00+00:00")
        pr_sha = make_pr_merge(
            repo,
            "main",
            "feat/dev",
            10,
            "feat: добавить режим разработки",
            "2026-10-01T12:00:00+00:00",
        )
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts="2026-10-01T12:05:00+00:00")

        out = self.tmp_path / "feat-dev.md"
        res = run_generator(repo, out)
        self.assertEqual(res.returncode, 0, f"stderr: {res.stderr}")
        content = out.read_text(encoding="utf-8")

        expected = (
            f"- добавить режим разработки "
            f"([#10]({SYNTH_URL}/pull/10), [{pr_sha[:7]}]({SYNTH_URL}/commit/{pr_sha}))"
        )
        self.assertIn(expected, content, "Листовой PR из ветки feat/dev пропал из CHANGELOG.md")
        self.assertNotIn("внутренний коммит ветки feat/dev", content)
        self.assertNotIn("внутренняя правка ветки feat/dev", content)

    def test_leaf_release_prep_pr_suppresses_its_internal_commits(self) -> None:
        """PR подготовки релиза (release: ...) не должен протекать внутренними коммитами в CHANGELOG.md."""
        repo = self.tmp_path / "release-prep-pr"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        make_commit(repo, "app.txt", "1\n", "feat: добавить основную функцию", "2026-10-01T10:00:00+00:00")

        git_run(repo, "checkout", "-b", "chore/prepare-v0.1.0")
        make_commit(
            repo,
            "Cargo.toml",
            '[package]\nname = "demo"\nversion = "0.1.0"\n',
            "chore: обновить версию в Cargo.toml",
            "2026-10-01T11:00:00+00:00",
        )
        make_commit(repo, "CHANGELOG.md", "draft\n", "chore: обновить CHANGELOG.md перед выпуском", "2026-10-01T11:05:00+00:00")
        make_pr_merge(
            repo,
            "main",
            "chore/prepare-v0.1.0",
            11,
            "release: подготовить v0.1.0",
            "2026-10-01T12:00:00+00:00",
        )
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts="2026-10-01T12:05:00+00:00")

        out = self.tmp_path / "release-prep.md"
        res = run_generator(repo, out)
        self.assertEqual(res.returncode, 0, f"stderr: {res.stderr}")
        content = out.read_text(encoding="utf-8")

        self.assertIn("добавить основную функцию", content)
        self.assertNotIn("подготовить v0.1.0", content)
        self.assertNotIn("обновить версию в Cargo.toml", content)
        self.assertNotIn("обновить CHANGELOG.md перед выпуском", content)

    def test_inverted_version_tags_fail_without_overwriting_existing_file(self) -> None:
        """Если тег v0.2.0 указывает на предка v0.1.0, генерация должна упасть и сохранить файл."""
        repo = self.tmp_path / "inverted-tags"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        make_commit(repo, "a.txt", "1\n", "feat: первое изменение", "2026-10-01T10:00:00+00:00")
        git_run(repo, "tag", "-a", "v0.2.0", "-m", "v0.2.0", ts="2026-10-01T10:05:00+00:00")
        make_commit(repo, "b.txt", "2\n", "feat: второе изменение", "2026-10-02T10:00:00+00:00")
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts="2026-10-02T10:05:00+00:00")

        out = self.tmp_path / "kept-inverted.md"
        sentinel = b"SENTINEL INVERTED\n"
        out.write_bytes(sentinel)

        res = run_generator(repo, out)
        self.assertNotEqual(res.returncode, 0, "Инвертированные теги v0.2.0 < v0.1.0 не вызвали ошибку")
        self.assertEqual(out.read_bytes(), sentinel, "Прежний CHANGELOG.md был перезаписан при ошибке")

    # --- Генеративные (property-based) тесты инвариантов ---

    def test_generated_nested_pr_graphs_preserve_invariants_and_determinism(self) -> None:
        """На случайных графах Git с 2 релизами и 3-уровневыми PR сохраняются инварианты и детерминизм."""
        types = ["feat", "fix", "docs", "chore", "ci", "refactor"]
        for seed in (101, 202, 303):
            rng = random.Random(seed)
            repo = self.tmp_path / f"gen-{seed}"
            repo.mkdir()
            git_run(repo, "init", "-b", "main")

            pr_counter = 1
            step = 0

            def next_ts() -> str:
                nonlocal step
                step += 1
                day = 1 + (step // 20)
                hour = step % 20
                return f"2026-10-{day:02d}T{hour:02d}:00:00+00:00"

            expected_leaf_prs: set[int] = set()
            forbidden_bundle_prs: set[int] = set()
            forbidden_internal_markers: set[str] = set()
            expected_direct_shas: set[str] = set()

            root_sha = make_commit(repo, "root.txt", f"{seed}\n", "chore: начальный коммит", next_ts())
            expected_direct_shas.add(root_sha)

            for rel_idx, version in enumerate(("v0.1.0", "v0.2.0")):
                dev_branch = f"dev-rel-{rel_idx}"
                git_run(repo, "checkout", "-b", dev_branch, "main", ts=next_ts())

                # Уровень 2 -> уровень 1 -> dev (трёхуровневая вложенность PR)
                top_branch = f"feat/top-{rel_idx}"
                git_run(repo, "checkout", "-b", top_branch, dev_branch, ts=next_ts())

                for mid_idx in range(2):
                    mid_branch = f"feat/mid-{rel_idx}-{mid_idx}"
                    git_run(repo, "checkout", "-b", mid_branch, top_branch, ts=next_ts())

                    leaf_branch = f"feat/leaf-{rel_idx}-{mid_idx}"
                    git_run(repo, "checkout", "-b", leaf_branch, mid_branch, ts=next_ts())
                    for c_idx in range(rng.randint(1, 2)):
                        marker = f"internal-{seed}-{rel_idx}-{mid_idx}-{c_idx}"
                        make_commit(
                            repo,
                            f"f_{rel_idx}_{mid_idx}_{c_idx}.txt",
                            marker,
                            f"{rng.choice(types)}: {marker}",
                            next_ts(),
                        )
                        forbidden_internal_markers.add(marker)

                    leaf_pr = pr_counter
                    pr_counter += 1
                    make_pr_merge(
                        repo,
                        mid_branch,
                        leaf_branch,
                        leaf_pr,
                        f"{rng.choice(types)}: листовой PR {leaf_pr} seed {seed}",
                        next_ts(),
                    )
                    expected_leaf_prs.add(leaf_pr)

                    mid_pr = pr_counter
                    pr_counter += 1
                    make_pr_merge(
                        repo,
                        top_branch,
                        mid_branch,
                        mid_pr,
                        f"feat: промежуточный сводный PR {mid_pr}",
                        next_ts(),
                    )
                    forbidden_bundle_prs.add(mid_pr)

                top_pr = pr_counter
                pr_counter += 1
                make_pr_merge(
                    repo,
                    dev_branch,
                    top_branch,
                    top_pr,
                    f"feat: верхний сводный PR {top_pr}",
                    next_ts(),
                )
                forbidden_bundle_prs.add(top_pr)

                # Прямой коммит на ветке выпуска
                direct_sha = make_commit(
                    repo,
                    f"direct_{rel_idx}.txt",
                    f"d-{seed}-{rel_idx}",
                    f"{rng.choice(types)}: прямой коммит {rel_idx} seed {seed}",
                    next_ts(),
                )
                expected_direct_shas.add(direct_sha)

                # Служебный прямой коммит release: не должен попадать в список
                make_commit(
                    repo,
                    f"ver_{rel_idx}.txt",
                    version,
                    f"release: подготовить {version}",
                    next_ts(),
                )

                # Продвижение dev -> main
                promo_pr = pr_counter
                pr_counter += 1
                git_run(repo, "checkout", "main", ts=next_ts())
                git_run(
                    repo,
                    "merge",
                    "--no-ff",
                    dev_branch,
                    "-m",
                    f"Merge pull request #{promo_pr} from example/dev\n\nrelease: продвинуть dev в main для {version}",
                    ts=next_ts(),
                )
                forbidden_bundle_prs.add(promo_pr)
                git_run(repo, "tag", "-a", version, "-m", f"release: {version}", ts=next_ts())

            out_a = self.tmp_path / f"gen-{seed}-a.md"
            out_b = self.tmp_path / f"gen-{seed}-b.md"
            r_a = run_generator(repo, out_a, env_extra={"TZ": "UTC"})
            r_b = run_generator(repo, out_b, env_extra={"TZ": "Pacific/Kiritimati"})
            self.assertEqual(r_a.returncode, 0, f"seed={seed} stderr: {r_a.stderr}")
            self.assertEqual(r_b.returncode, 0, f"seed={seed} stderr: {r_b.stderr}")
            self.assertEqual(out_a.read_bytes(), out_b.read_bytes(), f"Недетерминированный вывод при seed={seed}")

            text = out_a.read_text(encoding="utf-8")
            self.assertLess(text.index("## v0.2.0"), text.index("## v0.1.0"))
            self.assertIn(f"{SYNTH_URL}/compare/v0.1.0...v0.2.0", text)

            for pr_num in expected_leaf_prs:
                self.assertEqual(text.count(f"/pull/{pr_num})"), 1, f"PR #{pr_num} должен встречаться ровно 1 раз")
            for pr_num in forbidden_bundle_prs:
                self.assertNotIn(f"/pull/{pr_num})", text, f"Сводный/выпускной PR #{pr_num} попал в CHANGELOG.md")
            for marker in forbidden_internal_markers:
                self.assertNotIn(marker, text, f"Внутренний коммит {marker} протёк в CHANGELOG.md")
            for sha in expected_direct_shas:
                self.assertEqual(text.count(f"/commit/{sha})"), 1, f"Прямой коммит {sha[:7]} потерян или дублирован")

    def test_equal_timestamp_commits_are_deterministically_ordered_by_sha(self) -> None:
        """При совпадении времени коммитов порядок пунктов внутри раздела задаётся SHA."""
        repo = self.tmp_path / "tie-break"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        same_ts = "2026-10-01T10:00:00+00:00"
        shas = []
        for idx in range(6):
            shas.append(make_commit(repo, f"f{idx}.txt", f"payload-{idx}\n", f"feat: пункт {idx}", same_ts))
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts=same_ts)

        out = self.tmp_path / "tie-break.md"
        res = run_generator(repo, out)
        self.assertEqual(res.returncode, 0, f"stderr: {res.stderr}")
        content = out.read_text(encoding="utf-8")

        found_shas = re.findall(r"/commit/([0-9a-f]{40})\)", content)
        self.assertEqual(found_shas, sorted(shas), "Нарушен детерминированный tie-break по SHA")

    # --- Минимальные тесты, убивающие выживших мутантов ---

    def test_semver_tags_sort_numerically_and_newest_first(self) -> None:
        """Тег v0.10.0 должен идти выше v0.2.0 и сравниваться от v0.2.0 к v0.10.0 (убивает M1, M7)."""
        repo = self.tmp_path / "semver-order"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        make_commit(repo, "a.txt", "1\n", "feat: функция 2", "2026-10-01T10:00:00+00:00")
        git_run(repo, "tag", "-a", "v0.2.0", "-m", "v0.2.0", ts="2026-10-01T10:05:00+00:00")
        make_commit(repo, "b.txt", "2\n", "feat: функция 10", "2026-10-02T10:00:00+00:00")
        git_run(repo, "tag", "-a", "v0.10.0", "-m", "v0.10.0", ts="2026-10-02T10:05:00+00:00")

        out = self.tmp_path / "semver.md"
        res = run_generator(repo, out)
        self.assertEqual(res.returncode, 0, f"stderr: {res.stderr}")
        content = out.read_text(encoding="utf-8")

        self.assertLess(content.index("## v0.10.0"), content.index("## v0.2.0"))
        self.assertIn(f"{SYNTH_URL}/compare/v0.2.0...v0.10.0", content)

    def test_duplicate_tags_on_same_commit_fail_without_overwriting_file(self) -> None:
        """Два тега выпуска на одном коммите считаются неоднозначной границей версий (убивает M2)."""
        repo = self.tmp_path / "dup-tags"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        make_commit(repo, "a.txt", "1\n", "feat: база", "2026-10-01T10:00:00+00:00")
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts="2026-10-01T10:05:00+00:00")
        git_run(repo, "tag", "v0.1.1")

        out = self.tmp_path / "dup-kept.md"
        sentinel = b"KEEP DUP\n"
        out.write_bytes(sentinel)

        res = run_generator(repo, out)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("Неоднозначная граница версий", res.stderr)
        self.assertEqual(out.read_bytes(), sentinel)

    def test_release_prefix_pr_on_non_dev_branch_and_direct_release_commit_are_excluded(self) -> None:
        """PR с префиксом release: и прямой коммит release: исключаются из списка (убивает M4, M5)."""
        repo = self.tmp_path / "release-prefix"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        make_commit(repo, "a.txt", "1\n", "feat: рабочее изменение", "2026-10-01T10:00:00+00:00")
        make_commit(repo, "ver.txt", "0.1.0\n", "release: поднять версию", "2026-10-01T10:30:00+00:00")

        git_run(repo, "checkout", "-b", "chore/rel-tag")
        make_commit(repo, "rel.txt", "ok\n", "release: зафиксировать заметки", "2026-10-01T11:00:00+00:00")
        make_pr_merge(
            repo,
            "main",
            "chore/rel-tag",
            15,
            "release: подготовить выпуск v0.1.0",
            "2026-10-01T12:00:00+00:00",
        )
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts="2026-10-01T12:05:00+00:00")

        out = self.tmp_path / "release-prefix.md"
        res = run_generator(repo, out)
        self.assertEqual(res.returncode, 0, f"stderr: {res.stderr}")
        content = out.read_text(encoding="utf-8")

        self.assertIn("рабочее изменение", content)
        self.assertNotIn("/pull/15)", content)
        self.assertNotIn("поднять версию", content)
        self.assertNotIn("подготовить выпуск", content)

    def test_origin_ssh_url_is_resolved_without_explicit_repo_url(self) -> None:
        """URL вида git@github.com:owner/repo.git корректно извлекается из remote.origin.url (убивает M9)."""
        repo = self.tmp_path / "origin-ssh"
        repo.mkdir()
        git_run(repo, "init", "-b", "main")
        git_run(repo, "remote", "add", "origin", "git@github.com:example/modem-demo.git")
        sha = make_commit(repo, "a.txt", "1\n", "feat: проверка ssh origin", "2026-10-01T10:00:00+00:00")
        git_run(repo, "tag", "-a", "v0.1.0", "-m", "v0.1.0", ts="2026-10-01T10:05:00+00:00")

        out = self.tmp_path / "origin-ssh.md"
        res = run_generator(repo, out, repo_url=None)
        self.assertEqual(res.returncode, 0, f"stderr: {res.stderr}")
        content = out.read_text(encoding="utf-8")
        self.assertIn(f"https://github.com/example/modem-demo/commit/{sha}", content)


if __name__ == "__main__":
    unittest.main()
