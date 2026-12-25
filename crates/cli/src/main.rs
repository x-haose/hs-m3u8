mod args;
mod metadata;
mod report;
mod request;
mod terminal;
mod tracks;

use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use hs_m3u8_core::{Engine, Error, Job, Stage};
use serde_json::Value;

type Result<T> = std::result::Result<T, Error>;

fn invalid(why: impl Into<String>) -> Error {
    Error::InvalidInput(why.into())
}

fn io_error(action: &'static str, path: impl AsRef<Path>) -> impl FnOnce(io::Error) -> Error {
    move |cause| Error::Io {
        action,
        path: path.as_ref().into(),
        cause,
    }
}

fn stdout(line: impl std::fmt::Display) -> Result<()> {
    writeln!(io::stdout().lock(), "{line}").map_err(io_error("写入", "stdout"))
}

fn stderr(line: impl std::fmt::Display) -> Result<()> {
    writeln!(io::stderr().lock(), "{line}").map_err(io_error("写入", "stderr"))
}

fn progress(json: bool, p: &hs_m3u8_core::Progress) -> Result<()> {
    if json {
        stdout(report::progress(p))
    } else {
        stderr(format_args!(
            "{:?}  {}/{}  {} B  {:.2} s",
            p.stage,
            p.segments.done,
            p.segments.total,
            p.bytes,
            p.duration.as_secs_f64()
        ))
    }
}

#[derive(Default)]
struct Run {
    json: bool,
    tty: bool,
    summary: Option<String>,
    work: Option<std::path::PathBuf>,
    snapshot: Option<hs_m3u8_core::Progress>,
    incomplete: Option<hs_m3u8_core::Clip>,
    completed: Option<Value>,
}

// 管道写满时，信号处理仍可独立停止或取消任务。
async fn supervise(job: Job, record: bool) -> Result<hs_m3u8_core::Output> {
    let control = job.control();
    let wait = job.wait();
    tokio::pin!(wait);
    let mut stopping = false;
    loop {
        tokio::select! {
            biased;
            received = tokio::signal::ctrl_c() => {
                if let Err(cause) = received {
                    control.cancel();
                    return match wait.await {
                        Err(failure) if !matches!(failure, Error::Cancelled) => Err(failure),
                        _ => Err(io_error("监听", "Ctrl+C")(cause)),
                    };
                }
                if record && !stopping && control.progress().borrow().stage == Stage::Recording {
                    stopping = true;
                    control.stop();
                } else {
                    control.cancel();
                }
            }
            result = &mut wait => return result,
        }
    }
}

impl Run {
    async fn wait(&mut self, job: Job, record: bool, export: bool) -> Result<Value> {
        let control = job.control();
        let updates = control.progress();
        let mut wait = tokio::spawn(supervise(job, record));
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut display = terminal::Display::default();
        let mut write_error = None;
        let result = loop {
            tokio::select! {
                biased;
                result = &mut wait => break result,
                _ = interval.tick() => {
                    let snapshot = updates.borrow().clone();
                    let update=if self.tty {display.show(&control,&snapshot,record,export)}else{progress(self.json,&snapshot)};
                    if let Err(error) = update {
                        write_error = Some(error);
                        control.cancel();
                        break wait.await;
                    }
                }
            }
        }
        .expect("任务控制线程不应异常终止");
        self.incomplete = control.incomplete_range();
        if self.tty {
            let snapshot = updates.borrow().clone();
            if write_error.is_none() {
                write_error = display
                    .show(&control, &snapshot, record, export)
                    .and_then(|()| display.finish())
                    .err();
            }
            self.snapshot = Some(snapshot);
        }
        match (result, write_error) {
            (Ok(out), err) => {
                let value = report::output(&out);
                self.completed = Some(value.clone());
                if self.tty {
                    self.summary = Some(terminal::summary(&out)?);
                }
                match err {
                    None => Ok(value),
                    Some(e) => Err(e),
                }
            }
            (Err(Error::Cancelled), Some(e)) => Err(e),
            (Err(failure), _) => Err(failure),
        }
    }

    async fn run_task(
        &mut self,
        engine: &Engine,
        task: request::Task,
        record: bool,
    ) -> Result<Value> {
        let export = matches!(task, request::Task::Export(_));
        let job = match task {
            request::Task::Probe(probe) => {
                if self.tty {
                    self.summary = Some(tracks::probe(&probe));
                }
                let value = report::probe(&probe);
                self.completed = Some(value.clone());
                return Ok(value);
            }
            request::Task::Export(output) => engine.merge_recorded(*output)?,
            request::Task::Download(req, base) if req.source.url.scheme() == "file" => {
                engine.start_local(*req, base)?
            }
            request::Task::Download(req, _) => engine.start(*req)?,
            request::Task::Supplement(req, base)
                if req
                    .source
                    .as_ref()
                    .is_some_and(|s| s.url.scheme() == "file") =>
            {
                engine.supplement_file_local(*req, base)?
            }
            request::Task::Supplement(req, _) => engine.supplement_file(*req)?,
        };
        self.wait(job, record, export).await
    }

    async fn execute(&mut self) -> Result<()> {
        let args = args::parse(&mut self.json)?;
        if args.has("help") {
            return stdout(args.help());
        }
        if args.has("version") {
            return stdout(concat!("hs-m3u8 ", env!("CARGO_PKG_VERSION")));
        }
        if args.command == "completions" {
            return stdout(args.completions());
        }
        self.tty &= !self.json;
        if args.has("interactive") && !self.tty {
            return Err(invalid(
                "--interactive 需要标准输入、输出和错误均连接终端。脚本请使用 --audio、--variant 和 --subtitles。",
            ));
        }
        let mut engine = Engine::new(Engine::DEFAULT_MAX_REQUESTS);
        if self.tty {
            engine = engine.with_track_info();
        }
        let task = tokio::select! {
            biased;
            signal = tokio::signal::ctrl_c() => {
                signal.map_err(io_error("监听", "Ctrl+C"))?;
                return Err(Error::Cancelled);
            }
            prepared = args.prepare(&engine) => prepared?,
        };
        let output = match &task {
            request::Task::Probe(_) => None,
            request::Task::Export(out) => Some(out.as_ref()),
            request::Task::Download(req, _) => Some(&req.output),
            request::Task::Supplement(req, _) => Some(&req.output),
        };
        if self.tty {
            self.work = output
                .map(hs_m3u8_core::OutputOptions::resolved_work_dir)
                .transpose()?;
        }
        let metadata = args
            .get("metadata")
            .map(|p| metadata::Metadata::prepare(p, output))
            .transpose()?;
        let result = self.run_task(&engine, task, args.command == "record").await;
        let value = match metadata {
            Some(file) => file.finish(result)?,
            None => result?,
        };
        if let Some(text) = &self.summary {
            stdout(text)
        } else if self.json {
            stdout(value)
        } else {
            stdout(format_args!("{value:#}"))
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let mut run = Run {
        tty: terminal::enabled(),
        ..Run::default()
    };
    if let Err(error) = run.execute().await {
        let (code, mut event) = report::failure(&error, run.incomplete);
        if let Some(value) = run.completed {
            event["completed"] = value;
        }
        let emitted = if run.json {
            stdout(&event)
        } else if run.tty {
            stderr(terminal::failure(
                &error,
                &event,
                run.incomplete,
                run.work.as_deref(),
                run.snapshot.as_ref(),
                run.summary.as_deref(),
            ))
        } else {
            stderr(format_args!("{event:#}"))
        };
        if let Err(failure) = emitted
            && (!run.json || stderr(format_args!("{error}\n{failure}")).is_err())
        {
            return ExitCode::FAILURE;
        }
        return ExitCode::from(code);
    }
    ExitCode::SUCCESS
}
