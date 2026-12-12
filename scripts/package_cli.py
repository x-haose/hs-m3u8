"""为指定目标打包独立 CLI，附上运行时依赖声明、FFmpeg 源码和校验值。"""

import argparse
import hashlib
import shutil
import tarfile
import tempfile
import tomllib
import zipfile
from pathlib import Path

from licenses import ROOT, ffmpeg_release, found_crates, notice, release_targets, third_party


def digest(path: Path) -> str:
    """文件的 SHA-256 十六进制摘要。"""
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


HEADER_SIZE = 64
PE_HEADER_SIZE = 24
PE32_PLUS_MIN_SIZE = 112
PE_SECTION_SIZE = 40
ELF64_PROGRAM_HEADER_SIZE = 56
PE_EXECUTABLE = 0x0002
PE_DLL = 0x2000


def binary_target(binary: Path) -> str:
    """检查本项目四个 release 目标的架构、程序类型和头部长度，实际可运行性由解包测试验证。"""
    length = binary.stat().st_size
    with binary.open("rb") as stream:
        header = stream.read(HEADER_SIZE)
        if len(header) == HEADER_SIZE:
            if header.startswith(bytes.fromhex("cf fa ed fe 0c 00 00 01")):
                # Mach-O 64，MH_EXECUTE，加载命令须在文件内。
                commands = int.from_bytes(header[20:24], "little")
                if header[12:16] == b"\x02\0\0\0" and 0 < commands < length - 32:
                    return "aarch64-apple-darwin"
            elif header.startswith(b"\x7fELF\x02\x01\x01"):
                target = elf_target(header, length)
                if target:
                    return target
            elif header.startswith(b"MZ"):
                offset = int.from_bytes(header[60:64], "little")
                stream.seek(offset)
                pe = stream.read(PE_HEADER_SIZE)
                if pe.startswith(b"PE\0\0\x64\x86") and len(pe) == PE_HEADER_SIZE:
                    sections = int.from_bytes(pe[6:8], "little")
                    optional = int.from_bytes(pe[20:22], "little")
                    flags = int.from_bytes(pe[22:24], "little")
                    # x64 PE32+ 的可执行映像，排除 DLL 和截断的可选头。
                    if (
                        flags & (PE_DLL | PE_EXECUTABLE) == PE_EXECUTABLE
                        and offset >= HEADER_SIZE
                        and optional >= PE32_PLUS_MIN_SIZE
                        and sections > 0
                        and offset + PE_HEADER_SIZE + optional + sections * PE_SECTION_SIZE < length
                        and stream.read(2) == b"\x0b\x02"
                    ):
                        return "x86_64-pc-windows-msvc"
    message = f"无法识别可执行文件的目标平台，文件为 {binary}"
    raise ValueError(message)


def elf_target(header: bytes, length: int) -> str | None:
    """ELF64 小端，允许有入口地址的 ET_EXEC 和 PIE，程序头表须在文件内。"""
    kind = int.from_bytes(header[16:18], "little")
    offset = int.from_bytes(header[32:40], "little")
    count = int.from_bytes(header[56:58], "little")
    if (
        kind not in {2, 3}
        or not any(header[24:32])
        or not count
        or offset < len(header)
        or int.from_bytes(header[52:54], "little") != HEADER_SIZE
        or int.from_bytes(header[54:56], "little") != ELF64_PROGRAM_HEADER_SIZE
        or offset + ELF64_PROGRAM_HEADER_SIZE * count >= length
    ):
        return None
    return {b"\x3e\x00": "x86_64-unknown-linux-gnu", b"\xb7\x00": "aarch64-unknown-linux-gnu"}.get(header[18:20])


def package(target: str, binary: Path, dest: Path) -> None:
    """Windows 使用 ZIP，其他目标使用 tar.gz 保留执行权限。"""
    version = tomllib.loads((ROOT / "crates/cli/Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    windows = target.endswith("-windows-msvc")
    name = f"hs-m3u8-{version}-{target}"
    archive = name + (".zip" if windows else ".tar.gz")
    ffmpeg, expected = ffmpeg_release()
    source = ROOT / "third_party/ffmpeg/build" / f"ffmpeg-{ffmpeg}.tar.xz"
    if digest(source) != expected:
        message = f"{source} 的 SHA-256 与构建脚本不符"
        raise ValueError(message)
    dest.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=dest) as tmp:
        work = Path(tmp)
        bundle = work / name
        licenses = bundle / "LICENSES"
        licenses.mkdir(parents=True)
        executable = bundle / ("hs-m3u8.exe" if windows else "hs-m3u8")
        shutil.copyfile(binary, executable)
        actual = binary_target(executable)
        if actual != target:
            message = f"期望目标平台为 {target}，二进制实际为 {actual}"
            raise ValueError(message)
        executable.chmod(0o755)
        shutil.copyfile(ROOT / "crates/cli/README.md", bundle / "README.md")
        shutil.copyfile(ROOT / "LICENSE", bundle / "LICENSE")
        shutil.copyfile(ROOT / "LICENSES/FFmpeg-LGPL-2.1.txt", licenses / "FFmpeg-LGPL-2.1.txt")
        (licenses / "NOTICE.txt").write_text(notice(cli=True), encoding="utf-8")
        text = third_party("hs-m3u8 CLI", found_crates("hs-m3u8-cli"))
        (licenses / "THIRD-PARTY-RUST.txt").write_text(text, encoding="utf-8")
        if windows:
            with zipfile.ZipFile(work / archive, "w", zipfile.ZIP_DEFLATED) as zipped:
                for path in sorted(bundle.rglob("*")):
                    if path.is_file():
                        zipped.write(path, path.relative_to(work))
        else:
            with tarfile.open(work / archive, "w:gz") as tar:
                tar.add(bundle, arcname=name)
        checksum = f"{archive}.sha256"
        (work / checksum).write_text(f"{digest(work / archive)}  {archive}\n", encoding="ascii")
        shutil.copyfile(source, work / source.name)
        for filename in (source.name, archive, checksum):
            (work / filename).replace(dest / filename)


def main() -> None:
    """从 Cargo 的 release 产物生成本地发行包。"""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", choices=release_targets())
    parser.add_argument("binary", type=Path)
    parser.add_argument("--dest", type=Path, default=ROOT / "target/dist")
    args = parser.parse_args()
    package(args.target, args.binary, args.dest)


if __name__ == "__main__":
    main()
