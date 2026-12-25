//! 同目录写完再以硬链接发布，避免覆盖其他进程创建的文件。

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use hs_m3u8_core::{Error, Leftover, LeftoverKind, OutputOptions};
use serde_json::Value;

use crate::{Result, invalid, io_error};

pub struct Metadata {
    path: PathBuf,
    temp: PathBuf,
    file: File,
}

// 尚未创建的输出也可能经过父目录中的符号链接。
fn physical(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path).map_err(io_error("定位", path))?;
    let mut at = absolute.as_path();
    loop {
        match at.canonicalize() {
            Ok(mut found) => {
                for part in absolute
                    .strip_prefix(at)
                    .expect("at 是 absolute 的祖先")
                    .components()
                {
                    match part {
                        std::path::Component::ParentDir => {
                            found.pop();
                        }
                        other => found.push(other),
                    }
                }
                return Ok(found);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && at.parent().is_some() => {
                at = at.parent().expect("已确认有上级目录");
            }
            Err(e) => return Err(io_error("解析", path)(e)),
        }
    }
}

fn check(path: &Path, out: &OutputOptions) -> Result<()> {
    let work = out.resolved_work_dir()?;
    let file = out.target.file().map(|f| f.path.as_path());
    let subtitles = out.target.subtitles().map(|s| s.path.as_path());
    for other in [Some(work.as_path()), file, out.target.hls(), subtitles]
        .into_iter()
        .flatten()
    {
        let other = physical(other)?;
        if path.starts_with(&other) || other.starts_with(path) {
            return Err(invalid("元数据路径与任务目录或输出冲突"));
        }
    }
    let sub_stem_source = if out.subtitles.files.is_some() {
        file
    } else {
        subtitles
    };
    if let Some(base) = sub_stem_source {
        let base = physical(base)?;
        if base.parent() == path.parent()
            && let Some(stem) = base.file_stem()
            && path.file_name().is_some_and(|name| {
                name.to_string_lossy()
                    .starts_with(&format!("{}.", stem.to_string_lossy()))
            })
            && path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("srt") || ext.eq_ignore_ascii_case("vtt")
            })
        {
            return Err(invalid("元数据路径与字幕文件名冲突"));
        }
    }
    Ok(())
}

impl Metadata {
    pub fn prepare(name: &str, output: Option<&OutputOptions>) -> Result<Self> {
        let supplied = Path::new(name);
        let absolute = std::path::absolute(supplied).map_err(io_error("定位", supplied))?;
        if supplied.file_name().is_none()
            || supplied.file_name() != absolute.file_name()
            || matches!(
                name.rsplit(std::path::is_separator).next(),
                Some("" | "." | "..")
            )
        {
            return Err(invalid("元数据路径须以文件名结尾"));
        }
        let parent = absolute.parent().expect("绝对路径包含文件名");
        let parent = parent.canonicalize().map_err(io_error("解析", parent))?;
        let path = parent.join(absolute.file_name().expect("已核对文件名"));
        match fs::symlink_metadata(&path) {
            Ok(_) => return Err(Error::OutputExists(path)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(io_error("检查", &path)(e)),
        }
        if let Some(output) = output {
            check(&path, output)?;
        }
        let temp = parent.join(format!(".hs-m3u8-{}.json.part", std::process::id()));
        let file = File::create_new(&temp).map_err(io_error("创建", &temp))?;
        Ok(Self { path, temp, file })
    }

    pub fn finish(self, result: Result<Value>) -> Result<Value> {
        let Self {
            path,
            temp,
            mut file,
        } = self;
        let result = result.and_then(|value| {
            writeln!(file, "{value:#}")
                .and_then(|()| file.sync_all())
                .map_err(io_error("写入", &temp))?;
            drop(file);
            fs::hard_link(&temp, &path).map_err(io_error("保存", &path))?;
            Ok(value)
        });
        match (result, fs::remove_file(&temp)) {
            (result, Ok(())) => result,
            (Ok(_), Err(cause)) => Err(io_error("清理", temp)(cause)),
            (Err(failure), Err(cause)) => Err(Error::Cleanup {
                failure: Box::new(failure),
                leftovers: vec![Leftover {
                    path: temp,
                    kind: LeftoverKind::Removable,
                    cause: cause.to_string(),
                }],
            }),
        }
    }
}
