//! 显式指定的入口文件与本地引用。HTTP 入口没有文件读取权限。

use std::io::SeekFrom;
use std::path::PathBuf;

use hs_m3u8_hls::ByteRange;
use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncSeekExt, Take};

use crate::error::io_error;
use crate::{CancellationToken, Error, Purpose, Source, Url};

pub(crate) struct Manifest {
    entry: PathBuf,
    base: Url,
}

fn path(url: &Url) -> Result<PathBuf, Error> {
    if url.scheme() == "file"
        && url.host().is_none()
        && let Ok(path) = url.to_file_path()
        && path.is_absolute()
        && path.file_name().is_some()
    {
        return Ok(path);
    }
    Err(Error::InvalidInput("需要本地文件的绝对 file URL".into()))
}

impl Manifest {
    pub(crate) fn new(source: &mut Source, base: Option<Url>) -> Result<Self, Error> {
        let entry = path(&source.url)?;
        if let Some(base) = base {
            Source::check_url(&base)?;
            source.url = base;
        }
        Ok(Self {
            entry,
            base: source.url.clone(),
        })
    }

    pub(crate) async fn open<'a>(
        &self,
        purpose: Purpose,
        url: &Url,
        range: Option<ByteRange>,
        transfer: Option<&'a crate::http::Transfer>,
    ) -> Result<Option<Reader<'a>>, Error> {
        let requested = if purpose == Purpose::Playlist && *url == self.base {
            self.entry.clone()
        } else if url.scheme() == "file" && self.base.scheme() == "file" {
            path(url)?
        } else {
            return Ok(None);
        };
        let parent = self.entry.parent().expect("入口为带文件名的绝对路径");
        let root = fs::canonicalize(parent)
            .await
            .map_err(io_error("解析", parent))?;
        let path = fs::canonicalize(&requested)
            .await
            .map_err(io_error("解析", &requested))?;
        if !path.starts_with(&root)
            || !fs::metadata(&path)
                .await
                .map_err(io_error("检查", &path))?
                .is_file()
        {
            return Err(Error::InvalidInput(format!(
                "只允许读取清单目录内的普通文件：{}",
                requested.display()
            )));
        }
        let mut file = File::open(&path).await.map_err(io_error("打开", &path))?;
        if let Some(r) = range {
            file.seek(SeekFrom::Start(r.offset))
                .await
                .map_err(io_error("定位", &path))?;
        }
        Ok(Some(Reader {
            transfer,
            path,
            file: file.take(range.map_or(u64::MAX, |r| r.length)),
        }))
    }
}

pub(crate) struct Reader<'a> {
    transfer: Option<&'a crate::http::Transfer>,
    path: PathBuf,
    file: Take<File>,
}

impl Reader<'_> {
    pub(crate) async fn read_into(
        &mut self,
        out: &mut Vec<u8>,
        cancel: &CancellationToken,
    ) -> Result<usize, Error> {
        if let Some(transfer) = self.transfer {
            tokio::select! {
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                _ = transfer.ready() => {}
            }
        }
        let mut block = vec![0; 64 * 1024];
        let n = tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            n = self.file.read(&mut block) => n.map_err(io_error("读取", &self.path))?,
        };
        if let Some(transfer) = self.transfer {
            transfer.charge(n);
        }
        out.extend_from_slice(&block[..n]);
        Ok(n)
    }
}
