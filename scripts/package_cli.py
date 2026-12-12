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
