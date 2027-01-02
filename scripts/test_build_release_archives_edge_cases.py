#!/usr/bin/env python3
"""Краевые тесты сборки и проверки релизных архивов Linux."""

from __future__ import annotations

import gzip
import hashlib
import importlib.util
import io
import json
import os
import struct
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest import mock

SCRIPT_PATH = Path(__file__).resolve().parent / "build-release-archives.py"
REPO_ROOT = Path(__file__).resolve().parent.parent

MEDIA_TYPE_OCI_INDEX = "application/vnd.oci.image.index.v1+json"
MEDIA_TYPE_OCI_MANIFEST = "application/vnd.oci.image.manifest.v1+json"
MEDIA_TYPE_OCI_LAYER_TAR = "application/vnd.oci.image.layer.v1.tar"
MEDIA_TYPE_OCI_LAYER_GZIP = "application/vnd.oci.image.layer.v1.tar+gzip"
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


def make_elf_stub(machine: int, version: str) -> bytes:
    header = bytearray(64)
    header[0:4] = b"\x7fELF"
    header[4] = 2
    header[5] = 1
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
            elif kind == "dir":
                info.type = tarfile.DIRTYPE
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
    layer_media_type: str = MEDIA_TYPE_OCI_LAYER_TAR,
) -> tuple[Path, str]:
    layout_dir = base_dir / "oci"
    layout_dir.mkdir(parents=True, exist_ok=True)
    (layout_dir / "oci-layout").write_text(
        json.dumps({"imageLayoutVersion": "1.0.0"}), encoding="utf-8"
    )

    manifests = []
    for arch, layers_data in platform_layers.items():
        layer_descs = []
        diff_ids = []
        for raw_layer in layers_data:
            layer_digest = write_oci_blob(layout_dir, raw_layer)
            diff_ids.append(layer_digest)
            layer_descs.append(
                {
                    "mediaType": layer_media_type,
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
        manifests.append(
            {
                "mediaType": MEDIA_TYPE_OCI_MANIFEST,
                "digest": manifest_digest,
                "size": len(manifest_bytes),
                "platform": {"os": "linux", "architecture": arch},
            }
        )

    index_bytes = json.dumps(
        {
            "schemaVersion": 2,
            "mediaType": MEDIA_TYPE_OCI_INDEX,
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
                        "mediaType": MEDIA_TYPE_OCI_INDEX,
                        "digest": index_digest,
                        "size": len(index_bytes),
                    }
                ],
            }
        ),
        encoding="utf-8",
    )
    return layout_dir, index_digest


class TestOciLayerEdgeCases(unittest.TestCase):
    def test_same_layer_opaque_whiteout_after_file_does_not_delete_same_layer_binary(self) -> None:
        """По спецификации OCI whiteout применяется только к нижним слоям, независимо от порядка записей в tar."""
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            old_bin = make_elf_stub(EM_X86_64, "0.1.0")
            new_bin = make_elf_stub(EM_X86_64, "0.2.0")
            arm_bin = make_elf_stub(EM_AARCH64, "0.2.0")

            amd64_layers = [
                make_tar_layer([("usr/local/bin/modem-sms-forwarder", old_bin, 0o755, "reg")]),
                # Новый файл идёт в tar раньше .wh..wh..opq того же каталога.
                make_tar_layer(
                    [
                        ("usr/local/bin/modem-sms-forwarder", new_bin, 0o755, "reg"),
                        ("usr/local/bin/.wh..wh..opq", b"", 0o644, "reg"),
                    ]
                ),
            ]
            arm64_layers = [
                make_tar_layer([("usr/local/bin/modem-sms-forwarder", arm_bin, 0o755, "reg")]),
            ]
            layout_dir, index_digest = create_oci_layout(
                base, {"amd64": amd64_layers, "arm64": arm64_layers}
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
            self.assertEqual(extracted["amd64"].read_bytes(), new_bin)

    def test_upper_layer_regular_file_overrides_lower_layer_symlink(self) -> None:
        """Симлинк в нижнем слое, перекрытый обычным бинарником в верхнем слое, не должен ломать извлечение."""
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            new_bin = make_elf_stub(EM_X86_64, "0.2.0")
            arm_bin = make_elf_stub(EM_AARCH64, "0.2.0")

            amd64_layers = [
                make_tar_layer([("usr/local/bin/modem-sms-forwarder", b"", 0o777, "sym")]),
                make_tar_layer([("usr/local/bin/modem-sms-forwarder", new_bin, 0o755, "reg")]),
            ]
            arm64_layers = [
                make_tar_layer([("usr/local/bin/modem-sms-forwarder", arm_bin, 0o755, "reg")]),
            ]
            layout_dir, index_digest = create_oci_layout(
                base, {"amd64": amd64_layers, "arm64": arm64_layers}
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
            self.assertEqual(extracted["amd64"].read_bytes(), new_bin)

    def test_upper_layer_replacing_parent_dir_with_symlink_invalidates_lower_binary(self) -> None:
        """Если верхний слой заменяет родительский каталог /usr/local/bin симлинком, старый бинарник не должен извлекаться."""
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            old_bin = make_elf_stub(EM_X86_64, "0.2.0")
            arm_bin = make_elf_stub(EM_AARCH64, "0.2.0")

            amd64_layers = [
                make_tar_layer([("usr/local/bin/modem-sms-forwarder", old_bin, 0o755, "reg")]),
                make_tar_layer([("usr/local/bin", b"", 0o777, "sym")]),
            ]
            arm64_layers = [
                make_tar_layer([("usr/local/bin/modem-sms-forwarder", arm_bin, 0o755, "reg")]),
            ]
            layout_dir, index_digest = create_oci_layout(
                base, {"amd64": amd64_layers, "arm64": arm64_layers}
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
            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.extract_binaries(spec, base / "work")

    def test_normalize_tar_path_handles_leading_slash_dot_and_double_slashes(self) -> None:
        """Пути вида /./usr/local/bin/... и usr//local/bin/... должны нормализоваться корректно."""
        self.assertEqual(
            MOD.normalize_tar_path("/./usr/local/bin/modem-sms-forwarder"),
            "usr/local/bin/modem-sms-forwarder",
        )
        self.assertEqual(
            MOD.normalize_tar_path("usr//local/./bin/modem-sms-forwarder"),
            "usr/local/bin/modem-sms-forwarder",
        )

    def test_truncated_gzip_oci_layer_raises_release_archive_error(self) -> None:
        """Усечённый gzip-слой в OCI-layout должен вызывать ReleaseArchiveError, а не необработанный EOFError/zlib.error."""
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            raw_tar = make_tar_layer(
                [("usr/local/bin/modem-sms-forwarder", make_elf_stub(EM_X86_64, "0.2.0") * 40, 0o755, "reg")]
            )
            gz_full = gzip.compress(raw_tar)
            # Сохраняем валидный gzip-заголовок и часть потока, но обрезаем хвост.
            gz_truncated = gz_full[:-12]

            arm_bin = make_elf_stub(EM_AARCH64, "0.2.0")
            layout_dir, index_digest = create_oci_layout(
                base,
                {
                    "amd64": [gz_truncated],
                    "arm64": [make_tar_layer([("usr/local/bin/modem-sms-forwarder", arm_bin, 0o755, "reg")])],
                },
                layer_media_type=MEDIA_TYPE_OCI_LAYER_GZIP,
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
            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.extract_binaries(spec, base / "work")


class TestArchiveAndChecksumEdgeCases(unittest.TestCase):
    def test_truncated_tar_gz_archive_raises_release_archive_error(self) -> None:
        """Усечённый tar.gz архив должен вызывать ReleaseArchiveError, а не необработанный EOFError/BadGzipFile."""
        root_name = "modem-sms-forwarder-v0.2.0-linux-amd64"
        with tempfile.TemporaryDirectory() as tmp:
            archive_path = Path(tmp) / f"{root_name}.tar.gz"
            MOD.write_tar_gz(
                archive_path,
                root_name,
                [
                    ("modem-sms-forwarder", make_elf_stub(EM_X86_64, "0.2.0") * 40, 0o755),
                    ("config.example.toml", b"a = 1\n", 0o644),
                    ("secrets.env.example", b"K=V\n", 0o644),
                    ("LICENSE", b"MIT\n", 0o644),
                ],
            )
            full_bytes = archive_path.read_bytes()
            # Обрезаем 10 байт с конца (gzip CRC32/ISIZE), оставляя валидный заголовок.
            archive_path.write_bytes(full_bytes[:-10])

            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.inspect_tar_archive(archive_path, root_name)

    def test_non_utf8_sha256sums_raises_release_archive_error(self) -> None:
        """Повреждённый не-UTF-8 SHA256SUMS должен вызывать ReleaseArchiveError, а не UnicodeDecodeError."""
        with tempfile.TemporaryDirectory() as tmp:
            kit_dir = Path(tmp)
            (kit_dir / "SHA256SUMS").write_bytes(b"\xff\xfe\x00\x01invalid-utf8\n")
            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.verify_checksums(kit_dir, "v0.2.0")


class TestAtomicPublishEdgeCases(unittest.TestCase):
    def _make_kit_dir(self, kit_dir: Path, version: str, marker: bytes) -> None:
        kit_dir.mkdir(parents=True, exist_ok=True)
        lines = []
        for name in MOD.expected_archive_names(version):
            data = marker + name.encode("utf-8")
            (kit_dir / name).write_bytes(data)
            lines.append(f"{MOD.sha256_hex(data)}  {name}\n")
        (kit_dir / "SHA256SUMS").write_text("".join(lines), encoding="utf-8")

    def test_publish_into_existing_dir_is_atomic_on_mid_replace_failure(self) -> None:
        """При ошибке замены одного из файлов в существующем --output-dir старый комплект не должен частично перезаписываться."""
        version = "v0.2.0"
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            old_kit = base / "old_kit"
            new_kit = base / "new_kit"
            output_dir = base / "out"

            self._make_kit_dir(old_kit, version, b"OLD-")
            self._make_kit_dir(new_kit, version, b"NEW-")

            MOD.publish_kit_atomically(old_kit, output_dir, version)
            snapshot_before = {
                p.name: p.read_bytes() for p in output_dir.iterdir()
            }

            real_replace = os.replace
            calls = {"count": 0}

            def fail_on_second(src, dst):
                calls["count"] += 1
                if calls["count"] == 2:
                    raise OSError("simulated mid-publish failure")
                return real_replace(src, dst)

            with mock.patch.object(os, "replace", side_effect=fail_on_second):
                with self.assertRaises(MOD.ReleaseArchiveError):
                    MOD.publish_kit_atomically(new_kit, output_dir, version)

            snapshot_after = {
                p.name: p.read_bytes() for p in output_dir.iterdir()
            }
            self.assertEqual(
                snapshot_after,
                snapshot_before,
                "Существующий --output-dir оказался в частично обновлённом состоянии после сбоя",
            )

    def test_publish_into_dangling_symlink_raises_release_archive_error(self) -> None:
        """Битая символическая ссылка в --output-dir должна вызывать ReleaseArchiveError, а не необработанный OSError."""
        version = "v0.2.0"
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            kit_dir = base / "kit"
            self._make_kit_dir(kit_dir, version, b"NEW-")
            output_link = base / "dangling-out"
            os.symlink(base / "does-not-exist", output_link)

            with self.assertRaises(MOD.ReleaseArchiveError):
                MOD.publish_kit_atomically(kit_dir, output_link, version)


if __name__ == "__main__":
    unittest.main()
