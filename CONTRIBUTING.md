# 参与开发

## 代码结构

| 目录 | 内容 |
|---|---|
| `crates/hls` | 播放列表解析、规范化、选轨 |
| `crates/dash` | DASH 清单（MPD）解析，换成与 HLS 相同的模型 |
| `crates/core` | 下载、解密与校验、续传、直播录制、合并（Rust 公开 API 未定型） |
| `crates/remux` | 转封装为 MP4 或 Matroska（静态链接的精简 FFmpeg） |
| `crates/ffmpeg-sys` | FFmpeg 的原始绑定与静态库的来源（下载预编译的，或自己编译的） |
| `crates/subtitle` | WebVTT、TTML 的解析，SRT、WebVTT、mov_text 的写出 |
| `crates/sysproxy` | 读系统的代理设置 |
| `crates/py` | Python 绑定（`hs_m3u8`） |

桌面下载器在独立的仓库 [hs-dlx](https://github.com/x-haose/hs-dlx)，经 git 依赖使用这里的 `hs-m3u8-core`。

## 环境与检查

需要：Rust（版本由 `rust-toolchain.toml` 固定）、[uv](https://docs.astral.sh/uv/)（版本见 `pyproject.toml` 的 `required-version`）、cargo-deny 与 cargo-llvm-cov（版本见 `.github/workflows/rust.yml`）；macOS 另需 Xcode 命令行工具；编译 FFmpeg 还要 C 编译器、make、curl 与 xz。Python 开发工具由 uv 按 `uv.lock` 装进 `.venv`（默认 Python 3.12）。

```bash
make ffmpeg       # 下载并编译精简 FFmpeg 静态库到 third_party/ffmpeg/dist，只需一次
make check        # 全部检查：Rust（格式、依赖方向、禁止压制属性、cargo-deny、随发布包的声明、clippy、文档、测试、覆盖率）、Python 与对外契约
make py_develop   # 构建扩展模块并装进 .venv
make py_test      # Python 端到端测试
make py_cov       # Python 绑定的覆盖率：插桩后生成一遍存根、跑一遍端到端测试
make py_stubs     # 改了绑定的类型后重新生成类型存根（python/hs_m3u8）
make licenses     # 依赖或 FFmpeg 的版本变了之后重新生成 LICENSES 下的声明
make compat       # 对外契约与最近的发布比较：Python 接口（griffe）、已发布的任务目录样本不得改动
uv run --no-sync python examples/download.py   # 运行示例（先 make ffmpeg 与 make py_develop）
```

## 发布

发布 Rust 包到 crates.io：升 `Cargo.toml` 里 `workspace.package` 的版本与 `workspace.dependencies` 里各包要求的版本（`hs-m3u8-ffmpeg-sys` 的版本在它自己的 `Cargo.toml`），更新 `Cargo.lock` 与 `fuzz/Cargo.lock`，用 `cargo publish --workspace --dry-run` 试过后在 main 上 `cargo publish --workspace`。中途失败时（如 crates.io 对新包名限速：连发 5 个后每 10 分钟 1 个）用 `-p` 补发剩下的。发布后不能删除，只能撤回（yank）。

预编译的 FFmpeg 由 `.github/workflows/ffmpeg.yml` 编出：手动运行只把各目标的压缩包作为附件，推标签 `ffmpeg-<FFmpeg 版本>-<构建修订号>` 时发布成同名的 Release。改了 `build.sh`（注释与空行之外）后 `make check` 失败，要在同一个分支上发新的一版再合入：

1. 推新标签（同一 FFmpeg 版本的下一个修订号，换了版本从 1 起），等 Release 发出；
2. 把版本、修订号与 `SHA256SUMS` 里各目标的哈希写进 `crates/ffmpeg-sys/build/download.rs`，更新 `crates/ffmpeg-sys/Cargo.toml` 的 `package.metadata.ffmpeg`，`crates/core/README.md` 与 `crates/ffmpeg-sys/README.md` 里的 Release 链接换成新的；
3. `hs-m3u8-ffmpeg-sys` 与工作区的版本都升次版本号：依赖方 `cargo update` 时不会换掉链接的 FFmpeg。

Release 发出后不删除重建：打包不逐字节可复现，重编的哈希不同，写死旧哈希的版本就下载不了。

FFmpeg 的绑定（`crates/ffmpeg-sys/src/bindings`）以 CI 生成的为准：换了 FFmpeg 或改了 `crates/ffmpeg-sys/build/generate.rs` 里的清单后推上去，CI 在各目标上重新生成，与仓库里的不一致时失败，并把新文件作为附件 `ffmpeg-bindings-<目标>` 上传，照它提交。不同的 libclang 生成的文件会有细微差别（如指针的 const）；CI 用的是运行机镜像里的（manylinux 容器的 clang-devel、macOS 的 Xcode、Windows 预装的 LLVM，版本打印在这一步的日志里），镜像更新换了 libclang 时也可能要照附件重新提交。本地的 `scripts/ffmpeg_bindings.py`（要 libclang）只用于调试。

## 其他

换 Python 版本另给目录，如 `make py_test VENV=.venv-3.15 UV_PYTHON=3.15`。Windows：在已加载 MSVC 环境的 MSYS2 中运行 `third_party/ffmpeg/build.sh`，其余步骤见 `.github/workflows/rust.yml`。发布用的 sdist 与各平台 wheel 由 `.github/workflows/wheels.yml` 构建并测试；推送标签 `v<主>.<次>.<修订>`（与 `crates/py/Cargo.toml` 的版本一致，提交已在 main 上）时，另对那个提交跑 `.github/workflows/rust.yml` 的全部检查，都通过后发布到 PyPI。升了 job.json 的格式版本（`crates/core/src/workdir/record.rs`）时，用 `cargo test -p hs-m3u8-core --test e2e -- --ignored --exact samples::write_samples` 生成新版本的任务目录样本；升了 outputs.json 的（`outputs.rs`）时，照 `tests/fixtures/workdir/outputs` 下已有的写法手写新版本各平台的记录与推出的保留名。没有当前版本的样本时测试失败。

## 从源码安装

没有预编译 wheel 的平台上，pip 会下载源码分发包构建。需要 Rust（rustup 按 `rust-toolchain.toml` 装对应的版本）、C 编译器、make 与 xz；FFmpeg 要先单独编译（源码分发包里带着 FFmpeg 的源码包，不必另外下载）。FFmpeg 的绑定只预生成了有 wheel 的那几个目标的，其他平台要另装 libclang，并把最后一步换成 `pip install . --config-settings="build-args=--features bindgen"`，在构建时生成绑定：

```bash
pip download --no-binary :all: --no-deps hs-m3u8
tar -xzf hs_m3u8-*.tar.gz
cd hs_m3u8-*/
bash third_party/ffmpeg/build.sh
pip install .
```

Windows 上在已加载 MSVC 环境的 MSYS2 里运行 `build.sh`。已按同一版本 `build.sh` 的参数编译安装过 FFmpeg 时，把环境变量 `FFMPEG_DIR` 设为它的安装目录，再直接 `pip install hs-m3u8` 即可（其他平台同样要加上面的 `--config-settings`）。
