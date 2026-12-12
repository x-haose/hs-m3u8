mod args;
mod report;
mod request;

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
    incomplete: Option<hs_m3u8_core::Clip>,
    completed: Option<Value>,
}

impl Run {
    async fn wait(&mut self, job: Job, record: bool) -> Result<Value> {
        let control = job.control();
        let updates = control.progress();
        let wait = job.wait();
        tokio::pin!(wait);
        let mut stopping = false;
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let signal = tokio::signal::ctrl_c();
        tokio::pin!(signal);
        let result = loop {
            let step = tokio::select! {
                biased;
                received = &mut signal => {
                    signal.set(tokio::signal::ctrl_c());
                    received.map_err(io_error("监听", "Ctrl+C")).map(|()| {
                        if record && !stopping && updates.borrow().stage == Stage::Recording {
                            stopping = true;
                            control.stop();
                        } else {
                            control.cancel();
                        }
                    })
                },
                result = &mut wait => break result,
                _ = interval.tick() => {
                    let snapshot = updates.borrow().clone();
                    progress(self.json, &snapshot)
                },
            };
            if let Err(error) = step {
                control.cancel();
                match wait.await {
                    Ok(output) => self.completed = Some(report::output(&output)),
                    Err(Error::Cancelled) => (),
                    Err(failure) => return Err(failure),
                }
                return Err(error);
            }
        };
        self.incomplete = control.incomplete_range();
        let output = result?;
        Ok(report::output(&output))
    }

    async fn execute(&mut self) -> Result<()> {
        let args = args::parse(&mut self.json)?;
        if args.has("help") {
            return stdout(args.help());
        }
        if args.has("version") {
            return stdout(concat!("hs-m3u8 ", env!("CARGO_PKG_VERSION")));
        }
        let engine = Engine::new(Engine::DEFAULT_MAX_REQUESTS);
        if let Some(path) = args.get("metadata")
            && Path::new(path)
                .try_exists()
                .map_err(io_error("检查", path))?
        {
            return Err(Error::OutputExists(path.into()));
        }
        let task = tokio::select! {
            biased;
            signal = tokio::signal::ctrl_c() => {
                signal.map_err(io_error("监听", "Ctrl+C"))?;
                return Err(Error::Cancelled);
            }
            prepared = args.prepare(&engine) => prepared?,
        };
        let value = match task {
            request::Task::Probe(probe) => report::probe(&probe),
            request::Task::Job(job) => self.wait(job, args.command == "record").await?,
        };
        self.completed = Some(value.clone());
        if let Some(path) = args.get("metadata") {
            let mut file = std::fs::File::create_new(path).map_err(io_error("创建", path))?;
            writeln!(file, "{value:#}")
                .and_then(|()| file.sync_all())
                .map_err(io_error("写入", path))?;
        }
        if self.json {
            stdout(value)
        } else {
            stdout(format_args!("{value:#}"))
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let mut run = Run::default();
    if let Err(error) = run.execute().await {
        let (code, mut event) = report::failure(&error, run.incomplete);
        if let Some(value) = run.completed {
            event["completed"] = value;
        }
        let emitted = if run.json {
            stdout(&event)
        } else {
            stderr(format_args!("{event:#}"))
        };
        if let Err(failure) = emitted {
            eprintln!("{error}\n{failure}");
            return ExitCode::FAILURE;
        }
        return ExitCode::from(code);
    }
    ExitCode::SUCCESS
}
