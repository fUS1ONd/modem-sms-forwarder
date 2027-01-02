#!/usr/bin/env python3
"""Собирает и проверяет релизные архивы Linux для amd64 и arm64 по digest образа."""

from __future__ import annotations

import argparse
import errno
import gzip
import hashlib
import io
import json
import os
import re
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from dataclasses import dataclass
from pathlib import Path

SEMVER_RE = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
SEMVER_TAG_RE = re.compile(r"^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")
DIGEST_RE = re.compile(r"^sha256:([0-9a-f]{64})$")
IMAGE_REF_RE = re.compile(r"^([^\s@]+)@(sha256:[0-9a-f]{64})$")
SHA256SUMS_LINE_RE = re.compile(r"^([0-9a-f]{64})  ([^\s/\\]+)$")

MULTI_ARCH_MEDIA_TYPES = frozenset(
    {
        "application/vnd.oci.image.index.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
    }
)
PLATFORM_MANIFEST_MEDIA_TYPES = frozenset(
    {
        "application/vnd.oci.image.manifest.v1+json",
        "application/vnd.docker.distribution.manifest.v2+json",
    }
)

PROJECT_NAME = "modem-sms-forwarder"
BINARY_CONTAINER_PATH = "/usr/local/bin/modem-sms-forwarder"
TARGET_ARCHES = ("amd64", "arm64")
ARCHIVE_FORMATS = ("tar.gz", "zip")
ELF_MACHINES = {
    "amd64": 62,   # EM_X86_64
    "arm64": 183,  # EM_AARCH64
}
SOURCE_FILES = (
    ("config.example.toml", 0o644),
    ("secrets.env.example", 0o644),
    ("LICENSE", 0o644),
)
EXPECTED_FILE_MODES = {
    PROJECT_NAME: 0o755,
    "config.example.toml": 0o644,
    "secrets.env.example": 0o644,
    "LICENSE": 0o644,
}


class ReleaseArchiveError(RuntimeError):
    """Ошибка сборки или проверки релизных архивов."""


@dataclass(frozen=True)
class ArchiveSpec:
    version: str
    image: str | None
    digest: str
    output_dir: Path
    repo_root: Path
    expected_binary_version: str
    oci_layout: Path | None
    verify_only: bool


def sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def archive_root_name(version: str, arch: str) -> str:
    return f"{PROJECT_NAME}-{version}-linux-{arch}"


def archive_filename(version: str, arch: str, fmt: str) -> str:
    return f"{archive_root_name(version, arch)}.{fmt}"


def expected_archive_names(version: str) -> tuple[str, ...]:
    return tuple(
        sorted(
            archive_filename(version, arch, fmt)
            for arch in TARGET_ARCHES
            for fmt in ARCHIVE_FORMATS
        )
    )


def validate_image_name(image: str) -> str:
    value = image.strip()
    if not value or any(ch.isspace() for ch in value):
        raise ReleaseArchiveError("Некорректное имя образа: пустая строка или пробелы")
    if "@" in value:
        raise ReleaseArchiveError(
            "Параметр --image не должен содержать digest (@sha256:...); используйте --digest или --image-ref"
        )
    last_slash = value.rfind("/")
    last_colon = value.rfind(":")
    if last_colon > last_slash:
        raise ReleaseArchiveError(
            "Параметр --image не должен содержать тег; передайте репозиторий образа и digest отдельно"
        )
    return value


def validate_digest(digest: str) -> str:
    value = digest.strip()
    if not DIGEST_RE.fullmatch(value):
        raise ReleaseArchiveError(
            "Некорректный digest: ожидается формат sha256:<64 строчных hex-символа>"
        )
    return value


def parse_args(argv: list[str] | None = None) -> ArchiveSpec:
    parser = argparse.ArgumentParser(
        description="Собирает и проверяет релизные архивы Linux для amd64 и arm64 по digest образа."
    )
    parser.add_argument("--version", required=True, help="Версия релиза в формате vX.Y.Z")
    parser.add_argument("--image", help="Имя образа без тега и digest")
    parser.add_argument("--digest", help="Digest индекса образа в формате sha256:<64 hex>")
    parser.add_argument("--image-ref", help="Полная ссылка <image>@sha256:<64 hex>")
    parser.add_argument("--output-dir", required=True, help="Каталог для готового комплекта")
    parser.add_argument(
        "--repo-root",
        help="Корень репозитория с config.example.toml, secrets.env.example и LICENSE",
    )
    parser.add_argument(
        "--expected-binary-version",
        help="Ожидаемая версия в выводе --version бинарника (по умолчанию версия из --version без v)",
    )
    parser.add_argument(
        "--oci-layout",
        help="Локальный каталог OCI-layout для проверки и извлечения без обращения к реестру",
    )
    parser.add_argument(
        "--verify-only",
        action="store_true",
        help="Только проверить уже собранный комплект в --output-dir без изменения файлов",
    )
    args = parser.parse_args(argv)

    version = args.version.strip()
    if not SEMVER_TAG_RE.fullmatch(version):
        raise ReleaseArchiveError(
            f"Некорректный формат версии '{version}': ожидается vX.Y.Z"
        )

    expected_binary_version = (
        args.expected_binary_version.strip()
        if args.expected_binary_version is not None
        else version[1:]
    )
    if not SEMVER_RE.fullmatch(expected_binary_version):
        raise ReleaseArchiveError(
            f"Некорректная ожидаемая версия бинарника '{expected_binary_version}': ожидается X.Y.Z"
        )

    has_image_ref = args.image_ref is not None
    has_split = args.image is not None or args.digest is not None
    if has_image_ref and has_split:
        raise ReleaseArchiveError(
            "Нельзя одновременно указывать --image-ref и --image/--digest"
        )
    if has_image_ref:
        match = IMAGE_REF_RE.fullmatch(args.image_ref.strip())
        if not match:
            raise ReleaseArchiveError(
                "Некорректный --image-ref: ожидается <image>@sha256:<64 строчных hex-символа>"
            )
        image = validate_image_name(match.group(1))
        digest = validate_digest(match.group(2))
    elif args.oci_layout is not None and args.digest is not None and args.image is None:
        image = None
        digest = validate_digest(args.digest)
    else:
        if args.image is None or args.digest is None:
            raise ReleaseArchiveError(
                "Укажите --image-ref либо пару --image и --digest"
            )
        image = validate_image_name(args.image)
        digest = validate_digest(args.digest)

    repo_root = (
        Path(args.repo_root).resolve()
        if args.repo_root is not None
        else Path(__file__).resolve().parent.parent
    )
    output_dir = Path(args.output_dir).resolve()
    oci_layout = Path(args.oci_layout).resolve() if args.oci_layout is not None else None

    return ArchiveSpec(
        version=version,
        image=image,
        digest=digest,
        output_dir=output_dir,
        repo_root=repo_root,
        expected_binary_version=expected_binary_version,
        oci_layout=oci_layout,
        verify_only=bool(args.verify_only),
    )


def run_command(
    cmd: list[str],
    *,
    cwd: Path | None = None,
    text: bool = True,
) -> subprocess.CompletedProcess:
    try:
        return subprocess.run(
            cmd,
            cwd=str(cwd) if cwd is not None else None,
            text=text,
            capture_output=True,
            check=False,
        )
    except OSError as exc:
        raise ReleaseArchiveError(f"Не удалось запустить команду '{cmd[0]}': {exc}") from exc


def parse_multi_arch_index(raw_bytes: bytes, expected_digest: str) -> dict[str, str]:
    actual_digest = f"sha256:{sha256_hex(raw_bytes)}"
    if actual_digest != expected_digest:
        raise ReleaseArchiveError(
            f"Несовпадение digest индекса: ожидался {expected_digest}, получен {actual_digest}"
        )

    try:
        payload = json.loads(raw_bytes.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ReleaseArchiveError(f"Не удалось разобрать JSON индекса образа: {exc}") from exc

    if not isinstance(payload, dict):
        raise ReleaseArchiveError("Манифест индекса образа должен быть JSON-объектом")

    media_type = payload.get("mediaType")
    if media_type not in MULTI_ARCH_MEDIA_TYPES:
        raise ReleaseArchiveError(
            f"Ожидался multi-arch индекс (OCI index / Docker manifest list), получен mediaType={media_type!r}"
        )

    manifests = payload.get("manifests")
    if not isinstance(manifests, list):
        raise ReleaseArchiveError("В индексе образа отсутствует список manifests")

    platforms: dict[str, str] = {}
    for entry in manifests:
        if not isinstance(entry, dict):
            continue
        annotations = entry.get("annotations")
        if (
            isinstance(annotations, dict)
            and annotations.get("vnd.docker.reference.type") == "attestation-manifest"
        ):
            continue
        platform = entry.get("platform")
        if not isinstance(platform, dict):
            continue
        os_name = platform.get("os")
        arch_name = platform.get("architecture")
        if os_name == "unknown" or arch_name == "unknown":
            continue
        if os_name != "linux" or arch_name not in TARGET_ARCHES:
            continue
        entry_digest = entry.get("digest")
        if not isinstance(entry_digest, str) or not DIGEST_RE.fullmatch(entry_digest):
            raise ReleaseArchiveError(
                f"Некорректный digest манифеста платформы linux/{arch_name}"
            )
        if arch_name in platforms and platforms[arch_name] != entry_digest:
            raise ReleaseArchiveError(
                f"Найдены конфликтующие манифесты для платформы linux/{arch_name}"
            )
        platforms[arch_name] = entry_digest

    missing = [arch for arch in TARGET_ARCHES if arch not in platforms]
    if missing:
        missing_str = ", ".join(f"linux/{arch}" for arch in missing)
        raise ReleaseArchiveError(
            f"В индексе образа отсутствуют обязательные платформы: {missing_str}"
        )

    return platforms


def validate_regular_nonempty_file(path: Path, label: str) -> None:
    try:
        st = os.lstat(path)
    except OSError as exc:
        raise ReleaseArchiveError(f"Файл {label} не найден: {path}") from exc
    if stat.S_ISLNK(st.st_mode):
        raise ReleaseArchiveError(f"Файл {label} не должен быть символической ссылкой")
    if not stat.S_ISREG(st.st_mode):
        raise ReleaseArchiveError(f"Файл {label} должен быть обычным файлом")
    if st.st_size == 0:
        raise ReleaseArchiveError(f"Файл {label} пуст")


def extract_from_registry(spec: ArchiveSpec, work_dir: Path) -> dict[str, Path]:
    if not spec.image:
        raise ReleaseArchiveError("Для извлечения из реестра необходимо указать --image или --image-ref")

    image_ref = f"{spec.image}@{spec.digest}"
    inspect_proc = run_command(
        ["docker", "buildx", "imagetools", "inspect", "--raw", image_ref],
        text=False,
    )
    if inspect_proc.returncode != 0:
        detail = inspect_proc.stderr.decode("utf-8", errors="replace").strip()
        raise ReleaseArchiveError(
            f"Не удалось получить raw-манифест образа {image_ref}: {detail or 'ошибка docker'}"
        )

    platforms = parse_multi_arch_index(inspect_proc.stdout, spec.digest)
    extracted: dict[str, Path] = {}

    for arch in TARGET_ARCHES:
        platform_ref = f"{spec.image}@{platforms[arch]}"
        platform_flag = f"linux/{arch}"
        pull_proc = run_command(
            ["docker", "pull", "--platform", platform_flag, platform_ref]
        )
        if pull_proc.returncode != 0:
            raise ReleaseArchiveError(
                f"Не удалось загрузить образ для {platform_flag} ({platform_ref}): {pull_proc.stderr.strip()}"
            )

        container_id = ""
        try:
            create_proc = run_command(
                ["docker", "create", "--platform", platform_flag, platform_ref]
            )
            if create_proc.returncode != 0:
                raise ReleaseArchiveError(
                    f"Не удалось создать контейнер для {platform_flag}: {create_proc.stderr.strip()}"
                )
            container_id = create_proc.stdout.strip()
            if not container_id:
                raise ReleaseArchiveError(
                    f"docker create вернул пустой идентификатор контейнера для {platform_flag}"
                )

            dest = work_dir / f"extracted-{arch}" / PROJECT_NAME
            dest.parent.mkdir(parents=True, exist_ok=True)
            cp_proc = run_command(
                ["docker", "cp", f"{container_id}:{BINARY_CONTAINER_PATH}", str(dest)]
            )
            if cp_proc.returncode != 0:
                raise ReleaseArchiveError(
                    f"Не удалось извлечь {BINARY_CONTAINER_PATH} для {platform_flag}: {cp_proc.stderr.strip()}"
                )
            validate_regular_nonempty_file(dest, f"бинарника ({platform_flag})")
            extracted[arch] = dest
        finally:
            if container_id:
                run_command(["docker", "rm", "-f", container_id])

    return extracted


def read_oci_blob(layout_dir: Path, digest: str, label: str) -> bytes:
    match = DIGEST_RE.fullmatch(digest)
    if not match:
        raise ReleaseArchiveError(f"Некорректный digest для {label}: {digest}")
    blob_path = layout_dir / "blobs" / "sha256" / match.group(1)
    if not blob_path.is_file() or blob_path.is_symlink():
        raise ReleaseArchiveError(f"В OCI-layout отсутствует blob для {label}: {digest}")
    data = blob_path.read_bytes()
    actual = f"sha256:{sha256_hex(data)}"
    if actual != digest:
        raise ReleaseArchiveError(
            f"Повреждён blob {label} в OCI-layout: ожидался {digest}, получен {actual}"
        )
    return data


def normalize_tar_path(name: str) -> str:
    cleaned = name.replace("\\", "/")
    while cleaned.startswith("./"):
        cleaned = cleaned[2:]
    return cleaned.strip("/")


def extract_binary_from_oci_layers(
    layout_dir: Path,
    layers: list[dict],
    dest: Path,
    platform_label: str,
) -> None:
    target_rel = BINARY_CONTAINER_PATH.lstrip("/")
    target_parts = target_rel.split("/")
    current_data: bytes | None = None

    for idx, layer in enumerate(layers):
        if not isinstance(layer, dict):
            raise ReleaseArchiveError(
                f"Некорректное описание слоя #{idx} для {platform_label}"
            )
        layer_digest = layer.get("digest")
        if not isinstance(layer_digest, str):
            raise ReleaseArchiveError(
                f"Отсутствует digest слоя #{idx} для {platform_label}"
            )
        layer_bytes = read_oci_blob(
            layout_dir, layer_digest, f"слоя #{idx} ({platform_label})"
        )
        try:
            with tarfile.open(fileobj=io.BytesIO(layer_bytes), mode="r:*") as tf:
                for member in tf.getmembers():
                    rel = normalize_tar_path(member.name)
                    if not rel:
                        continue
                    parts = rel.split("/")
                    if ".." in parts:
                        raise ReleaseArchiveError(
                            f"Небезопасный путь в слое #{idx} ({platform_label}): {member.name}"
                        )
                    # Учитываем OCI whiteout для удаления или перезаписи родительских каталогов.
                    name_base = parts[-1]
                    dir_parts = parts[:-1]
                    if name_base == ".wh..wh..opq":
                        if len(dir_parts) <= len(target_parts) and target_parts[: len(dir_parts)] == dir_parts:
                            current_data = None
                        continue
                    if name_base.startswith(".wh."):
                        removed_parts = dir_parts + [name_base[4:]]
                        if len(removed_parts) <= len(target_parts) and target_parts[: len(removed_parts)] == removed_parts:
                            current_data = None
                        continue

                    if rel == target_rel:
                        if not member.isreg():
                            raise ReleaseArchiveError(
                                f"Путь {BINARY_CONTAINER_PATH} в образе {platform_label} не является обычным файлом"
                            )
                        extracted_stream = tf.extractfile(member)
                        if extracted_stream is None:
                            raise ReleaseArchiveError(
                                f"Не удалось прочитать {BINARY_CONTAINER_PATH} из слоя #{idx} ({platform_label})"
                            )
                        current_data = extracted_stream.read()
        except tarfile.TarError as exc:
            raise ReleaseArchiveError(
                f"Не удалось распаковать слой #{idx} ({platform_label}): {exc}"
            ) from exc

    if current_data is None:
        raise ReleaseArchiveError(
            f"В образе {platform_label} не найден файл {BINARY_CONTAINER_PATH}"
        )
    if not current_data:
        raise ReleaseArchiveError(
            f"Извлечённый файл {BINARY_CONTAINER_PATH} для {platform_label} пуст"
        )
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_bytes(current_data)
    os.chmod(dest, 0o755)


def extract_from_oci_layout(spec: ArchiveSpec, work_dir: Path) -> dict[str, Path]:
    layout_dir = spec.oci_layout
    if layout_dir is None:
        raise ReleaseArchiveError("Путь к OCI-layout не задан")
    if not layout_dir.is_dir():
        raise ReleaseArchiveError(f"Каталог OCI-layout не найден: {layout_dir}")
    if not (layout_dir / "oci-layout").is_file() or not (layout_dir / "index.json").is_file():
        raise ReleaseArchiveError(
            f"Каталог {layout_dir} не является корректным OCI-layout"
        )

    raw_index = read_oci_blob(layout_dir, spec.digest, "индекса образа")
    platforms = parse_multi_arch_index(raw_index, spec.digest)
    extracted: dict[str, Path] = {}

    for arch in TARGET_ARCHES:
        platform_label = f"linux/{arch}"
        manifest_bytes = read_oci_blob(
            layout_dir, platforms[arch], f"манифеста ({platform_label})"
        )
        try:
            manifest = json.loads(manifest_bytes.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError) as exc:
            raise ReleaseArchiveError(
                f"Не удалось разобрать JSON манифеста ({platform_label}): {exc}"
            ) from exc
        if not isinstance(manifest, dict):
            raise ReleaseArchiveError(
                f"Манифест ({platform_label}) должен быть JSON-объектом"
            )
        media_type = manifest.get("mediaType")
        if media_type is not None and media_type not in PLATFORM_MANIFEST_MEDIA_TYPES:
            raise ReleaseArchiveError(
                f"Неожиданный mediaType манифеста ({platform_label}): {media_type!r}"
            )
        layers = manifest.get("layers")
        if not isinstance(layers, list) or not layers:
            raise ReleaseArchiveError(
                f"В манифесте ({platform_label}) отсутствуют слои образа"
            )
        dest = work_dir / f"extracted-{arch}" / PROJECT_NAME
        extract_binary_from_oci_layers(layout_dir, layers, dest, platform_label)
        validate_regular_nonempty_file(dest, f"бинарника ({platform_label})")
        extracted[arch] = dest

    return extracted


def extract_binaries(spec: ArchiveSpec, work_dir: Path) -> dict[str, Path]:
    if spec.oci_layout is not None:
        return extract_from_oci_layout(spec, work_dir)
    return extract_from_registry(spec, work_dir)


def load_source_files(repo_root: Path) -> dict[str, bytes]:
    loaded: dict[str, bytes] = {}
    for rel_name, _mode in SOURCE_FILES:
        path = repo_root / rel_name
        validate_regular_nonempty_file(path, rel_name)
        loaded[rel_name] = path.read_bytes()
    return loaded


def write_tar_gz(archive_path: Path, root_name: str, files: list[tuple[str, bytes, int]]) -> None:
    with archive_path.open("wb") as raw_handle:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw_handle, mtime=0) as gz_handle:
            with tarfile.open(fileobj=gz_handle, mode="w", format=tarfile.GNU_FORMAT) as tf:
                root_info = tarfile.TarInfo(name=root_name)
                root_info.type = tarfile.DIRTYPE
                root_info.mode = 0o755
                root_info.uid = 0
                root_info.gid = 0
                root_info.uname = ""
                root_info.gname = ""
                root_info.mtime = 0
                tf.addfile(root_info)

                for filename, data, mode in files:
                    info = tarfile.TarInfo(name=f"{root_name}/{filename}")
                    info.type = tarfile.REGTYPE
                    info.size = len(data)
                    info.mode = mode
                    info.uid = 0
                    info.gid = 0
                    info.uname = ""
                    info.gname = ""
                    info.mtime = 0
                    tf.addfile(info, io.BytesIO(data))


def write_zip(archive_path: Path, root_name: str, files: list[tuple[str, bytes, int]]) -> None:
    with zipfile.ZipFile(archive_path, mode="w", compression=zipfile.ZIP_DEFLATED) as zf:
        root_info = zipfile.ZipInfo(filename=f"{root_name}/", date_time=(1980, 1, 1, 0, 0, 0))
        root_info.create_system = 3
        root_info.external_attr = (stat.S_IFDIR | 0o755) << 16
        zf.writestr(root_info, b"")

        for filename, data, mode in files:
            info = zipfile.ZipInfo(
                filename=f"{root_name}/{filename}",
                date_time=(1980, 1, 1, 0, 0, 0),
            )
            info.compress_type = zipfile.ZIP_DEFLATED
            info.create_system = 3
            info.external_attr = (stat.S_IFREG | mode) << 16
            zf.writestr(info, data)


def build_kit(
    spec: ArchiveSpec,
    kit_dir: Path,
    binaries: dict[str, Path],
    source_files: dict[str, bytes],
) -> None:
    kit_dir.mkdir(parents=True, exist_ok=True)
    for arch in TARGET_ARCHES:
        binary_bytes = binaries[arch].read_bytes()
        root_name = archive_root_name(spec.version, arch)
        entries = [(PROJECT_NAME, binary_bytes, 0o755)]
        for rel_name, mode in SOURCE_FILES:
            entries.append((rel_name, source_files[rel_name], mode))

        tar_path = kit_dir / archive_filename(spec.version, arch, "tar.gz")
        zip_path = kit_dir / archive_filename(spec.version, arch, "zip")
        write_tar_gz(tar_path, root_name, entries)
        write_zip(zip_path, root_name, entries)

    checksum_lines = [
        f"{sha256_file(kit_dir / name)}  {name}\n"
        for name in expected_archive_names(spec.version)
    ]
    (kit_dir / "SHA256SUMS").write_text("".join(checksum_lines), encoding="utf-8")


def verify_checksums(kit_dir: Path, version: str) -> None:
    sums_path = kit_dir / "SHA256SUMS"
    validate_regular_nonempty_file(sums_path, "SHA256SUMS")
    content = sums_path.read_text(encoding="utf-8")
    lines = content.splitlines()
    if len(lines) != 4:
        raise ReleaseArchiveError(
            f"SHA256SUMS должен содержать ровно 4 строки, найдено {len(lines)}"
        )

    expected_names = set(expected_archive_names(version))
    seen: dict[str, str] = {}
    for line in lines:
        match = SHA256SUMS_LINE_RE.fullmatch(line)
        if not match:
            raise ReleaseArchiveError(
                "Некорректный формат строки в SHA256SUMS: ожидается '<64 hex>  <filename>'"
            )
        digest, name = match.group(1), match.group(2)
        if name in seen:
            raise ReleaseArchiveError(f"Дублирующаяся запись в SHA256SUMS: {name}")
        seen[name] = digest

    if set(seen.keys()) != expected_names:
        raise ReleaseArchiveError(
            "Состав SHA256SUMS не совпадает с ожидаемыми четырьмя архивами"
        )

    for name in sorted(expected_names):
        archive_path = kit_dir / name
        validate_regular_nonempty_file(archive_path, name)
        actual = sha256_file(archive_path)
        if actual != seen[name]:
            raise ReleaseArchiveError(
                f"Несовпадение контрольной суммы для {name}: ожидалось {seen[name]}, получено {actual}"
            )

    sha256sum_bin = shutil.which("sha256sum")
    if sha256sum_bin:
        proc = run_command([sha256sum_bin, "-c", "SHA256SUMS"], cwd=kit_dir)
        if proc.returncode != 0:
            raise ReleaseArchiveError(
                f"Проверка sha256sum -c SHA256SUMS не прошла: {proc.stderr.strip() or proc.stdout.strip()}"
            )


def _validate_archive_entry_path(raw_name: str, root_name: str, archive_name: str) -> tuple[str, bool]:
    if "\\" in raw_name or "\x00" in raw_name:
        raise ReleaseArchiveError(f"Небезопасный путь в архиве {archive_name}: {raw_name!r}")
    if raw_name.startswith("/"):
        raise ReleaseArchiveError(f"Абсолютный путь в архиве {archive_name}: {raw_name!r}")

    is_dir_syntax = raw_name.endswith("/")
    stripped = raw_name.rstrip("/")
    if not stripped:
        raise ReleaseArchiveError(f"Пустой путь записи в архиве {archive_name}")

    parts = stripped.split("/")
    if ".." in parts or "." in parts:
        raise ReleaseArchiveError(f"Выход за пределы каталога в архиве {archive_name}: {raw_name!r}")
    if parts[0] != root_name:
        raise ReleaseArchiveError(
            f"Неожиданный корневой путь в архиве {archive_name}: ожидался {root_name}, получен {parts[0]}"
        )
    if len(parts) > 2:
        raise ReleaseArchiveError(
            f"Неожиданный вложенный путь в архиве {archive_name}: {raw_name!r}"
        )
    return stripped, is_dir_syntax


def inspect_tar_archive(archive_path: Path, root_name: str) -> None:
    seen_files: set[str] = set()
    try:
        with tarfile.open(archive_path, mode="r:gz") as tf:
            for member in tf.getmembers():
                stripped, _ = _validate_archive_entry_path(
                    member.name, root_name, archive_path.name
                )
                if member.issym() or member.islnk():
                    raise ReleaseArchiveError(
                        f"Архив {archive_path.name} содержит запрещённую ссылку: {member.name}"
                    )
                if member.isdir():
                    if stripped != root_name:
                        raise ReleaseArchiveError(
                            f"Архив {archive_path.name} содержит лишний каталог: {member.name}"
                        )
                    continue
                if not member.isreg():
                    raise ReleaseArchiveError(
                        f"Архив {archive_path.name} содержит специальный файл: {member.name}"
                    )
                rel = stripped.split("/", 1)[1] if "/" in stripped else ""
                if rel not in EXPECTED_FILE_MODES:
                    raise ReleaseArchiveError(
                        f"Архив {archive_path.name} содержит лишний файл: {rel}"
                    )
                if rel in seen_files:
                    raise ReleaseArchiveError(
                        f"Архив {archive_path.name} содержит дубликат файла: {rel}"
                    )
                expected_mode = EXPECTED_FILE_MODES[rel]
                actual_mode = stat.S_IMODE(member.mode)
                if actual_mode != expected_mode:
                    raise ReleaseArchiveError(
                        f"Неверные права файла {rel} в {archive_path.name}: "
                        f"ожидалось {oct(expected_mode)}, получено {oct(actual_mode)}"
                    )
                seen_files.add(rel)
    except tarfile.TarError as exc:
        raise ReleaseArchiveError(
            f"Не удалось прочитать tar.gz архив {archive_path.name}: {exc}"
        ) from exc

    if seen_files != set(EXPECTED_FILE_MODES.keys()):
        raise ReleaseArchiveError(
            f"Неполный состав архива {archive_path.name}: найдены {sorted(seen_files)}"
        )


def inspect_zip_archive(archive_path: Path, root_name: str) -> None:
    seen_files: set[str] = set()
    try:
        with zipfile.ZipFile(archive_path, mode="r") as zf:
            for info in zf.infolist():
                stripped, is_dir_syntax = _validate_archive_entry_path(
                    info.filename, root_name, archive_path.name
                )
                unix_mode = info.external_attr >> 16
                if stat.S_ISLNK(unix_mode):
                    raise ReleaseArchiveError(
                        f"Архив {archive_path.name} содержит запрещённую ссылку: {info.filename}"
                    )
                if info.is_dir() or is_dir_syntax:
                    if stripped != root_name:
                        raise ReleaseArchiveError(
                            f"Архив {archive_path.name} содержит лишний каталог: {info.filename}"
                        )
                    continue
                if unix_mode != 0 and not stat.S_ISREG(unix_mode):
                    raise ReleaseArchiveError(
                        f"Архив {archive_path.name} содержит специальный файл: {info.filename}"
                    )
                rel = stripped.split("/", 1)[1] if "/" in stripped else ""
                if rel not in EXPECTED_FILE_MODES:
                    raise ReleaseArchiveError(
                        f"Архив {archive_path.name} содержит лишний файл: {rel}"
                    )
                if rel in seen_files:
                    raise ReleaseArchiveError(
                        f"Архив {archive_path.name} содержит дубликат файла: {rel}"
                    )
                expected_mode = EXPECTED_FILE_MODES[rel]
                actual_mode = stat.S_IMODE(unix_mode)
                if actual_mode != expected_mode:
                    raise ReleaseArchiveError(
                        f"Неверные Unix-права файла {rel} в {archive_path.name}: "
                        f"ожидалось {oct(expected_mode)}, получено {oct(actual_mode)}"
                    )
                seen_files.add(rel)
    except zipfile.BadZipFile as exc:
        raise ReleaseArchiveError(
            f"Повреждённый zip архив {archive_path.name}: {exc}"
        ) from exc

    if seen_files != set(EXPECTED_FILE_MODES.keys()):
        raise ReleaseArchiveError(
            f"Неполный состав архива {archive_path.name}: найдены {sorted(seen_files)}"
        )


def verify_elf_header(binary_path: Path, arch: str) -> None:
    with binary_path.open("rb") as handle:
        header = handle.read(64)
    if len(header) < 20:
        raise ReleaseArchiveError(
            f"Файл {binary_path.name} слишком мал для заголовка ELF ({len(header)} байт)"
        )
    if header[0:4] != b"\x7fELF":
        raise ReleaseArchiveError(f"Файл {binary_path.name} не является ELF-бинарником")
    if header[4] != 2:
        raise ReleaseArchiveError(
            f"Неверная разрядность ELF для {binary_path.name}: ожидается 64-bit (EI_CLASS=2)"
        )
    if header[5] != 1:
        raise ReleaseArchiveError(
            f"Неверный порядок байт ELF для {binary_path.name}: ожидается little-endian (EI_DATA=1)"
        )
    e_machine = struct.unpack_from("<H", header, 18)[0]
    expected_machine = ELF_MACHINES[arch]
    if e_machine != expected_machine:
        raise ReleaseArchiveError(
            f"Неверная архитектура ELF для linux/{arch}: ожидалось e_machine={expected_machine}, получено {e_machine}"
        )


def run_target_binary(binary_path: Path, arch: str, args: list[str]) -> subprocess.CompletedProcess[str]:
    cmd = [str(binary_path), *args]
    try:
        return subprocess.run(cmd, text=True, capture_output=True, check=False)
    except OSError as exc:
        if arch == "arm64" and exc.errno == errno.ENOEXEC:
            qemu = shutil.which("qemu-aarch64") or shutil.which("qemu-aarch64-static")
            if not qemu:
                raise ReleaseArchiveError(
                    "Не удалось запустить arm64-бинарник: нет binfmt_misc и не найден qemu-aarch64"
                ) from exc
            return subprocess.run(
                [qemu, str(binary_path), *args],
                text=True,
                capture_output=True,
                check=False,
            )
        raise ReleaseArchiveError(
            f"Не удалось запустить бинарник для linux/{arch}: {exc}"
        ) from exc


def verify_unpacked_tree(
    unpack_dir: Path,
    root_name: str,
    archive_name: str,
    arch: str,
    expected_files: dict[str, bytes],
    expected_binary_version: str,
    secrets_temp_path: Path,
) -> None:
    top_entries = list(unpack_dir.iterdir())
    if len(top_entries) != 1 or top_entries[0].name != root_name:
        raise ReleaseArchiveError(
            f"После распаковки {archive_name} ожидался один корневой каталог {root_name}"
        )
    root_dir = top_entries[0]
    if root_dir.is_symlink() or not root_dir.is_dir():
        raise ReleaseArchiveError(
            f"Корневой элемент {root_name} после распаковки {archive_name} не является обычным каталогом"
        )

    entries = {entry.name: entry for entry in root_dir.iterdir()}
    if set(entries.keys()) != set(EXPECTED_FILE_MODES.keys()):
        raise ReleaseArchiveError(
            f"Неверный состав распакованного {archive_name}: {sorted(entries.keys())}"
        )

    for rel_name, entry in entries.items():
        st = os.lstat(entry)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
            raise ReleaseArchiveError(
                f"Элемент {rel_name} после распаковки {archive_name} не является обычным файлом"
            )
        mode = stat.S_IMODE(st.st_mode)
        if mode & 0o7000:
            raise ReleaseArchiveError(
                f"Недопустимые специальные биты прав у {rel_name} в {archive_name}: {oct(mode)}"
            )
        if mode & 0o022:
            raise ReleaseArchiveError(
                f"Недопустимые права записи для группы/остальных у {rel_name} в {archive_name}: {oct(mode)}"
            )
        if rel_name == PROJECT_NAME:
            if (mode & 0o700) != 0o700:
                raise ReleaseArchiveError(
                    f"Бинарник {rel_name} после распаковки {archive_name} не является исполнимым: {oct(mode)}"
                )
        elif mode & 0o111:
            raise ReleaseArchiveError(
                f"Файл {rel_name} после распаковки {archive_name} не должен быть исполнимым: {oct(mode)}"
            )

        actual_bytes = entry.read_bytes()
        if actual_bytes != expected_files[rel_name]:
            raise ReleaseArchiveError(
                f"Содержимое файла {rel_name} в {archive_name} не совпадает с эталоном"
            )

    binary_path = root_dir / PROJECT_NAME
    verify_elf_header(binary_path, arch)

    version_proc = run_target_binary(binary_path, arch, ["--version"])
    expected_version_output = f"{PROJECT_NAME} {expected_binary_version}"
    if version_proc.returncode != 0:
        raise ReleaseArchiveError(
            f"Команда --version завершилась ошибкой для {archive_name} "
            f"(код {version_proc.returncode}): {version_proc.stderr.strip()}"
        )
    actual_version_output = version_proc.stdout.strip()
    if actual_version_output != expected_version_output:
        raise ReleaseArchiveError(
            f"Неверная версия бинарника в {archive_name}: "
            f"ожидалось '{expected_version_output}', получено '{actual_version_output}'"
        )

    config_path = root_dir / "config.example.toml"
    check_proc = run_target_binary(
        binary_path,
        arch,
        [
            "check-config",
            "--config",
            str(config_path),
            "--secrets-file",
            str(secrets_temp_path),
        ],
    )
    if check_proc.returncode != 0:
        raise ReleaseArchiveError(
            f"Проверка check-config завершилась ошибкой для {archive_name} "
            f"(код {check_proc.returncode}): {check_proc.stderr.strip()}"
        )


def verify_kit(
    spec: ArchiveSpec,
    kit_dir: Path,
    binaries: dict[str, Path],
    source_files: dict[str, bytes],
    work_dir: Path,
) -> None:
    if not kit_dir.is_dir():
        raise ReleaseArchiveError(f"Каталог комплекта не найден: {kit_dir}")

    verify_checksums(kit_dir, spec.version)

    secrets_temp = work_dir / "secrets-check.env"
    secrets_temp.write_bytes(source_files["secrets.env.example"])
    os.chmod(secrets_temp, 0o600)

    for arch in TARGET_ARCHES:
        root_name = archive_root_name(spec.version, arch)
        expected_files = {PROJECT_NAME: binaries[arch].read_bytes(), **source_files}

        for fmt in ARCHIVE_FORMATS:
            name = archive_filename(spec.version, arch, fmt)
            archive_path = kit_dir / name
            unpack_dir = work_dir / f"unpack-{arch}-{fmt}"
            unpack_dir.mkdir(parents=True, exist_ok=True)

            if fmt == "tar.gz":
                inspect_tar_archive(archive_path, root_name)
                proc = run_command(["tar", "-xzf", str(archive_path), "-C", str(unpack_dir)])
                if proc.returncode != 0:
                    raise ReleaseArchiveError(
                        f"Ошибка распаковки {name} командой tar: {proc.stderr.strip()}"
                    )
            else:
                inspect_zip_archive(archive_path, root_name)
                proc = run_command(["unzip", "-q", str(archive_path), "-d", str(unpack_dir)])
                if proc.returncode != 0:
                    raise ReleaseArchiveError(
                        f"Ошибка распаковки {name} командой unzip: {proc.stderr.strip()}"
                    )

            verify_unpacked_tree(
                unpack_dir=unpack_dir,
                root_name=root_name,
                archive_name=name,
                arch=arch,
                expected_files=expected_files,
                expected_binary_version=spec.expected_binary_version,
                secrets_temp_path=secrets_temp,
            )


def publish_kit_atomically(kit_dir: Path, output_dir: Path, version: str) -> None:
    artifact_names = [*expected_archive_names(version), "SHA256SUMS"]
    if output_dir.exists() and not output_dir.is_dir():
        raise ReleaseArchiveError(
            f"Целевой путь --output-dir существует и не является каталогом: {output_dir}"
        )

    output_dir.parent.mkdir(parents=True, exist_ok=True)
    staging_dir = Path(
        tempfile.mkdtemp(dir=str(output_dir.parent), prefix=".release-archives-stage-")
    )
    try:
        for name in artifact_names:
            shutil.copy2(kit_dir / name, staging_dir / name)

        if not output_dir.exists():
            os.replace(staging_dir, output_dir)
            return

        for name in artifact_names:
            os.replace(staging_dir / name, output_dir / name)
    finally:
        if staging_dir.exists():
            shutil.rmtree(staging_dir, ignore_errors=True)


def execute(spec: ArchiveSpec) -> None:
    source_files = load_source_files(spec.repo_root)
    with tempfile.TemporaryDirectory(prefix="msf-release-archives-") as tmp:
        work_dir = Path(tmp)
        binaries = extract_binaries(spec, work_dir)
        if spec.verify_only:
            verify_kit(spec, spec.output_dir, binaries, source_files, work_dir)
            return

        kit_dir = work_dir / "kit"
        build_kit(spec, kit_dir, binaries, source_files)
        verify_kit(spec, kit_dir, binaries, source_files, work_dir)
        publish_kit_atomically(kit_dir, spec.output_dir, spec.version)


def main(argv: list[str] | None = None) -> int:
    try:
        spec = parse_args(argv)
        execute(spec)
    except ReleaseArchiveError as exc:
        print(f"Ошибка: {exc}", file=sys.stderr)
        return 1

    action = "Проверен" if spec.verify_only else "Собран и проверен"
    print(
        f"{action} комплект релизных архивов {spec.version} "
        f"(digest: {spec.digest}, платформы: linux/amd64, linux/arm64, "
        f"каталог: {spec.output_dir})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
