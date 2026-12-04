#!/usr/bin/env bash
# 依赖方下载的预编译 FFmpeg（crates/ffmpeg-sys/build/download.rs 的 VERSION 与 REVISION 对应的标签）须由当前的 build.sh
# 编出：标签处的 build.sh 与现在的除注释行、空行外不同即失败。hs-m3u8-ffmpeg-sys 的 package.metadata.ffmpeg 也须与它们
# 一致，随包发布的 README 指向同一个 Release。要仓库的标签（git fetch --tags）。
set -euo pipefail
cd "$(dirname "$0")/.."

constant() { sed -n "s/^const $1: [^=]* = \"\{0,1\}\([^\";]*\)\"\{0,1\};\$/\1/p" crates/ffmpeg-sys/build/download.rs; }
code() { sed -e '/^[[:space:]]*#/d' -e '/^[[:space:]]*$/d'; }

tag="ffmpeg-$(constant VERSION)-$(constant REVISION)"
published=$(git show "$tag:third_party/ffmpeg/build.sh")
if ! diff <(code <<< "$published") <(code < third_party/ffmpeg/build.sh); then
  echo "build.sh 与编出预编译库 $tag 的不同：发新的一版预编译库，步骤见 CONTRIBUTING.md「发布」" >&2
  exit 1
fi

source_sha256=$(sed -n 's/^SHA256=//p' third_party/ffmpeg/build.sh)
for line in "version = \"$(constant VERSION)\"" "source-sha256 = \"$source_sha256\"" "release = \"$tag\""; do
  if ! sed -n '/^\[package.metadata.ffmpeg\]$/,/^$/p' crates/ffmpeg-sys/Cargo.toml | grep -qxF -- "$line"; then
    echo "crates/ffmpeg-sys/Cargo.toml 的 package.metadata.ffmpeg 里应有：$line" >&2
    exit 1
  fi
done

for readme in crates/core/README.md crates/ffmpeg-sys/README.md; do
  if grep -oE 'ffmpeg-[0-9.]+-[0-9]+' "$readme" | grep -vxF -- "$tag" >&2; then
    echo "以上是 $readme 里旧的 Release 标签，应为 $tag" >&2
    exit 1
  fi
done
