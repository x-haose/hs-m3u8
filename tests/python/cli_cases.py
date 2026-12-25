"""真实 CLI 子进程和 Python 绑定共用样本。由 make cli_test 显式运行。"""

import asyncio
import json
import os
import select
import signal
import subprocess
import sys
import time
from pathlib import Path
from typing import TYPE_CHECKING, Any

import pytest

from conftest import Server
from test_advanced_selection import roles
from test_streaming import SAMPLES, check_tone, decode, download, frames, request, serve

if TYPE_CHECKING or sys.platform != "win32":
    import pty
    import termios

CLI = Path(__file__).resolve().parents[2] / "target/debug" / ("hs-m3u8.exe" if os.name == "nt" else "hs-m3u8")


def run(*args: str | Path, code: int = 0, cwd: Path | None = None) -> dict[str, Any]:
    proc = subprocess.run(
        [CLI, "--json", *args], cwd=cwd, stdin=subprocess.DEVNULL, capture_output=True, timeout=30, check=False
    )
    assert proc.returncode == code, (proc.stdout, proc.stderr)
    events: list[dict[str, Any]] = [json.loads(line) for line in proc.stdout.splitlines()]
    assert all(e["type"] == "progress" for e in events[:-1])
    result = events[-1]
    if code:
        assert result["type"] == "error"
        assert result["exit_code"] == code
    else:
        assert result["type"] in {"probe", "result"}
    return result


def test_hard_conditions_and_fallback(server: Server, tmp_path: Path) -> None:
    url = roles(server)
    for switch, value in [("--audio-rule", "lang=ja"), ("--video-rule", "height<=90"), ("--period", "id=absent")]:
        error = run(url, switch, value, code=2, cwd=tmp_path)
        assert error["kind"] == "selection"
        assert not error["retryable"]
        assert value in error["selection"]["candidates"][0]
    assert not list(tmp_path.iterdir())
    assert server.hits("dash/init-stream0.m4s") == 0
    picked = run("probe", url, "--video-rule", "?height<=90", "--audio-rule", "lang=zh,role!=commentary")["master"]
    assert picked["periods"] == [{"index": 0, "id": "0", "duration_us": 12000000}]
    assert picked["selected"]["audio"][0]["roles"] == ["main"]
    run(url, "--audio-rule", "role=commentary", "--template", tmp_path / "{language}.mkv")
    check_tone(tmp_path / "zho.mkv", 0, 400)


def test_dash_audio_identity(server: Server, tmp_path: Path) -> None:
    serve(server)
    source = (SAMPLES / "dash/test.mpd").read_text().replace(' codecs="avc1.64000c"', "")
    parts = source.split("<AdaptationSet ")
    for i, name in [(1, "%E4%B8%AD"), (2, "中")]:
        parts[i + 1] = (
            parts[i + 1]
            .replace(f'<Representation id="{i}"', f'<Representation id="{name}"')
            .replace("$RepresentationID$", str(i))
        )
    url = server.url("dash/mix.mpd")
    server.put("dash/mix.mpd", "<AdaptationSet ".join(parts))
    path = tmp_path / "mix.mkv"
    run(url, "--video-rule", "height<=180", "--audio-rule", "id=中", "-o", path)
    check_tone(path, 0, 800)
    assert server.hits("dash/init-stream1.m4s") == 0
    server.put("dash/mix.mpd", "<AdaptationSet ".join([parts[0], *parts[2:]]))
    assert run("probe", url, "--variant", "0", "--audio-rule", "lang=zh", code=2)["kind"] == "selection"
    audio = tmp_path / "audio.mkv"
    result = run(url, "--audio-rule", "lang=zh", "-o", audio)
    assert [s["kind"] for s in result["merged"]["streams"]] == ["audio"]
    check_tone(audio, 0, 800)


def test_declared_audio_needs_merge(server: Server, tmp_path: Path) -> None:
    serve(server)
    server.put(
        "master.m3u8",
        '#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Chinese",LANGUAGE="zh"\n'
        '#EXT-X-STREAM-INF:BANDWIDTH=500000,AUDIO="a"\nmulti.m3u8\n',
    )
    error = run(server.url("master.m3u8"), "--audio-rule", "lang=zh", "--hls", tmp_path / "out", code=2)
    assert error["kind"] == "invalid_input"
    assert server.hits("dual0.ts") == 0


def test_forced_subtitles(server: Server, tmp_path: Path) -> None:
    serve(server)
    server.put(
        "master.m3u8",
        '#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",NAME="Full",CHARACTERISTICS="forced",FORCED=NO,LANGUAGE="zh",URI="full.m3u8"\n'
        '#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",NAME="Signs",FORCED=YES,LANGUAGE="zh",URI="signs.m3u8"\n'
        '#EXT-X-STREAM-INF:BANDWIDTH=500000,SUBTITLES="s"\nlist.m3u8\n',
    )
    server.put("signs.m3u8", "#EXTM3U\n#EXT-X-TARGETDURATION:12\n#EXTINF:12,\nsigns.vtt\n#EXT-X-ENDLIST\n")
    server.put("signs.vtt", "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nSigns\n")
    path = tmp_path / "signs.mkv"
    run(server.url("master.m3u8"), "--video-rule", "duration>=12", "--subtitle-rule", "lang=zh,role=forced", "-o", path)
    assert server.hits("full.m3u8") == 0
    assert server.hits("list.m3u8") == 1
    assert b"Signs" in decode(path, "-map", "0:s:0", "-f", "srt")


def test_template_config_and_metadata(tmp_path: Path) -> None:
    source = SAMPLES / "dash/test.mpd"
    config = tmp_path / "config.json"
    config.write_text(json.dumps({"audio": "none", "concurrency": 2, "speed-limit": 1200000}))
    args = tmp_path / "args.json"
    args.write_text(json.dumps(["download", str(source), "--config", str(config), "--audio=all"]))
    pattern = tmp_path / "样本 {resolution} {language}.mkv"
    metadata = tmp_path / "info.json"
    out = run("--args-file", args, "--metadata", metadata, "--template", pattern)
    assert json.loads(metadata.read_bytes()) == out
    path = tmp_path / "样本 320x180 eng+zho.mkv"
    assert Path(out["merged"]["path"]) == path
    selection = run("probe", source, "--audio", "all")["master"]["selected"]
    assert [a["language"] for a in selection["audio"]] == ["eng", "zho"]
    assert run("probe", source, "--metadata", metadata, code=2)["kind"] == "output_exists"
    assert run("probe", source, "--metadata", str(tmp_path / "other.json") + "/.", code=2)["kind"] == "invalid_input"
    assert not (tmp_path / "other.json").exists()
    assert json.loads(metadata.read_bytes()) == out
    check_tone(path, 0, 400)
    check_tone(path, 1, 800)


def test_template_preserves_all_streams(server: Server, tmp_path: Path) -> None:
    serve(server)
    server.put(
        "master.m3u8",
        '#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="en",LANGUAGE="en",URI="multi.m3u8"\n'
        '#EXT-X-STREAM-INF:BANDWIDTH=500000,AUDIO="a"\nlist.m3u8\n',
    )
    out = run("download", server.url("master.m3u8"), "--audio", "all", "--template", tmp_path / "{language}.mkv")
    assert [s["packets"] for s in out["merged"]["streams"]] == [300, 564, 564]
    check_tone(tmp_path / "en.mkv", 1, 800)


@pytest.mark.parametrize("variable", ["language", "resolution"])
def test_template_changed(server: Server, tmp_path: Path, variable: str) -> None:
    serve(server)
    master = (
        '#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="en",LANGUAGE="en",URI="multi.m3u8"\n'
        '#EXT-X-STREAM-INF:BANDWIDTH=500000,STABLE-VARIANT-ID="v",RESOLUTION=320x180,AUDIO="a"\nlist.m3u8\n'
    )
    changed = master.replace('"en"', '"zh"') if variable == "language" else master.replace("320x180", "640x360")
    server.put("master.m3u8", changed, first=master.encode())
    err = run(server.url("master.m3u8"), "--audio", "all", "--template", tmp_path / ("{" + variable + "}.mkv"), code=2)
    assert err["kind"] == "invalid_input"
    assert not list(tmp_path.iterdir())
    assert server.hits("seg0.ts") == server.hits("dual0.ts") == 0


def test_base_url_and_unused(server: Server, tmp_path: Path) -> None:
    serve(server)
    output = tmp_path / "selected.mp4"
    local = tmp_path / "入口.m3u8"
    local.write_bytes((SAMPLES / "multi.m3u8").read_bytes())
    out = run(
        "download", local, "--base-url", server.url("list.m3u8"), "-H", "X-Test: ok", "--audio", "muxed:1", "-o", output
    )
    assert server.hits("list.m3u8") == 0
    assert ("x-test", "ok") in [(k.lower(), v) for k, v in server.headers("dual0.ts")]
    assert [(a["index"], a["language"]) for a in out["merged"]["unused"]] == [(1, "eng")]
    check_tone(output, 0, 800)


def test_resume_and_compare_python(server: Server, tmp_path: Path) -> None:
    serve(server)
    server.put(
        "master.m3u8",
        '#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="English",LANGUAGE="en"\n#EXT-X-STREAM-INF:BANDWIDTH=500000,AUDIO="a"\nlist.m3u8\n',
    )
    url = server.url("master.m3u8")
    segment = (SAMPLES / "seg2.ts").read_bytes()
    server.put("seg2.ts", segment[:53016])
    output = tmp_path / "resume.mkv"
    args = ["download", url, "--attempts", "2", "--retry-delay", "0", "-o", str(output)]
    error = run(*args, "--audio-rule", "lang=EN", code=3)
    assert error["retryable"]
    assert error["kind"] == "incomplete"
    assert error["incomplete_range"] == {"start": 5, "end": 6}
    assert (error["track"], error["sequence"]) == (0, 2)
    assert not output.exists()
    assert len(list(tmp_path.rglob("*.seg"))) == 5
    server.put("seg2.ts", segment)
    result = run(*args, "--audio-rule", "lang=en")
    assert server.hits("seg2.ts") == 3
    assert sum(server.hits(f"seg{i}.ts") for i in range(6)) == 9
    library = tmp_path / "library.mkv"
    reference = asyncio.run(download(request(url, library)))
    assert reference.merged is not None
    assert [s["packets"] for s in result["merged"]["streams"]] == [s.packets for s in reference.merged.report.streams]
    assert frames(output) == frames(library) == frames(SAMPLES / "base.mp4")


def test_retry_container(server: Server, tmp_path: Path) -> None:
    serve(server)
    server.put("mixed.m3u8", "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nmixed.ts\n#EXT-X-ENDLIST\n")
    args = ["download", server.url("mixed.m3u8"), "--audio", "all", "-o"]
    error = run(*args, tmp_path / "mixed.mp4", code=2)
    assert error["kind"] == "merge_unsupported"
    out = run(*args, tmp_path / "mixed.mkv")
    assert [s["codec"] for s in out["merged"]["streams"] if s["kind"] == "audio"] == ["aac", "mp3"]
    assert server.hits("mixed.ts") == 1


def live(server: Server) -> str:
    serve(server)
    manifest = (SAMPLES / "list.m3u8").read_text().replace("#EXT-X-PLAYLIST-TYPE:VOD\n", "")
    server.put("live.m3u8", manifest.replace("#EXT-X-ENDLIST\n", ""))
    return server.url("live.m3u8")


def test_live_gap_and_export(server: Server, tmp_path: Path) -> None:
    url = live(server)
    server.put("seg2.ts", (SAMPLES / "seg2.ts").read_bytes()[:53016])
    work = tmp_path / "saved"
    out = run(
        "record",
        url,
        "--attempts",
        "2",
        "--retry-delay",
        "0",
        "--max-duration",
        "12",
        "--work-dir",
        work,
        "--keep-work-dir",
        "-o",
        tmp_path / "live.mkv",
    )
    assert out["live"]["end"]["kind"] == "duration_reached"
    (missed,) = out["missed"]
    assert (missed["track"], missed["first"], missed["last"], missed["reason"]) == (0, 2, 2, "failed")
    hits = server.hits("live.m3u8")
    output = tmp_path / "offline.mp4"
    (tmp_path / "auxdir").mkdir()
    alias = tmp_path / "auxdir/../saved/outputs.json"
    assert run("export", work, "-o", output, "--metadata", alias, code=2)["kind"] == "invalid_input"
    assert run("export", work, "-o", output, "--metadata", tmp_path / "missing/info.json", code=1)["kind"] == "io"
    assert not output.exists()
    assert not alias.exists()
    offline = run("export", work, "-o", output)
    (old,) = offline["missed"]
    assert (old["track"], old["first"], old["last"], old["reason"]) == (0, 2, 2, "unknown")
    assert server.hits("live.m3u8") == hits
    assert sum(server.hits(f"seg{i}.ts") for i in range(6)) == 7


@pytest.mark.skipif(os.name == "nt", reason="使用 POSIX SIGINT")
@pytest.mark.parametrize("command", ["download", "record"])
def test_signal(server: Server, tmp_path: Path, command: str) -> None:
    url = live(server) if command == "record" else server.url("list.m3u8")
    if command == "download":
        serve(server)
    output = tmp_path / "saved.mkv"
    gate = server.gate("seg5.ts")
    args = [command, url, "--concurrency", "1", "-o", str(output)]
    log = tmp_path / "events"
    with (
        log.open("wb") as events,
        subprocess.Popen([CLI, "--json", *args], stdin=subprocess.DEVNULL, stdout=events) as proc,
    ):
        try:
            assert gate.arrived.wait(10)
            proc.send_signal(signal.SIGINT)
            if command == "download":
                assert gate.abandoned.wait(10)
            else:
                gate.release()
            proc.wait(10)
        finally:
            if command == "download":
                gate.release()
            if proc.poll() is None:
                proc.kill()
    messages = [json.loads(line) for line in log.read_bytes().splitlines()]
    assert messages[0]["type"] == "progress"
    if command == "download":
        assert proc.returncode == 130
        assert messages[-1]["kind"] == "cancelled"
        assert not output.exists()
        assert run(*args)["segments"] == 6
        assert sum(server.hits(f"seg{i}.ts") for i in range(6)) < 12
    else:
        assert proc.returncode == 0
        assert messages[-1]["live"]["end"]["kind"] == "stopped"
        assert messages[-1]["segments"] == 6
        assert output.is_file()


def test_live_reselect_with_renewed_url(server: Server, tmp_path: Path) -> None:
    serve(server)
    manifest = (SAMPLES / "multi.m3u8").read_text().replace("#EXT-X-PLAYLIST-TYPE:VOD\n", "")
    server.put("live.m3u8", manifest.replace("#EXT-X-ENDLIST\n", ""))
    url = server.url("live.m3u8")
    work = tmp_path / "capture"
    options = ["--work-dir", str(work), "--keep-work-dir", "--max-duration", "12"]
    run("record", url + "?t=1", *options, "--audio", "muxed:0", "-o", tmp_path / "first.mkv")
    record = (work / "job.json").read_bytes()
    error = run(
        "record", url + "?t=1", *options, "--reselect", "--audio", "muxed:2", "--hls", tmp_path / "replay", code=2
    )
    assert error["kind"] == "invalid_input"
    assert (work / "job.json").read_bytes() == record
    output = tmp_path / "second.mkv"
    run("record", url + "?t=2", *options, "--reselect", "--audio", "muxed:1", "-o", output)
    check_tone(output, 0, 800)
    run("export", work, "-o", tmp_path / "offline.mkv")
    check_tone(tmp_path / "offline.mkv", 0, 800)


def test_noninteractive(tmp_path: Path) -> None:
    assert run("probe", "x", "--speed-limit", "2", code=2)["kind"] == "invalid_input"
    assert run("download", "x", "-o", "x.mp4", "--attempts", "0", code=2)["kind"] == "invalid_input"
    config = tmp_path / "options.json"
    config.write_text('{"overwrite":"false"}')
    assert run("download", "x", "--config", config, "-o", "x.mp4", code=2)["kind"] == "invalid_input"
    for language, expected in [("zh", "退出码"), ("en", "Exit codes")]:
        help_text = subprocess.run([CLI, "--lang", language, "--help"], check=True, capture_output=True, timeout=10)
        assert expected in help_text.stdout.decode()
    result = subprocess.run(
        [CLI, "download", SAMPLES / "list.m3u8", "-o", tmp_path / "out.mp4"],
        check=True,
        capture_output=True,
        timeout=10,
        stdin=subprocess.DEVNULL,
    )
    assert json.loads(result.stdout)["type"] == "result"


def test_automatic_names_and_retry(server: Server, tmp_path: Path) -> None:
    serve(server)
    manifest = (SAMPLES / "list.m3u8").read_bytes()
    server.put("CON.m3u8", manifest)
    url = server.url("CON.m3u8?token=secret")
    server.status("seg3.ts", 503)
    args = ["--concurrency", "1", "--attempts", "1"]
    error = run(url, *args, code=3, cwd=tmp_path)
    assert "secret" not in json.dumps(error)
    (work,) = tmp_path.glob("CON-*.hsdl")
    assert "secret" not in work.name
    assert len(list(work.rglob("*.seg"))) == 3
    server.put("seg3.ts", (SAMPLES / "seg3.ts").read_bytes())
    result = run("download", url, *args, cwd=tmp_path)
    assert sum(server.hits(f"seg{i}.ts") for i in range(6)) == 8
    movie = work.with_suffix(".mp4")
    assert Path(result["merged"]["path"]) == movie
    assert not work.exists()
    assert frames(movie) == frames(SAMPLES / "base.mp4")
    original = movie.read_bytes()
    assert run(url, code=2, cwd=tmp_path)["kind"] == "output_exists"
    assert movie.read_bytes() == original
    other = run(url + "2", cwd=tmp_path)
    assert other["merged"]["path"] != str(movie)
    assert "secret" not in json.dumps(other)


def test_local_shortcuts(tmp_path: Path) -> None:
    source = tmp_path / "中文 *?.mpd" if os.name != "nt" else tmp_path / "中文 名称.mpd"
    source.write_bytes((SAMPLES / "dash/test.mpd").read_bytes())
    for segment in (SAMPLES / "dash").glob("*.m4s"):
        (tmp_path / segment.name).write_bytes(segment.read_bytes())
    result = run(source, "--audio", "zh,en", "--speed-limit", "1.5MiB/s", cwd=tmp_path)
    movie = Path(result["merged"]["path"])
    assert movie.parent == tmp_path
    assert movie.name.startswith("中文")
    assert not set("*? ") & set(movie.name)
    check_tone(movie, 0, 800)
    assert run(source.as_uri(), code=2, cwd=tmp_path)["kind"] == "output_exists"
    assert "--speed-limit" in run("download", source, "--speeed-limit", "1M", code=2)["message"]
    assert "download" in run("donwload", source, code=2)["message"]
    assert run("probe", source, "--subtitles", "none", "--audio", "zh")["master"]["selected"]["audio"][0]["index"] == 1


if sys.platform != "win32":

    def _terminal(args: list[str | Path], action: str, output: Path) -> tuple[int, str]:
        master_fd, slave = pty.openpty()
        try:
            termios.tcsetwinsize(slave, (24, 32))
            before = termios.tcgetattr(slave)
            log = bytearray()
            with subprocess.Popen(
                [CLI, *args, "-o", output],
                stdin=slave,
                stdout=slave,
                stderr=slave,
                env={**os.environ, "TERM": "xterm", "NO_COLOR": "1"},
            ) as proc:
                try:
                    deadline = time.monotonic() + 10
                    sent = False
                    while time.monotonic() < deadline:
                        if select.select([master_fd], [], [], 0.1)[0]:
                            log.extend(os.read(master_fd, 65536))
                        elif proc.poll() is not None:
                            break
                        if not sent and "q 取消".encode() in log:
                            sent = True
                            if action == "interrupt":
                                proc.send_signal(signal.SIGINT)
                            else:
                                keys = {"choose": b"5\n0\n1,0\n", "quit": b"q\n", "changed": b"0\n\n", "low": b"0\n\n"}[
                                    action
                                ]
                                assert os.write(master_fd, keys) == len(keys)
                    assert proc.poll() is not None, log.decode()
                    assert termios.tcgetattr(slave) == before
                finally:
                    if proc.poll() is None:
                        proc.kill()
        finally:
            os.close(master_fd)
            os.close(slave)
        return proc.returncode, log.decode()

    def test_pick_without_loading_default(server: Server, tmp_path: Path) -> None:
        serve(server)
        server.put(
            "master.m3u8",
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlist.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2\nmissing.m3u8\n",
        )
        output = tmp_path / "low.mkv"
        code, log = _terminal([server.url("master.m3u8"), "--interactive"], "low", output)
        assert code == 0, log
        assert server.hits("missing.m3u8") == 0
        assert frames(output) == frames(SAMPLES / "base.mp4")

    @pytest.mark.parametrize("action", ["choose", "interrupt", "quit", "changed", "gap"])
    def test_terminal(server: Server, tmp_path: Path, action: str) -> None:
        serve(server)
        output = tmp_path / "画面.mkv"
        playlist = (SAMPLES / "list.m3u8").read_text()
        args: list[str | Path] = [SAMPLES / "dash/test.mpd", "--interactive"]
        if action == "changed":
            master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=500000\nlist.m3u8\n"
            server.put("master.m3u8", playlist, first=master.encode())
            args = [server.url("master.m3u8"), "--interactive"]
        if action == "gap":
            server.put("gap.m3u8", playlist.replace("seg2.ts", "#EXT-X-GAP\nseg2.ts"))
            args = [server.url("gap.m3u8"), "--speed-limit", "400K"]
        code, text = _terminal(args, action, output)
        assert "\x1b" not in text
        if action in {"quit", "interrupt"}:
            assert code == 130, text
            assert not output.exists()
        elif action == "changed":
            assert code == 2, text
            assert not output.exists()
        elif action == "gap":
            assert code == 0, text
            assert "缺口  会话 0 轨道 0 序号 2–2" in text
            assert "KiB/s" in text
            assert "\r下载" in text
        else:
            assert code == 0, text
            assert "变体编号无效" in text
            assert "画面.mkv" in text
            assert "zho" in text
            check_tone(output, 0, 800)
            check_tone(output, 1, 400)


def test_pipe_never_prompts(tmp_path: Path) -> None:
    source = SAMPLES / "dash/test.mpd"
    assert run(source, "--interactive", code=2)["kind"] == "invalid_input"
    rejected = subprocess.run(
        [CLI, source, "--interactive"], input=b"0\n1\n", capture_output=True, timeout=5, check=False, cwd=tmp_path
    )
    assert rejected.returncode == 2
    assert not rejected.stdout
    assert json.loads(rejected.stderr)["kind"] == "invalid_input"
    result = subprocess.run([CLI, source], input=b"q\n", capture_output=True, timeout=5, check=True, cwd=tmp_path)
    assert json.loads(result.stdout)["type"] == "result"
    assert not set(b"\r\x1b").intersection(result.stderr)


def _serve_subtitled_master(server: Server) -> str:
    serve(server)
    server.put(
        "zh.m3u8",
        "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nzh0.vtt\n#EXTINF:4,\nzh1.vtt\n#EXTINF:4,\nzh2.vtt\n#EXT-X-ENDLIST\n",
    )
    server.put("zh0.vtt", "WEBVTT\n\n00:00:00.500 --> 00:00:02.000\n早\n\n00:00:02.500 --> 00:00:04.500\n跨起点\n")
    server.put("zh1.vtt", "WEBVTT\n\n00:00:04.600 --> 00:00:06.200\n区间内\n\n00:00:06.500 --> 00:00:08.500\n跨终点\n")
    server.put("zh2.vtt", "WEBVTT\n\n00:00:09.000 --> 00:00:10.500\n晚\n")
    server.put(
        "master.m3u8",
        "#EXTM3U\n"
        '#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",NAME="简体",LANGUAGE="zh-Hans",DEFAULT=YES,URI="zh.m3u8"\n'
        '#EXT-X-STREAM-INF:BANDWIDTH=500000,SUBTITLES="s"\nlist.m3u8\n',
    )
    return server.url("master.m3u8")


def test_subtitles_only_and_supplement_cli(server: Server, tmp_path: Path) -> None:
    url = _serve_subtitled_master(server)

    # 1. 仅下字幕（-o *.srt 自动触发且带 --clip）：视频播放列表与分片严格 0 请求
    srt_out = tmp_path / "only.srt"
    sub_res = run("download", url, "--subtitles", "all", "--clip", "3:7", "-o", srt_out)
    assert sub_res["merged"] is None
    assert server.hits("list.m3u8") == 0
    assert server.hits("seg0.ts") == 0
    srt_text = srt_out.read_text(encoding="utf-8")
    assert "跨起点" in srt_text
    assert "区间内" in srt_text
    assert "早" not in srt_text

    # 2. 先下视频成品（3.5s..7s 非关键帧起点），再 --base + --base-sha256 零视频流量补字幕
    base_mkv = tmp_path / "clip.mkv"
    base_res = run("download", url, "--subtitles", "none", "--clip", "3.5:7", "-o", base_mkv)
    clip_report = base_res["merged"]["clip"]
    assert clip_report is not None
    base_frames = frames(base_mkv)
    base_sha = subprocess.run(
        [sys.executable, "-c", "import hs_m3u8, sys; print(hs_m3u8.file_sha256(sys.argv[1]).hex())", str(base_mkv)],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    before_list_hits = server.hits("list.m3u8")
    before_seg_hits = sum(server.hits(f"seg{i}.ts") for i in range(6))

    # 2a. 篡改摘要时退出码 2 且 kind == base_file_mismatch
    mismatch = run(
        "download",
        url,
        "--base",
        base_mkv,
        "--base-sha256",
        "00" * 32,
        "--subtitles",
        "all",
        "-o",
        tmp_path / "should_not_exist.mkv",
        code=2,
    )
    assert mismatch["kind"] == "base_file_mismatch"
    assert not (tmp_path / "should_not_exist.mkv").exists()

    # 2b. 正确摘要原地补轨 + 外部 SRT 字幕：视频请求增量为 0，画面逐帧一致
    ext_srt = tmp_path / "ext.srt"
    ext_srt.write_text("1\n00:00:04,000 --> 00:00:06,000\nExtLine\n", encoding="utf-8")
    sup_res = run(
        "download",
        url,
        "--base",
        base_mkv,
        "--base-sha256",
        base_sha,
        "--clip",
        f"{clip_report['start']}:{clip_report['end']}",
        "--subtitles",
        "all",
        "--external-subtitle",
        f"{ext_srt},lang=en",
        "--overwrite",
        "-o",
        base_mkv,
    )
    assert [s["kind"] for s in sup_res["merged"]["streams"]] == ["video", "audio", "subtitle", "subtitle"]
    assert server.hits("list.m3u8") == before_list_hits
    assert sum(server.hits(f"seg{i}.ts") for i in range(6)) == before_seg_hits
    assert frames(base_mkv) == base_frames
    assert b"ExtLine" in decode(base_mkv, "-map", "0:s:1", "-f", "srt")


def test_append_and_local_supplement_cli_guards(server: Server, tmp_path: Path) -> None:
    url = _serve_subtitled_master(server)

    # 1. 任务目录 --append 增量补轨：复用视频分片，0 新增视频请求
    work = tmp_path / "app.hsdl"
    first_mkv = tmp_path / "a1.mkv"
    run("download", url, "--subtitles", "none", "--work-dir", work, "--keep-work-dir", "-o", first_mkv)
    seg_hits_after_first = sum(server.hits(f"seg{i}.ts") for i in range(6))
    app_res = run("download", url, "--subtitles", "all", "--work-dir", work, "--append", "-o", tmp_path / "a2.mkv")
    assert [s["kind"] for s in app_res["merged"]["streams"]] == ["video", "audio", "subtitle"]
    assert sum(server.hits(f"seg{i}.ts") for i in range(6)) == seg_hits_after_first

    # 2. 省略子命令的纯本地补轨 + 含逗号路径转义 + --base/--template 互斥校验
    comma_srt = tmp_path / "Movie, Part 1.srt"
    comma_srt.write_text("1\n00:00:00,200 --> 00:00:01,500\nCommaPath\n", encoding="utf-8")
    escaped = str(comma_srt).replace(",", r"\,")
    local_out = tmp_path / "local_comma.mkv"
    run("--base", first_mkv, "--external-subtitle", f"{escaped},lang=en", "-o", local_out)
    assert b"CommaPath" in decode(local_out, "-map", "0:s:0", "-f", "srt")
    assert (
        run("--base", first_mkv, "--template", tmp_path / "{language}.mkv", "--overwrite", url, code=2)["kind"]
        == "invalid_input"
    )
