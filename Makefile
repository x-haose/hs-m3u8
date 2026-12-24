.PHONY: check ffmpeg ffmpeg_present licenses fuzz \
	rs_check rs_fmt rs_lint rs_clippy rs_clippy_bindgen rs_doc rs_test rs_cov \
	py_check py_cov py_env py_develop py_stubs py_test cli_test compat

FFMPEG_DIST := third_party/ffmpeg/dist

# Python 开发环境：uv 把开发工具装进 $(VENV)，Python 默认用支持的最低版本，换版本另给目录（如 make py_test
# VENV=.venv-3.15 UV_PYTHON=3.15）；PyO3 的构建脚本按它确定 Python 版本与链接参数
VENV ?= .venv
UV_PYTHON ?= 3.12
export UV_PYTHON
export UV_PROJECT_ENVIRONMENT := $(VENV)
PYTHON := $(abspath $(VENV)/bin/python)
export PYO3_PYTHON := $(PYTHON)

# README 里的 Python 示例抽成文件（每个代码块一个）放在这里做类型检查
README_EXAMPLES := target/readme-examples

check: rs_check py_check cli_test py_cov compat

cli_test: py_develop
	cargo build --locked -p hs-m3u8-cli --target-dir target
	uv run --no-sync pytest tests/python/cli_cases.py

# 播放列表与字幕解析器的模糊测试（fuzz/，独立的工作区）：先查它的依赖安全公告与 clippy，再每个目标跑 FUZZ_SECONDS 秒。
# 目标平台取这个工具链的主机平台：cargo-fuzz 默认取它自己编译时的平台，预编译的 Linux 版是 musl，与 sanitizer 不兼容。
# 工具链为 fuzz/rust-toolchain.toml 固定的 nightly（cargo-fuzz 要它），在 fuzz/ 下运行即用它。找到的输入在
# fuzz/artifacts/<目标>/，运行中积累的语料在 fuzz/corpus/<目标>/，种子语料在 fuzz/seeds/<目标>/
FUZZ_SECONDS ?= 60
FUZZ_TARGETS := hls mpd webvtt
fuzz:
	@cd fuzz && cargo fuzz --version >/dev/null 2>&1 || { echo "缺少 fuzz/rust-toolchain.toml 的工具链或 cargo-fuzz，版本见 .github/workflows/rust.yml"; exit 1; }
	cargo deny --manifest-path fuzz/Cargo.toml --locked check advisories
	cd fuzz && cargo clippy --locked --all-targets -- -D warnings
	cd fuzz && for target in $(FUZZ_TARGETS); do \
		mkdir -p corpus/$$target && \
		cargo fuzz run --target "$$(rustc -vV | sed -n 's/^host: //p')" $$target corpus/$$target seeds/$$target \
			-- -max_total_time=$(FUZZ_SECONDS) || exit 1; \
	done

# 对外契约（Python 接口、任务目录格式）与最近的发布比较；要完整的提交历史与标签
compat: py_env
	uv run --no-sync python scripts/check_compat.py

# Rust 的全部检查；CI 按平台调用其中的子目标
rs_check: rs_fmt rs_lint rs_clippy rs_doc rs_test rs_cov

# fuzz/ 是独立的工作区，另查
rs_fmt:
	cargo fmt --all --check
	cargo fmt --manifest-path fuzz/Cargo.toml --check

# 与平台无关的检查：依赖方向与 unsafe 的位置、压制属性与注释、预编译 FFmpeg 与 build.sh 是否一致、依赖的安全公告与
# 许可证、随发布包分发的声明是否最新
rs_lint: py_env
	scripts/check_deps.sh
	scripts/check_no_suppression.sh
	scripts/check_prebuilt_ffmpeg.sh
	@cargo deny --version >/dev/null 2>&1 || { echo "缺少 cargo-deny，版本见 .github/workflows/rust.yml"; exit 1; }
	cargo deny --locked check
	uv run --no-sync python scripts/licenses.py --check

# 依赖或 FFmpeg 版本变了之后重新生成 LICENSES 下的声明
licenses: py_env
	uv run --no-sync python scripts/licenses.py

rs_clippy: ffmpeg_present py_env
	cargo clippy --workspace --all-targets -- -D warnings

# hs-m3u8-ffmpeg-sys 的 bindgen 特性（构建脚本里生成绑定的代码）；要 libclang，不在 rs_check 里，CI 在 macOS 上查
rs_clippy_bindgen: ffmpeg_present
	cargo clippy -p hs-m3u8-ffmpeg-sys --features bindgen --all-targets -- -D warnings

# 文档注释里的链接须都能解析（含私有项）：改名、删除后留下的断链在这里失败
rs_doc: ffmpeg_present py_env
	RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --document-private-items

rs_test: ffmpeg_present py_env
	cargo test --workspace

# 数据正确性模块（hls、dash、subtitle、core、remux）的行覆盖各自不低于 80%
rs_cov: ffmpeg_present
	@cargo llvm-cov --version >/dev/null 2>&1 || { echo "缺少 cargo-llvm-cov，版本见 .github/workflows/rust.yml"; exit 1; }
	# 源码改动后旧的插桩产物会混进统计，先清掉
	cargo llvm-cov clean --workspace
	cargo llvm-cov -p hs-m3u8-hls --fail-under-lines 80 --summary-only
	cargo llvm-cov -p hs-m3u8-dash --fail-under-lines 80 --summary-only
	cargo llvm-cov -p hs-m3u8-subtitle --fail-under-lines 80 --summary-only
	cargo llvm-cov -p hs-m3u8-core --fail-under-lines 80 --summary-only
	cargo llvm-cov -p hs-m3u8-remux --fail-under-lines 80 --summary-only

# 装好的 FFmpeg 须是当前的构建脚本装的（标记文件是装它的脚本的副本）：改了组件而本地没重新构建时在这里失败，不让
# 测试以缺组件的样子失败
FFMPEG_MARKER := $(FFMPEG_DIST)/.hs-m3u8-ffmpeg

ffmpeg_present:
	@test -d $(FFMPEG_DIST)/include || { echo "缺少 $(FFMPEG_DIST)，先运行 make ffmpeg"; exit 1; }
	@cmp -s $(FFMPEG_MARKER) third_party/ffmpeg/build.sh || \
		{ echo "$(FFMPEG_DIST) 不是当前的 third_party/ffmpeg/build.sh 装的，先运行 make ffmpeg"; exit 1; }

ffmpeg:
	third_party/ffmpeg/build.sh

# --inexact：不卸掉 maturin develop 装进来的 hs-m3u8（pyproject 里 package = false，uv 不认它）
py_env:
	uv sync --locked --inexact

# 构建扩展模块（调试版）并装进 .venv
py_develop: py_env ffmpeg_present
	uv run --no-sync maturin develop --uv

# 运行 stub_gen：内嵌 Python 解释器，PYTHONHOME 指明标准库的位置，LD_LIBRARY_PATH 让 Linux 上找得到 libpython（uv 装的
# Python 不在系统的库路径里）
STUB_GEN = PYTHONHOME="$$($(PYTHON) -c 'import sys; print(sys.base_prefix)')" \
	LD_LIBRARY_PATH="$$($(PYTHON) -c 'import sysconfig; print(sysconfig.get_config_var("LIBDIR"))')" \
	cargo run --locked -q -p hs-m3u8-py --bin stub_gen

# 由 crates/py 的定义重新生成存根与 __init__.py
py_stubs: py_env ffmpeg_present
	$(STUB_GEN)

# 构建扩展模块并跑 Python 的端到端测试
py_test: py_develop
	uv run --no-sync pytest

# Python 绑定（对外契约）的覆盖率，行覆盖不低于 80%：插桩构建后生成一遍存根、把扩展模块打成 wheel 装进单独的 venv
# 跑一遍 Python 的端到端测试，两者即这个 crate 的全部用途。插桩产物与 venv 都在 PY_COV 下：maturin develop 会把扩展
# 模块就地放进 python/hs_m3u8，不用它，免得插桩版顶替开发环境里的那份。生成存根同 py_stubs，会改写 python/hs_m3u8
# 下被跟踪的存根
PY_COV := $(abspath target/py-cov)
py_cov: py_env ffmpeg_present
	@cargo llvm-cov --version >/dev/null 2>&1 || { echo "缺少 cargo-llvm-cov，版本见 .github/workflows/rust.yml"; exit 1; }
	rm -rf $(PY_COV)/dist $(PY_COV)/venv
	UV_PROJECT_ENVIRONMENT=$(PY_COV)/venv uv sync --locked
	export CARGO_TARGET_DIR=$(PY_COV)/target UV_PROJECT_ENVIRONMENT=$(PY_COV)/venv && \
	eval "$$(cargo llvm-cov show-env --sh)" && \
	cargo llvm-cov clean --workspace && \
	$(STUB_GEN) && \
	uv run --no-sync maturin build --locked --out $(PY_COV)/dist && \
	uv pip install --python $(PY_COV)/venv/bin/python $(PY_COV)/dist/*.whl && \
	uv run --no-sync pytest && \
	cargo llvm-cov report -p hs-m3u8-py --fail-under-lines 80 --summary-only

# Python 绑定的检查；端到端测试由 py_test 或 py_cov 跑
py_check: py_stubs py_develop
	@# 生成的文件须已提交或暂存：重新生成后与暂存区一致，且没有未纳入版本库的新文件
	git diff --exit-code -- python/hs_m3u8
	@test -z "$$(git ls-files --others --exclude-standard -- python/hs_m3u8)" || { git ls-files --others --exclude-standard -- python/hs_m3u8; echo "以上生成的文件未纳入版本库"; exit 1; }
	uv run --no-sync ruff format --check python tests/python tests/scripts scripts examples
	uv run --no-sync ruff check python tests/python tests/scripts scripts examples
	@# 类型检查含 scripts/check_typing.py：按取值写全的 match 须是穷尽的
	uv run --no-sync mypy
	uv run --no-sync basedpyright --pythonpath $(PYTHON)
	@# README 里的示例同样要过类型检查，接口改了而示例没跟上时在这里失败
	rm -rf $(README_EXAMPLES) && mkdir -p $(README_EXAMPLES)
	awk -v dir=$(README_EXAMPLES) '/^```python$$/ { n++; file = dir "/example_" n ".py"; next } /^```$$/ { file = "" } file != "" { print > file }' README.md
	uv run --no-sync mypy $(README_EXAMPLES)
	uv run --no-sync basedpyright --pythonpath $(PYTHON) $(README_EXAMPLES)
	@# pyo3-stub-gen 不生成 @disjoint_base（PEP 800），而 PyO3 的类在运行时都是 disjoint base；只影响对多重继承原生类的检查
	uv run --no-sync python -m mypy.stubtest hs_m3u8 --ignore-disjoint-bases
	uv run --no-sync python scripts/check_python_api.py
