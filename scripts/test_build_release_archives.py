#!/usr/bin/env python3
"""Тесты сборки и проверки релизных архивов Linux."""

from __future__ import annotations

import errno
import hashlib
import importlib.util
import io
import json
import os
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

SCRIPT_PATH = Path(__file__).resolve().parent / "build-release-archives.py"
REPO_ROOT = Path(__file__).resolve().parent.parent

MEDIA_TYPE_OCI_INDEX = "application/vnd.oci.image.index.v1+json"
MEDIA_TYPE_DOCKER_LIST = "application/vnd.docker.distribution.manifest.list.v2+json"
MEDIA_TYPE_OCI_MANIFEST = "application/vnd.oci.image.manifest.v1+json"
MEDIA_TYPE_OCI_LAYER_TAR = "application/vnd.oci.image.layer.v1.tar"
MEDIA_TYPE_OCI_CONFIG = "application/vnd.oci.image.config.v1+json"

EM_X86_64 = 62
EM_AARCH64 = 183


def load_module():
    spec = importlib.util.spec_from_file_location("build_release_archives", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


MOD = load_module()


def make_elf_stub(machine: int, version: str, *, ei_class: int = 2, ei_data: int = 1) -> bytes:
    """Создаёт минимальный ELF-заголовок нужной архитектуры для юнит-тестов."""
    header = bytearray(64)
    header[0:4] = b"\x7fELF"
    header[4] = ei_class
    header[5] = ei_data
    header[6] = 1
    struct.pack_into("<H", header, 16, 2)
    struct.pack_into("<H", header, 18, machine)
    struct.pack_into("<I", header, 20, 1)
    header.extend(f"SYNTHETIC_BIN_{machine}_{version}\n".encode("utf-8"))
    return bytes(header)


def sha256_digest(data: bytes) -> str:
    return f"sha256:{hashlib.sha256(data).hexdigest()}"


def write_oci_blob(layout_dir: Path, data: bytes) -> str:
    digest = sha256_digest(data)
    hex_part = digest.split(":", 1)[1]
    blob_path = layout_dir / "blobs" / "sha256" / hex_part
    blob_path.parent.mkdir(parents=True, exist_ok=True)
    blob_path.write_bytes(data)
    return digest


def make_tar_layer(entries: list[tuple[str, bytes, int, str]]) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w") as tf:
        for name, content, mode, kind in entries:
            info = tarfile.TarInfo(name=name)
            info.mode = mode
            info.mtime = 0
            if kind == "sym":
                info.type = tarfile.SYMTYPE
                info.linkname = "/bin/sh"
                tf.addfile(info)
            else:
                info.type = tarfile.REGTYPE
                info.size = len(content)
                tf.addfile(info, io.BytesIO(content))
    return buf.getvalue()


def create_oci_layout(
    base_dir: Path,
    platform_layers: dict[str, list[bytes]],
    *,
    include_attestation: bool = False,
    index_media_type: str = MEDIA_TYPE_OCI_INDEX,
) -> tuple[Path, str, dict[str, str]]:
    """Создаёт минимальный локальный OCI-layout с multi-arch индексом."""
    layout_dir = base_dir / "oci"
    layout_dir.mkdir(parents=True, exist_ok=True)
    (layout_dir / "oci-layout").write_text(
        json.dumps({"imageLayoutVersion": "1.0.0"}), encoding="utf-8"
    )

    manifests = []
    platform_digests: dict[str, str] = {}
    for arch, layers_data in platform_layers.items():
        layer_descs = []
        diff_ids = []
        for raw_layer in layers_data:
            layer_digest = write_oci_blob(layout_dir, raw_layer)
            diff_ids.append(layer_digest)
            layer_descs.append(
                {
                    "mediaType": MEDIA_TYPE_OCI_LAYER_TAR,
                    "digest": layer_digest,
                    "size": len(raw_layer),
                }
            )

        config_bytes = json.dumps(
            {
                "architecture": arch,
                "os": "linux",
                "rootfs": {"type": "layers", "diff_ids": diff_ids},
            }
        ).encode("utf-8")
        config_digest = write_oci_blob(layout_dir, config_bytes)

        manifest_bytes = json.dumps(
            {
                "schemaVersion": 2,
                "mediaType": MEDIA_TYPE_OCI_MANIFEST,
                "config": {
                    "mediaType": MEDIA_TYPE_OCI_CONFIG,
                    "digest": config_digest,
                    "size": len(config_bytes),
                },
                "layers": layer_descs,
            }
        ).encode("utf-8")
        manifest_digest = write_oci_blob(layout_dir, manifest_bytes)
        platform_digests[arch] = manifest_digest
        manifests.append(
            {
                "mediaType": MEDIA_TYPE_OCI_MANIFEST,
                "digest": manifest_digest,
                "size": len(manifest_bytes),
                "platform": {"os": "linux", "architecture": arch},
            }
        )

    if include_attestation:
        att_bytes = b'{"schemaVersion":2}'
        att_digest = write_oci_blob(layout_dir, att_bytes)
        manifests.append(
            {
                "mediaType": MEDIA_TYPE_OCI_MANIFEST,
                "digest": att_digest,
                "size": len(att_bytes),
                "platform": {"os": "unknown", "architecture": "unknown"},
                "annotations": {
                    "vnd.docker.reference.type": "attestation-manifest",
                },
            }
        )

    index_bytes = json.dumps(
        {
            "schemaVersion": 2,
            "mediaType": index_media_type,
            "manifests": manifests,
        }
    ).encode("utf-8")
    index_digest = write_oci_blob(layout_dir, index_bytes)
    (layout_dir / "index.json").write_text(
        json.dumps(
            {
                "schemaVersion": 2,
                "manifests": [
                    {
                        "mediaType": index_media_type,
                        "digest": index_digest,
                        "size": len(index_bytes),
                    }
                ],
            }
        ),
        encoding="utf-8",
    )
    return layout_dir, index_digest, platform_digests


def run_script(*args: str, env: dict[str, str] | None = None) -> subprocess.CompletedProcess[str]:
    merged_env = os.environ.copy()
    if env:
        merged_env.update(env)
    return subprocess.run(
        [sys.executable, str(SCRIPT_PATH), *args],
        env=merged_env,
        text=True,
        capture_output=True,
        check=False,
    )


def make_fake_bin_runner(
    expected_version: str,
    *,
    version_rc: int = 0,
    version_stdout: str | None = None,
    check_config_rc: int = 0,
    observed_secrets: list[dict] | None = None,
):
    def runner(binary_path: Path, arch: str, args: list[str]) -> subprocess.CompletedProcess[str]:
        if args == ["--version"]:
            out = f"modem-sms-forwarder {expected_version}\n" if version_stdout is None else version_stdout
            return subprocess.CompletedProcess([str(binary_path), *args], version_rc, stdout=out, stderr="")
        if args and args[0] == "check-config":
            secrets_idx = args.index("--secrets-file") + 1
            secrets_path = Path(args[secrets_idx])
            if observed_secrets is not None:
                mode = stat.S_IMODE(os.lstat(secrets_path).st_mode)
                observed_secrets.append(
                    {
                        "path": secrets_path,
                        "mode": mode,
                        "parent": secrets_path.parent,
                        "arch": arch,
                    }
                )
            return subprocess.CompletedProcess([str(binary_path), *args], check_config_rc, stdout="ok\n", stderr="")
        raise AssertionError(f"Неожиданные аргументы бинарника: {args}")

    return runner


class TestArgumentValidation(unittest.TestCase):
    def test_rejects_invalid_version(self) -> None:
        for bad_version in ("0.2.0", "v01.2.3", "v1.2", "v1.2.3-rc1"):
            with self.subTest(bad_version=bad_version), tempfile.TemporaryDirectory() as tmp:
                res = run_script(
                    "--version",
                    bad_version,
                    "--image",
                    "ghcr.io/fus1ond/modem-sms-forwarder",
                    "--digest",
                    "sha256:" + "a" * 64,
                    "--output-dir",
                    str(Path(tmp) / "out"),
                )
                self.assertNotEqual(res.returncode, 0)
                self.assertIn("верси", res.stderr.lower())
                self.assertFalse((Path(tmp) / "out").exists())

    def test_rejects_invalid_digest(self) -> None:
        for bad_digest in ("md5:" + "a" * 32, "sha256:" + "A" * 64, "sha256:abcd"):
            with self.subTest(bad_digest=bad_digest), tempfile.TemporaryDirectory() as tmp:
                res = run_script(
                    "--version",
                    "v0.2.0",
                    "--image",
                    "ghcr.io/fus1ond/modem-sms-forwarder",
                    "--digest",
                    bad_digest,
                    "--output-dir",
                    str(Path(tmp) / "out"),
                )
                self.assertNotEqual(res.returncode, 0)
                self.assertIn("digest", res.stderr.lower())

    def test_rejects_image_with_tag_or_digest(self) -> None:
        for bad_image in (
            "ghcr.io/fus1ond/modem-sms-forwarder:dev",
            "ghcr.io/fus1ond/modem-sms-forwarder@sha256:" + "a" * 64,
        ):
            with self.subTest(bad_image=bad_image):
                with self.assertRaises(MOD.ReleaseArchiveError):
                    MOD.parse_args(
                        [
                            "--version",
                            "v0.2.0",
                            "--image",
                            bad_image,
                            "--digest",
                            "sha256:" + "a" * 64,
                            "--output-dir",
                            "/tmp/unused-out",
                        ]
                    )

    def test_rejects_mixing_image_ref_and_split_flags(self) -> None:
        with self.assertRaises(MOD.ReleaseArchiveError):
            MOD.parse_args(
                [
                    "--version",
                    "v0.2.0",
                    "--image-ref",
                    "ghcr.io/fus1ond/modem-sms-forwarder@sha256:" + "a" * 64,
                    "--image",
                    "ghcr.io/fus1ond/modem-sms-forwarder",
                    "--output-dir",
                    "/tmp/unused-out",
                ]
            )

    def test_accepts_valid_image_ref(self) -> None:
        digest = "sha256:" + "b" * 64
        spec = MOD.parse_args(
            [
                "--version",
                "v0.2.0",
                "--image-ref",
                f"ghcr.io/fus1ond/modem-sms-forwarder@{digest}",
                "--output-dir",
                "/tmp/unused-out",
            ]
        )
        self.assertEqual(spec.version, "v0.2.0")
        self.assertEqual(spec.image, "ghcr.io/fus1ond/modem-sms-forwarder")
        self.assertEqual(spec.digest, digest)
        self.assertEqual(spec.expected_binary_version, "0.2.0")

    def test_rejects_invalid_expected_binary_version(self) -> None:
        with self.assertRaises(MOD.ReleaseArchiveError):
            MOD.parse_args(
                [
                    "--version",
                    "v0.2.0",
                    "--expected-binary-version",
                    "v0.1.0",
                    "--image",
                    "ghcr.io/fus1ond/modem-sms-forwarder",
                    "--digest",
                    "sha256:" + "a" * 64,
                    "--output-dir",
                    "/tmp/unused-out",
                ]
            )

    def test_validate_image_name_rejects_leading_dash_and_accepts_port(self) -> None:
        self.assertEqual(
            MOD.validate_image_name("localhost:5000/fus1ond/modem-sms-forwarder"),
            "localhost:5000/fus1ond/modem-sms-forwarder",
        )
        for bad_name in ("-flag", "--output=/tmp/x", "ghcr.io/a b/c", "ghcr.io/repo\nbad"):
            with self.subTest(bad_name=bad_name):
                with self.assertRaises(MOD.ReleaseArchiveError):
                    MOD.validate_image_name(bad_name)


class TestIndexParsing(unittest.TestCase):
    def test_parses_oci_and_docker_list_ignoring_attestation(self) -> None:
        for media_type in (MEDIA_TYPE_OCI_INDEX, MEDIA_TYPE_DOCKER_LIST):
            with self.subTest(media_type=media_type):
                d_amd64 = "sha256:" + "1" * 64
                d_arm64 = "sha256:" + "2" * 64
                raw = json.dumps(
                    {
                        "schemaVersion": 2,
                        "mediaType": media_type,
                        "manifests": [
                            {
                                "digest": d_amd64,
                                "platform": {"os": "linux", "architecture": "amd64"},
                            },
                            {
                                "digest": d_arm64,
                                "platform": {"os": "linux", "architecture": "arm64"},
                            },
                            {
                                "digest": "sha256:" + "3" * 64,
                                "platform": {"os": "unknown", "architecture": "unknown"},
                                "annotations": {
                                    "vnd.docker.reference.type": "attestation-manifest"
                                },
                            },
                        ],
                    }
                ).encode("utf-8")
                platforms = MOD.parse_multi_arch_index(raw, sha256_digest(raw))
                self.assertEqual(platforms, {"amd64": d_amd64, "arm64": d_arm64})

    def test_rejects_index_digest_mismatch(self) -> None:
        raw = json.dumps(
            {"schemaVersion": 2, "mediaType": MEDIA_TYPE_OCI_INDEX, "manifests": []}
        ).encode("utf-8")
        with self.assertRaises(MOD.ReleaseArchiveError) as ctx:
            MOD.parse_multi_arch_index(raw, "sha256:" + "0" * 64)
        self.assertIn("digest", str(ctx.exception).lower())

    def test_rejects_missing_platform(self) -> None:
        raw = json.dumps(
            {
                "schemaVersion": 2,
                "mediaType": MEDIA_TYPE_OCI_INDEX,
                "manifests": [
                    {
                        "digest": "sha256:" + "1" * 64,
                        "platform": {"os": "linux", "architecture": "amd64"},
                    }
                ],
            }
        ).encode("utf-8")
        with self.assertRaises(MOD.ReleaseArchiveError) as ctx:
            MOD.parse_multi_arch_index(raw, sha256_digest(raw))
        self.assertIn("linux/arm64", str(ctx.exception))

    def test_rejects_single_platform_manifest(self) -> None:
        raw = json.dumps(
            {
                "schemaVersion": 2,
                "mediaType": MEDIA_TYPE_OCI_MANIFEST,
                "layers": [],
            }
        ).encode("utf-8")
        with self.assertRaises(MOD.ReleaseArchiveError):
            MOD.parse_multi_arch_index(raw, sha256_digest(raw))

    def test_rejects_conflicting_duplicate_platform(self) -> None:
        raw = json.dumps(
            {
                "schemaVersion": 2,
                "mediaType": MEDIA_TYPE_OCI_INDEX,
                "manifests": [
                    {
                        "digest": "sha256:" + "1" * 64,
                        "platform": {"os": "linux", "architecture": "amd64"},
                    },
                    {
                        "digest": "sha256:" + "9" * 64,
                        "platform": {"os": "linux", "architecture": "amd64"},
                    },
                    {
                        "digest": "sha256:" + "2" * 64,
                        "platform": {"os": "linux", "architecture": "arm64"},
                    },
                ],
            }
        ).encode("utf-8")
        with self.assertRaises(MOD.ReleaseArchiveError):
            MOD.parse_multi_arch_index(raw, sha256_digest(raw))

    def test_ignores_darwin_amd64_and_allows_optional_media_type(self) -> None:
        d_amd64 = "sha256:" + "1" * 64
        d_arm64 = "sha256:" + "2" * 64
        raw = json.dumps(
            {
                "schemaVersion": 2,
                "manifests": [
                    {
                        "digest": "sha256:" + "7" * 64,
                        "platform": {"os": "darwin", "architecture": "amd64"},
                    },
                    {
                        "digest": d_amd64,
                        "platform": {"os": "linux", "architecture": "amd64"},
                    },
                    {
                        "digest": d_arm64,
                        "platform": {"os": "linux", "architecture": "arm64"},
                    },
                ],
            }
        ).encode("utf-8")
        self.assertEqual(
            MOD.parse_multi_arch_index(raw, sha256_digest(raw)),
            {"amd64": d_amd64, "arm64": d_arm64},
        )


class TestOciExtraction(unittest.TestCase):
    def test_extracts_binaries_handling_whiteouts_and_attestation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            old_amd64 = make_elf_stub(EM_X86_64, "0.0.1")
            new_amd64 = make_elf_stub(EM_X86_64, "0.2.0")
            arm64_bin = make_elf_stub(EM_AARCH64, "0.2.0")

            amd64_layers = [
                make_tar_layer([("usr/local/bin/modem-sms-forwarder", old_amd64, 0o755, "reg")]),
                make_tar_layer([("usr/local/bin/.wh.modem-sms-forwarder", b"", 0o644, "reg")]),
                make_tar_layer([("usr/local/bin/modem-sms-forwarder", new_amd64, 0o755, "reg")]),
            ]
            arm64_layers = [
                make_tar_layer([("usr/local/bin/modem-sms-forwarder", arm64_bin, 0o755, "reg")]),
            ]
            layout_dir, index_digest, _ = create_oci_layout(
                base,
                {"amd64": amd64_layers, "arm64": arm64_layers},
                include_attestation=True,
            )
            spec = MOD.parse_args(
                [
                    "--version",
                    "v0.2.0",
                    "--digest",
                    index_digest,
                    "--oci-layout",
                    str(layout_dir),
                    "--output-dir",
                    str(base / "out"),
                ]
            )
            extracted = MOD.extract_binaries(spec, base / "work")
            self.assertEqual(extracted["amd64"].read_bytes(), new_amd64)
            self.assertEqual(extracted["arm64"].read_bytes(), arm64_bin)

    def test_rejects_symlink_binary_in_oci_layer(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            layout_dir, index_digest, _ = create_oci_layout(
                base,
                {
                    "amd64": [
                        make_tar_layer([("usr/local/bin/modem-sms-forwarder", b"", 0o777, "sym")])
                    ],
                    "arm64": [
                        make_tar_layer(
                            [("usr/local/bin/modem-sms-forwarder", make_elf_stub(EM_AARCH64, "0.2.0"), 0o755, "reg")]
                        )
                    ],
                },
            )
            res = run_script(
                "--version",
                "v0.2.0",
                "--digest",
                index_digest,
                "--oci-layout",
                str(layout_dir),
                "--output-dir",
                str(base / "out"),
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("обычным файлом", res.stderr)
            self.assertFalse((base / "out").exists())


class TestPackagingAndVerification(unittest.TestCase):
    def _prepare_kit(self, base: Path, *, version: str = "v0.2.0"):
        amd64_bin = make_elf_stub(EM_X86_64, version[1:])
        arm64_bin = make_elf_stub(EM_AARCH64, version[1:])
        layout_dir, index_digest, _ = create_oci_layout(
            base,
            {
                "amd64": [make_tar_layer([("usr/local/bin/modem-sms-forwarder", amd64_bin, 0o755, "reg")])],
                "arm64": [make_tar_layer([("usr/local/bin/modem-sms-forwarder", arm64_bin, 0o755, "reg")])],
            },
        )
        out_dir = base / "out"
        spec = MOD.parse_args(
            [
                "--version",
                version,
                "--digest",
                index_digest,
                "--oci-layout",
                str(layout_dir),
                "--repo-root",
                str(REPO_ROOT),
                "--output-dir",
                str(out_dir),
            ]
        )
        return spec, amd64_bin, arm64_bin

    def test_builds_identical_tar_and_zip_kits_with_valid_modes_and_checksums(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            spec, amd64_bin, arm64_bin = self._prepare_kit(base)
            observed_secrets: list[dict] = []
            with mock.patch.object(
                MOD,
                "run_target_binary",
                side_effect=make_fake_bin_runner("0.2.0", observed_secrets=observed_secrets),
            ):
                MOD.execute(spec)

            expected_files = {
                "modem-sms-forwarder-v0.2.0-linux-amd64.tar.gz",
                "modem-sms-forwarder-v0.2.0-linux-amd64.zip",
                "modem-sms-forwarder-v0.2.0-linux-arm64.tar.gz",
                "modem-sms-forwarder-v0.2.0-linux-arm64.zip",
                "SHA256SUMS",
            }
            actual_files = {p.name for p in spec.output_dir.iterdir()}
            self.assertEqual(actual_files, expected_files)

            # Проверяем, что check-config вызывался для всех 4 архивов с секретами вне распаковки и правами 0600.
            self.assertEqual(len(observed_secrets), 4)
            for item in observed_secrets:
                self.assertEqual(item["mode"], 0o600)
                self.assertNotIn("unpack-", str(item["parent"]))

            # Проверяем права в zip-заголовке.
            for arch, ref_bin in (("amd64", amd64_bin), ("arm64", arm64_bin)):
                zip_path = spec.output_dir / f"modem-sms-forwarder-v0.2.0-linux-{arch}.zip"
                with zipfile.ZipFile(zip_path, "r") as zf:
                    bin_info = zf.getinfo(f"modem-sms-forwarder-v0.2.0-linux-{arch}/modem-sms-forwarder")
                    self.assertEqual(bin_info.create_system, 3)
                    self.assertEqual(stat.S_IMODE(bin_info.external_attr >> 16), 0o755)
                    self.assertEqual(zf.read(bin_info.filename), ref_bin)

            # Проверяем формат SHA256SUMS (4 отсортированные строки, два пробела).
            sums_lines = (spec.output_dir / "SHA256SUMS").read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(sums_lines), 4)
            names_in_sums = [line.split("  ", 1)[1] for line in sums_lines]
            self.assertEqual(names_in_sums, sorted(expected_files - {"SHA256SUMS"}))

            # Повторная проверка через --verify-only проходит без изменения файлов.
            verify_spec = MOD.ArchiveSpec(
                version=spec.version,
                image=spec.image,
                digest=spec.digest,
                output_dir=spec.output_dir,
                repo_root=spec.repo_root,
                expected_binary_version=spec.expected_binary_version,
                oci_layout=spec.oci_layout,
                verify_only=True,
            )
            with mock.patch.object(
                MOD,
                "run_target_binary",
                side_effect=make_fake_bin_runner("0.2.0"),
            ):
                MOD.execute(verify_spec)

    def test_verify_elf_header_rejects_bad_headers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "bin"
            p.write_bytes(b"not-elf-data-at-all!!")
            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.verify_elf_header(p, "amd64")

            p.write_bytes(make_elf_stub(EM_X86_64, "0.2.0", ei_class=1))
            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.verify_elf_header(p, "amd64")

            p.write_bytes(make_elf_stub(EM_X86_64, "0.2.0", ei_data=2))
            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.verify_elf_header(p, "amd64")

            p.write_bytes(make_elf_stub(EM_AARCH64, "0.2.0"))
            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.verify_elf_header(p, "amd64")

            p.write_bytes(make_elf_stub(EM_X86_64, "0.2.0"))
            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.verify_elf_header(p, "arm64")

            p.write_bytes(b"\x7fELF" + b"\x00" * 10)
            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.verify_elf_header(p, "amd64")

    def test_publish_sets_0755_on_new_dir_and_overwrites_existing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            spec, _, _ = self._prepare_kit(base)
            with mock.patch.object(
                MOD,
                "run_target_binary",
                side_effect=make_fake_bin_runner("0.2.0"),
            ):
                MOD.execute(spec)
            self.assertEqual(stat.S_IMODE(os.lstat(spec.output_dir).st_mode), 0o755)

            # Повторная публикация в существующий каталог должна пройти успешно.
            MOD.publish_kit_atomically(spec.output_dir, spec.output_dir, spec.version)
            self.assertTrue((spec.output_dir / "SHA256SUMS").is_file())

    def test_verify_only_rejects_extra_file_in_kit_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            spec, _, _ = self._prepare_kit(base)
            with mock.patch.object(
                MOD,
                "run_target_binary",
                side_effect=make_fake_bin_runner("0.2.0"),
            ):
                MOD.execute(spec)
            (spec.output_dir / "extra.txt").write_text("stray", encoding="utf-8")
            verify_spec = MOD.ArchiveSpec(
                version=spec.version,
                image=spec.image,
                digest=spec.digest,
                output_dir=spec.output_dir,
                repo_root=spec.repo_root,
                expected_binary_version=spec.expected_binary_version,
                oci_layout=spec.oci_layout,
                verify_only=True,
            )
            with mock.patch.object(
                MOD,
                "run_target_binary",
                side_effect=make_fake_bin_runner("0.2.0"),
            ):
                with self.assertRaises(MOD.ReleaseArchiveError) as ctx:
                    MOD.execute(verify_spec)
            self.assertIn("extra.txt", str(ctx.exception))

    def test_failure_during_verification_leaves_no_partial_output(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            spec, _, _ = self._prepare_kit(base)
            with mock.patch.object(
                MOD,
                "run_target_binary",
                side_effect=make_fake_bin_runner("0.1.0"),
            ):
                with self.assertRaises(MOD.ReleaseArchiveError) as ctx:
                    MOD.execute(spec)
            self.assertIn("версия", str(ctx.exception).lower())
            self.assertFalse(spec.output_dir.exists())

    def test_verify_checksums_rejects_tampered_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            spec, _, _ = self._prepare_kit(base)
            with mock.patch.object(
                MOD,
                "run_target_binary",
                side_effect=make_fake_bin_runner("0.2.0"),
            ):
                MOD.execute(spec)
            tampered = spec.output_dir / "modem-sms-forwarder-v0.2.0-linux-amd64.tar.gz"
            tampered.write_bytes(tampered.read_bytes() + b"x")
            with self.assertRaises(MOD.ReleaseArchiveError) as ctx:
                MOD.verify_checksums(spec.output_dir, "v0.2.0")
            self.assertIn("контрольной суммы", str(ctx.exception).lower())

    def test_inspect_archives_reject_traversal_and_symlinks(self) -> None:
        root_name = "modem-sms-forwarder-v0.2.0-linux-amd64"
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            bad_tar = base / "bad.tar.gz"
            with tarfile.open(bad_tar, "w:gz") as tf:
                info = tarfile.TarInfo(name=f"{root_name}/../evil")
                info.size = 1
                info.mode = 0o644
                tf.addfile(info, io.BytesIO(b"x"))
            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.inspect_tar_archive(bad_tar, root_name)

            bad_tar_sym = base / "bad-sym.tar.gz"
            with tarfile.open(bad_tar_sym, "w:gz") as tf:
                info = tarfile.TarInfo(name=f"{root_name}/modem-sms-forwarder")
                info.type = tarfile.SYMTYPE
                info.linkname = "/bin/sh"
                tf.addfile(info)
            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.inspect_tar_archive(bad_tar_sym, root_name)

            bad_zip_mode = base / "bad-mode.zip"
            with zipfile.ZipFile(bad_zip_mode, "w") as zf:
                for rel, mode in MOD.EXPECTED_FILE_MODES.items():
                    info = zipfile.ZipInfo(f"{root_name}/{rel}")
                    info.create_system = 3
                    bad_mode = 0o644 if rel == "modem-sms-forwarder" else mode
                    info.external_attr = (stat.S_IFREG | bad_mode) << 16
                    zf.writestr(info, b"data")
            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.inspect_zip_archive(bad_zip_mode, root_name)


class TestRegistryExtraction(unittest.TestCase):
    def test_cleans_up_container_on_cp_failure(self) -> None:
        d_amd64 = "sha256:" + "1" * 64
        d_arm64 = "sha256:" + "2" * 64
        raw_index = json.dumps(
            {
                "schemaVersion": 2,
                "mediaType": MEDIA_TYPE_OCI_INDEX,
                "manifests": [
                    {
                        "digest": d_amd64,
                        "platform": {"os": "linux", "architecture": "amd64"},
                    },
                    {
                        "digest": d_arm64,
                        "platform": {"os": "linux", "architecture": "arm64"},
                    },
                ],
            }
        ).encode("utf-8")
        index_digest = sha256_digest(raw_index)
        calls: list[list[str]] = []

        def fake_run(cmd: list[str], *, cwd=None, text: bool = True, timeout: float = 120):
            calls.append(cmd)
            if cmd[:4] == ["docker", "buildx", "imagetools", "inspect"]:
                return subprocess.CompletedProcess(cmd, 0, stdout=raw_index, stderr=b"")
            if cmd[:2] == ["docker", "pull"]:
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")
            if cmd[:2] == ["docker", "create"]:
                return subprocess.CompletedProcess(cmd, 0, stdout="cid-123\n", stderr="")
            if cmd[:2] == ["docker", "cp"]:
                return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="copy failed")
            if cmd[:3] == ["docker", "rm", "-f"]:
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")
            raise AssertionError(f"Неожиданная команда: {cmd}")

        with tempfile.TemporaryDirectory() as tmp:
            spec = MOD.parse_args(
                [
                    "--version",
                    "v0.2.0",
                    "--image",
                    "ghcr.io/fus1ond/modem-sms-forwarder",
                    "--digest",
                    index_digest,
                    "--output-dir",
                    str(Path(tmp) / "out"),
                ]
            )
            with mock.patch.object(MOD, "run_command", side_effect=fake_run):
                with self.assertRaises(MOD.ReleaseArchiveError):
                    MOD.extract_from_registry(spec, Path(tmp) / "work")

        self.assertIn(["docker", "rm", "-f", "cid-123"], calls)

    def test_cross_arch_runs_via_docker_container_and_qemu_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            unpack_dir = base / "unpack"
            root_name = "modem-sms-forwarder-v0.2.0-linux-arm64"
            bin_path = unpack_dir / root_name / "modem-sms-forwarder"
            cfg_path = unpack_dir / root_name / "config.example.toml"
            secrets_path = base / "secrets.env"
            bin_path.parent.mkdir(parents=True, exist_ok=True)
            bin_path.write_bytes(b"stub")
            cfg_path.write_text("", encoding="utf-8")
            secrets_path.write_text("", encoding="utf-8")

            captured_cmds: list[list[str]] = []

            def fake_subproc(cmd, **kwargs):
                captured_cmds.append(cmd)
                return subprocess.CompletedProcess(cmd, 0, stdout="modem-sms-forwarder 0.2.0\n", stderr="")

            with (
                mock.patch.object(MOD, "detect_host_arch", return_value="amd64"),
                mock.patch.object(subprocess, "run", side_effect=fake_subproc),
            ):
                MOD.run_target_binary(
                    bin_path,
                    "arm64",
                    ["check-config", "--config", str(cfg_path), "--secrets-file", str(secrets_path)],
                    platform_image_ref="ghcr.io/fus1ond/modem-sms-forwarder@sha256:" + "1" * 64,
                    unpack_dir=unpack_dir,
                    root_name=root_name,
                    secrets_file=secrets_path,
                )

            self.assertEqual(len(captured_cmds), 1)
            cmd = captured_cmds[0]
            self.assertEqual(cmd[:5], ["docker", "run", "--rm", "--platform", "linux/arm64"])
            self.assertIn("--entrypoint", cmd)
            self.assertIn(f"/unpack/{root_name}/modem-sms-forwarder", cmd)
            self.assertIn(f"{secrets_path}:/run/secrets.env:ro", cmd)
            self.assertIn("/run/secrets.env", cmd)

            # Проверяем fallback на qemu-aarch64 с -L при ENOEXEC в режиме без docker-образа.
            qemu_cmds: list[list[str]] = []
            enoexec_err = OSError(errno.ENOEXEC, "Exec format error")

            def fake_qemu_run(cmd, **kwargs):
                qemu_cmds.append(cmd)
                if len(qemu_cmds) == 1:
                    raise enoexec_err
                return subprocess.CompletedProcess(cmd, 0, stdout="modem-sms-forwarder 0.2.0\n", stderr="")

            with (
                mock.patch.object(MOD, "detect_host_arch", return_value="amd64"),
                mock.patch.object(MOD.shutil, "which", return_value="/usr/bin/qemu-aarch64"),
                mock.patch.dict(os.environ, {}, clear=False),
                mock.patch.object(Path, "is_dir", return_value=True),
                mock.patch.object(subprocess, "run", side_effect=fake_qemu_run),
            ):
                os.environ.pop("QEMU_LD_PREFIX", None)
                MOD.run_target_binary(bin_path, "arm64", ["--version"])

            self.assertEqual(len(qemu_cmds), 2)
            self.assertEqual(
                qemu_cmds[1],
                ["/usr/bin/qemu-aarch64", "-L", "/usr/aarch64-linux-gnu", str(bin_path), "--version"],
            )


if __name__ == "__main__":
    unittest.main()
