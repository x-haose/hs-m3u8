//! 生成 `python/hs_m3u8/_native/__init__.pyi` 与 `python/hs_m3u8/__init__.py`（位置取自仓库根的 pyproject.toml）。

fn main() -> pyo3_stub_gen::Result<()> {
    hs_m3u8_py::stub_info()?.generate()?;
    // 嵌套枚举的空行也会带上外层缩进。
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../python/hs_m3u8/_native/__init__.pyi");
    let stub = std::fs::read_to_string(&path)?;
    let mut text = String::with_capacity(stub.len());
    for line in stub.lines() {
        text.push_str(line.trim_end());
        text.push('\n');
    }
    std::fs::write(path, text)?;
    Ok(())
}
