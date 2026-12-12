"""12 秒自制原片的本地对照。下载与封装用安装的库，逐帧校验另用系统 FFmpeg 解码。"""

import asyncio
import itertools
import shutil
import subprocess
from datetime import timedelta
from pathlib import Path

import pytest

import hs_m3u8 as h
from conftest import MEDIA, Server

SAMPLES = MEDIA / "benchmark"


def serve(server: Server) -> None:
    for path in SAMPLES.rglob("*"):
        if path.is_file():
            server.put(path.relative_to(SAMPLES).as_posix(), path.read_bytes())


def request(url: str, output: Path, *, clip: h.Clip | None = None, audio: h.AudioChoice | None = None) -> h.JobRequest:
    retry = h.RetryPolicy(attempts=2, base_delay=timedelta())
    preference = h.Preference(audio=h.AudioChoice.All() if audio is None else audio)
    source = h.Source(url, preference=preference, http=h.HttpOptions(retry=retry))
    container = h.Container.Mp4() if output.suffix == ".mp4" else h.Container.Matroska()
    target = h.Target.File(path=output, container=container)
    return h.JobRequest(source, h.OutputOptions(target), clip=clip, concurrency=6)


async def download(req: h.JobRequest) -> h.Output:
    return await asyncio.wait_for(h.Engine().start(req).wait(), timeout=30)


def decode(path: Path, *options: str) -> bytes:
    ffmpeg = shutil.which("ffmpeg")
    if ffmpeg is None:
        pytest.skip("逐帧与音频频率对照需要 FFmpeg")
    command = [ffmpeg, "-nostdin", "-v", "error", "-xerror", "-i", str(path), *options, "-"]
    return subprocess.run(command, check=True, capture_output=True, timeout=20).stdout


def frames(path: Path) -> list[bytes]:
    data = decode(path, "-map", "0:v:0", "-fps_mode", "passthrough", "-f", "framemd5")
    return [line.rsplit(b",", 1)[1] for line in data.splitlines() if not line.startswith(b"#")]


def frequency(path: Path, index: int) -> float:
    # 取中间一秒的单声道 PCM，每个周期两次过零。
    pcm = decode(path, "-ss", "1", "-t", "1", "-map", f"0:a:{index}", "-ac", "1", "-f", "s16le")
    signs = [byte >= 128 for byte in pcm[1::2]]
    return sum(a != b for a, b in itertools.pairwise(signs)) / 2


@pytest.mark.parametrize("sample", ["normal", "dash", "dual", "clip", "short", "aligned", "html"])
def test_streaming(server: Server, tmp_path: Path, sample: str) -> None:
    serve(server)
    manifest = {"dash": "dash/test.mpd", "dual": "multi.m3u8"}.get(sample, "list.m3u8")
    clip = h.Clip(start=timedelta(seconds=3), end=timedelta(seconds=7)) if sample == "clip" else None
    segment = (SAMPLES / "seg2.ts").read_bytes()
    assert len(segment) == 106032
    first = {"aligned": segment[:53016], "short": segment[:53029], "html": b"<html>login expired</html>"}
    server.put("seg2.ts", segment, first=first.get(sample))
    output = tmp_path / "result.mkv"
    req = request(server.url(manifest), output, clip=clip)
    if sample == "html":
        with pytest.raises(h.IntegrityError) as error:
            asyncio.run(download(req))
        location = error.value.segment
        assert location is not None
        assert (location.track, location.sequence) == (0, 2)
        assert not output.exists()
        return
    result = asyncio.run(download(req))
    assert result.merged is not None
    assert not result.missed
    report = result.merged.report
    assert [s.packets for s in report.streams] == (
        [100, 188] if clip else [300, 564] + [564] * (sample in {"dash", "dual"})
    )
    assert not report.unused
    if sample not in {"dual", "dash"}:
        expected = [0, 1, 1, 1, 0, 0] if clip else [1, 1, 1, 1, 1, 1]
        if sample in first:
            expected[2] += 1
        assert [server.hits(f"seg{i}.ts") for i in range(6)] == expected
    reference = frames(SAMPLES / "base.mp4")
    assert len(reference) == len(set(reference)) == 300
    assert frames(output) == (reference[75:175] if clip else reference)
    assert abs(frequency(output, 0) - 400) < 3
    if sample in {"dual", "dash"}:
        assert abs(frequency(output, 1) - 800) < 3


def audio_tracks(path: Path) -> list[str]:
    ffprobe = shutil.which("ffprobe")
    if ffprobe is None:
        pytest.skip("核对音频编码、默认轨与语言需要 ffprobe")
    fields = "stream=codec_name:stream_tags=language:stream_disposition=default"
    args = [ffprobe, "-v", "error", "-select_streams", "a", "-show_entries", fields, "-of", "csv=p=0", str(path)]
    return subprocess.run(args, check=True, capture_output=True, text=True, timeout=20).stdout.splitlines()


def check_tone(path: Path, index: int, hz: int) -> None:
    # 完整解码，分别核对开头、中间和末尾一秒，避开编码器填充。
    pcm = decode(path, "-map", f"0:a:{index}", "-ac", "1", "-f", "s16le")
    assert len(pcm) >= 12 * 48000 * 2
    for second in (1, 6, 10):
        start = second * 48000 * 2
        signs = [byte >= 128 for byte in pcm[start + 1 : start + 96000 : 2]]
        assert abs(sum(a != b for a, b in itertools.pairwise(signs)) / 2 - hz) < 3


@pytest.mark.parametrize("suffix", ["mp4", "mkv"])
@pytest.mark.parametrize("manifest", ["multi.m3u8", "dash/test.mpd"])
@pytest.mark.parametrize("choice", ["default", "second", "all"])
def test_audio_selection(server: Server, tmp_path: Path, suffix: str, manifest: str, choice: str) -> None:
    serve(server)
    output = tmp_path / f"selected.{suffix}"
    muxed = manifest == "multi.m3u8"
    second = h.AudioChoice.Muxed(1) if muxed else h.AudioChoice.Index(1)
    audio = {"default": h.AudioChoice.Default(), "second": second, "all": h.AudioChoice.All()}[choice]
    result = asyncio.run(download(request(server.url(manifest), output, audio=audio)))
    assert result.merged is not None
    report = result.merged.report
    tones = {"default": [400], "second": [800], "all": [400, 800]}[choice]
    assert [s.packets for s in report.streams] == [300, *([564] * len(tones))]
    unused = {"default": [(2, "zho")], "second": [(1, "eng")], "all": []}
    assert [(s.index, s.language) for s in report.unused] == (unused[choice] if muxed else [])
    if muxed:
        assert all(server.hits(f"dual{i}.ts") == 1 for i in range(6))
    assert frames(output) == frames(SAMPLES / "base.mp4")
    languages = {400: "eng", 800: "zho" if suffix == "mp4" else "chi"}
    assert audio_tracks(output) == [f"aac,{int(i == 0)},{languages[hz]}" for i, hz in enumerate(tones)]
    for i, hz in enumerate(tones):
        check_tone(output, i, hz)


@pytest.mark.parametrize("suffix", ["mp4", "mkv"])
@pytest.mark.parametrize("layout", ["separate", "embedded", "reverse"])
def test_declared_default_is_second(server: Server, tmp_path: Path, suffix: str, layout: str) -> None:
    serve(server)
    for track in (1, 2):
        playlist = f'#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI="dash/init-stream{track}.m4s"\n'
        for i in range(1, 7):
            playlist += f"#EXTINF:2,\ndash/chunk-stream{track}-{i:05}.m4s\n"
        server.put(f"a{track}.m3u8", playlist + "#EXT-X-ENDLIST\n")
    en = '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="English",LANGUAGE="en"'
    zh = '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="中文",LANGUAGE="zh",DEFAULT=YES'
    if layout == "separate":
        en += ',URI="a1.m3u8"'
        zh += ',URI="a2.m3u8"'
    declarations = [zh, en] if layout == "reverse" else [en, zh]
    master = ["#EXTM3U", *declarations, '#EXT-X-STREAM-INF:BANDWIDTH=500000,AUDIO="a"', "multi.m3u8"]
    server.put("master.m3u8", "\n".join(master) + "\n")
    url = server.url("master.m3u8")
    chinese = "zho" if suffix == "mp4" else "chi"
    output = tmp_path / f"all.{suffix}"
    result = asyncio.run(download(request(url, output)))
    assert result.merged is not None
    assert not result.merged.report.unused
    assert audio_tracks(output) == ["aac,0,eng", f"aac,1,{chinese}"]
    check_tone(output, 0, 400)
    check_tone(output, 1, 800)
    choices = [h.AudioChoice.Default(), h.AudioChoice.Index(declarations.index(zh)), h.AudioChoice.Language("zh")]
    for i, audio in enumerate(choices):
        single = tmp_path / f"single{i}.{suffix}"
        result = asyncio.run(download(request(url, single, audio=audio)))
        assert result.merged is not None
        unused = [(s.index, s.language) for s in result.merged.report.unused]
        assert unused == ([] if layout == "separate" else [(1, "eng")])
        assert audio_tracks(single) == [f"aac,1,{chinese}"]
        check_tone(single, 0, 800)


def test_commentary_without_stream_language(server: Server, tmp_path: Path) -> None:
    ffmpeg = shutil.which("ffmpeg")
    if ffmpeg is None:
        pytest.skip("生成部分标注语言的 TS 需要 FFmpeg")
    args = [ffmpeg, "-v", "error", "-i", str(SAMPLES / "dual0.ts"), "-map", "0", "-c", "copy"]
    args.extend(["-metadata:s:a:1", "language=und", "-f", "mpegts", "-"])
    server.put("commentary.ts", subprocess.run(args, capture_output=True, check=True, timeout=20).stdout)
    server.put("av.m3u8", "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\ncommentary.ts\n#EXT-X-ENDLIST\n")
    server.put(
        "master.m3u8",
        '#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Original",LANGUAGE="en"\n'
        '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Commentary",LANGUAGE="en",DEFAULT=YES\n'
        '#EXT-X-STREAM-INF:BANDWIDTH=500000,AUDIO="a"\nav.m3u8\n',
    )
    for i, audio in enumerate([h.AudioChoice.Default(), h.AudioChoice.Index(1), h.AudioChoice.All()]):
        output = tmp_path / f"commentary{i}.mp4"
        asyncio.run(download(request(server.url("master.m3u8"), output, audio=audio)))
        assert audio_tracks(output) == (["aac,0,eng"] if i == 2 else []) + ["aac,1,eng"]
        assert abs(frequency(output, int(i == 2)) - 800) < 3


def test_muxed_in_master(server: Server, tmp_path: Path) -> None:
    serve(server)
    server.put(
        "master.m3u8",
        '#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="English",URI="other.m3u8"\n'
        '#EXT-X-STREAM-INF:BANDWIDTH=500000,AUDIO="a"\nmulti.m3u8\n',
    )
    url = server.url("master.m3u8")
    output = tmp_path / "selected.mp4"
    with pytest.raises(h.SelectError) as failure:
        asyncio.run(download(request(url, output, audio=h.AudioChoice.Muxed(2))))
    assert failure.value.reason == h.SelectFailure.AudioIndexOutOfRange(index=2, count=2)
    assert not output.exists()
    other = tmp_path / "second.mp4"
    asyncio.run(download(request(url, other, audio=h.AudioChoice.Muxed(1))))
    assert not server.hits("other.m3u8")
    assert audio_tracks(other) == ["aac,1,zho"]
    check_tone(other, 0, 800)


def test_audio_off(server: Server, tmp_path: Path) -> None:
    serve(server)
    output = tmp_path / "silent.mkv"
    result = asyncio.run(download(request(server.url("multi.m3u8"), output, audio=h.AudioChoice.Off())))
    assert result.merged is not None
    assert not result.merged.report.unused
    assert not audio_tracks(output)
    assert frames(output) == frames(SAMPLES / "base.mp4")


def test_muxed_audio_only_clip(server: Server, tmp_path: Path) -> None:
    serve(server)
    output = tmp_path / "clip.mkv"
    clip = h.Clip(start=timedelta(seconds=3), end=timedelta(seconds=7))
    req = request(server.url("multi.m3u8"), output)
    result = asyncio.run(download(h.JobRequest(req.source, req.output, clip=clip, audio_only=True)))
    assert result.merged is not None
    # 从第二片开头计时，取 [1, 5) 秒。AAC 每帧 1024 个采样点，首帧为 46，最后一帧为 234。
    assert [s.packets for s in result.merged.report.streams] == [189, 189]
    assert audio_tracks(output) == ["aac,1,eng", "aac,0,chi"]
    assert abs(frequency(output, 0) - 400) < 3
    assert abs(frequency(output, 1) - 800) < 3


@pytest.mark.parametrize("all_audio", [True, False])
def test_offline_audio_selection(server: Server, tmp_path: Path, *, all_audio: bool) -> None:
    serve(server)
    manifest = (SAMPLES / "multi.m3u8").read_text().replace("#EXT-X-PLAYLIST-TYPE:VOD\n", "")
    server.put("live.m3u8", manifest.replace("#EXT-X-ENDLIST\n", ""))
    audio = h.AudioChoice.All() if all_audio else h.AudioChoice.Muxed(1)
    req = request(server.url("live.m3u8"), tmp_path / "live.mkv", audio=audio)
    work = tmp_path / "work"
    options = h.OutputOptions(req.output.target, work_dir=work, keep_work_dir=True)
    live = h.LiveOptions(max_duration=timedelta(seconds=12))
    asyncio.run(download(h.JobRequest(req.source, options, live=live)))
    record = (work / "job.json").read_bytes()
    retry = request(server.url("live.m3u8"), tmp_path / "invalid.mp4", audio=h.AudioChoice.Muxed(2))
    with pytest.raises(h.WorkDirError) as failure:
        asyncio.run(
            download(h.JobRequest(retry.source, h.OutputOptions(retry.output.target, work_dir=work), live=live))
        )
    assert failure.value.problem == h.WorkDirProblem.TracksMismatch()
    assert (work / "job.json").read_bytes() == record
    hits = server.hits("live.m3u8")
    output = tmp_path / "offline.mp4"

    async def merge() -> h.Output:
        return await h.Engine().merge_recorded(h.OutputOptions(h.Target.Mp4(output), work_dir=work)).wait()

    result = asyncio.run(merge())
    assert result.merged is not None
    assert server.hits("live.m3u8") == hits
    assert all(server.hits(f"dual{i}.ts") == 1 for i in range(6))
    assert audio_tracks(output) == (["aac,1,eng", "aac,0,zho"] if all_audio else ["aac,1,zho"])
    check_tone(output, int(all_audio), 800)


def test_live_reselect(server: Server, tmp_path: Path) -> None:
    serve(server)
    manifest = (SAMPLES / "multi.m3u8").read_text().replace("#EXT-X-PLAYLIST-TYPE:VOD\n", "")
    server.put("live.m3u8", manifest.replace("#EXT-X-ENDLIST\n", ""))
    work = tmp_path / "work"
    output = tmp_path / "recorded.mp4"

    def select(index: int, *, reselect: bool) -> h.JobRequest:
        req = request(server.url("live.m3u8"), output, audio=h.AudioChoice.Muxed(index))
        options = h.OutputOptions(req.output.target, work_dir=work, keep_work_dir=True)
        live = h.LiveOptions(max_duration=timedelta(seconds=12))
        return h.JobRequest(req.source, options, live=live, reselect=reselect, concurrency=1)

    with pytest.raises(h.SelectError):
        asyncio.run(download(select(2, reselect=False)))
    assert list(work.rglob("*.seg"))
    asyncio.run(download(select(1, reselect=True)))
    assert audio_tracks(output) == ["aac,1,zho"]
    check_tone(output, 0, 800)
    recorded = (work / "job.json").read_bytes()
    invalid = select(2, reselect=True)
    options = h.OutputOptions(h.Target.Mp4(tmp_path / "invalid.mp4"), work_dir=work)
    with pytest.raises(h.SelectError):
        asyncio.run(download(h.JobRequest(invalid.source, options, live=invalid.live, reselect=True)))
    assert (work / "job.json").read_bytes() == recorded


def test_retry_another_container(server: Server, tmp_path: Path) -> None:
    serve(server)
    server.put("mixed.m3u8", "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nmixed.ts\n#EXT-X-ENDLIST\n")
    url = server.url("mixed.m3u8")
    mp4 = tmp_path / "mixed.mp4"
    with pytest.raises(h.MergeUnsupportedError) as failure:
        asyncio.run(download(request(url, mp4)))
    assert failure.value.reason == h.MergeUnsupported.Mp3SampleRate(group=0, track=0, sample_rate=8000)
    assert not mp4.exists()
    assert len(list(tmp_path.rglob("*.seg"))) == 1
    mkv = tmp_path / "mixed.mkv"
    result = asyncio.run(download(request(url, mkv)))
    assert server.hits("mixed.ts") == 1
    assert result.merged is not None
    assert not result.merged.report.unused
    assert audio_tracks(mkv) == ["aac,1,eng", "mp3,0,chi"]
    asyncio.run(download(request(url, mp4, audio=h.AudioChoice.Default())))
    assert audio_tracks(mp4) == ["aac,1,eng"]


def test_persistent_truncation_and_resume(server: Server, tmp_path: Path) -> None:
    serve(server)
    output = tmp_path / "result.mkv"
    req = request(server.url("list.m3u8"), output)
    full = (SAMPLES / "seg2.ts").read_bytes()
    server.put("seg2.ts", full[:53016])
    job = h.Engine().start(req)

    async def wait() -> None:
        await job.wait()

    with pytest.raises(h.IncompleteError) as failure:
        asyncio.run(wait())
    assert failure.value.retryable
    segment = failure.value.segment
    assert segment is not None
    assert (segment.track, segment.sequence) == (0, 2)
    assert job.incomplete_range() == h.Clip(start=timedelta(seconds=5), end=timedelta(seconds=6))
    assert not output.exists()
    assert [server.hits(f"seg{i}.ts") for i in range(6)] == [1, 1, 2, 1, 1, 1]
    saved = list(tmp_path.rglob("*.seg"))
    assert len(saved) == job.progress().segments.done == 5
    assert sum(p.stat().st_size for p in saved) == job.progress().bytes
    server.put("seg2.ts", full)
    result = asyncio.run(download(req))
    assert result.merged is not None
    assert result.merged.report.streams[0].packets == 300
    assert server.hits("seg2.ts") == 3
    # 续传另取一片核对来源身份。
    assert sum(server.hits(f"seg{i}.ts") for i in range(6)) == 9
    assert frames(output) == frames(SAMPLES / "base.mp4")


def test_cached_truncation(server: Server, tmp_path: Path) -> None:
    serve(server)
    output = tmp_path / "result.mkv"
    req = request(server.url("list.m3u8"), output)
    options = h.OutputOptions(req.output.target, keep_work_dir=True, overwrite=True)
    req = h.JobRequest(req.source, options)
    asyncio.run(download(req))
    (cached,) = tmp_path.rglob("*-fresh-2-*.seg")
    cached.write_bytes(cached.read_bytes()[:53016])
    result = asyncio.run(download(req))
    assert result.merged is not None
    assert result.merged.report.streams[0].packets == 300
    assert cached.read_bytes() == (SAMPLES / "seg2.ts").read_bytes()


def test_audio_frame_boundary(server: Server, tmp_path: Path) -> None:
    manifest = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n"
    for i in range(3):
        data = (MEDIA / f"packed/aac/seg{i}.aac").read_bytes()
        timestamp = (i * 47 * 1920).to_bytes(8, "big")
        payload = b"com.apple.streaming.transportStreamTimestamp\0" + timestamp
        priv = b"PRIV" + len(payload).to_bytes(4, "big") + b"\0\0" + payload
        tag = b"ID3\x04\0\0" + len(priv).to_bytes(4, "big") + priv
        at = 0
        for _ in range(23):
            at += ((data[at + 3] & 3) << 11) | (data[at + 4] << 3) | (data[at + 5] >> 5)
        server.put(f"{i}.aac", tag + data, first=tag + data[:at] if i == 1 else None)
        manifest += f"#EXTINF:1.002667,\n{i}.aac\n"
    server.put("audio.m3u8", manifest + "#EXT-X-ENDLIST\n")
    result = asyncio.run(download(request(server.url("audio.m3u8"), tmp_path / "audio.mkv")))
    assert result.merged is not None
    assert result.merged.report.streams[0].packets == 140
    assert [server.hits(f"{i}.aac") for i in range(3)] == [1, 2, 1]


def test_fragment_boundary(server: Server, tmp_path: Path) -> None:
    serve(server)
    manifest = '#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MAP:URI="dash/init-stream0.m4s"\n'
    parts = sorted((SAMPLES / "dash").glob("chunk-stream0-*.m4s"))
    for i in range(3):
        a, b = parts[i * 2 : i * 2 + 2]
        server.put(f"{i}.m4s", a.read_bytes() + b.read_bytes(), first=a.read_bytes() if i == 1 else None)
        manifest += f"#EXTINF:4,\n{i}.m4s\n"
    server.put("video.m3u8", manifest + "#EXT-X-ENDLIST\n")
    result = asyncio.run(download(request(server.url("video.m3u8"), tmp_path / "video.mkv")))
    assert result.merged is not None
    assert result.merged.report.streams[0].packets == 300
    assert [server.hits(f"{i}.m4s") for i in range(3)] == [1, 2, 1]


@pytest.mark.parametrize("boundary", ["#EXT-X-DISCONTINUITY", "#EXT-X-GAP\n#EXTINF:2,\ngap.ts"])
def test_declared_break(server: Server, tmp_path: Path, boundary: str) -> None:
    serve(server)
    manifest = (SAMPLES / "list.m3u8").read_text()
    server.put("list.m3u8", manifest.replace("seg2.ts\n", f"seg2.ts\n{boundary}\n"))
    server.put("seg2.ts", (SAMPLES / "seg2.ts").read_bytes()[:53016])
    result = asyncio.run(download(request(server.url("list.m3u8"), tmp_path / "break.mkv")))
    assert result.merged is not None
    assert server.hits("seg2.ts") == 1
    assert server.hits("gap.ts") == 0


def test_live_gap(server: Server, tmp_path: Path) -> None:
    serve(server)
    manifest = (SAMPLES / "list.m3u8").read_text().replace("#EXT-X-PLAYLIST-TYPE:VOD\n", "")
    server.put("live.m3u8", manifest.replace("#EXT-X-ENDLIST\n", ""))
    server.put("seg2.ts", (SAMPLES / "seg2.ts").read_bytes()[:53016])
    req = request(server.url("live.m3u8"), tmp_path / "live.mkv")
    live = h.LiveOptions(max_duration=timedelta(seconds=12))
    result = asyncio.run(download(h.JobRequest(req.source, req.output, live=live)))
    assert result.segments == 5
    (missed,) = result.missed
    assert (missed.track, missed.first, missed.last) == (0, 2, 2)
    assert server.hits("seg2.ts") == 2


def test_variable_rate_across_timestamp_wrap(server: Server, tmp_path: Path) -> None:
    # 第一片的帧间隔从 40 ms 变为 80 ms，33 位 DTS 在片内回绕。
    manifest = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n"
    for i in range(2):
        server.put(f"{i}.ts", (MEDIA / f"ts_vfr_wrap/seg{i}.ts").read_bytes())
        manifest += f"#EXTINF:2,\n{i}.ts\n"
    server.put("wrap.m3u8", manifest + "#EXT-X-ENDLIST\n")
    result = asyncio.run(download(request(server.url("wrap.m3u8"), tmp_path / "wrap.mkv")))
    assert result.merged is not None
    assert result.merged.report.streams[0].packets == 62
    assert [server.hits(f"{i}.ts") for i in range(2)] == [1, 1]


@pytest.mark.parametrize("length", [48504, 90052])
def test_sparse_audio_timestamps(server: Server, tmp_path: Path, length: int) -> None:
    serve(server)
    full = (SAMPLES / "seg2.ts").read_bytes()
    server.put("seg2.ts", full, first=full[:length])
    result = asyncio.run(download(request(server.url("list.m3u8"), tmp_path / "result.mkv")))
    assert server.hits("seg2.ts") == 2
    assert result.merged is not None
    assert result.merged.report.streams[0].packets == 300


@pytest.mark.parametrize("fault", ["truncated", "overlap"])
def test_invalid_repair(server: Server, tmp_path: Path, fault: str) -> None:
    serve(server)
    full = (SAMPLES / "seg2.ts").read_bytes()
    partial = full[:53016]
    retry = partial + (SAMPLES / "seg3.ts").read_bytes() if fault == "overlap" else full[:101520]
    server.put("seg2.ts", retry, first=partial)
    output = tmp_path / "result.mkv"
    with pytest.raises(h.IncompleteError):
        asyncio.run(download(request(server.url("list.m3u8"), output)))
    assert server.hits("seg2.ts") == 2
    assert not output.exists()
    assert not list(tmp_path.rglob("*-fresh-2-*.seg"))


def test_largest_cached_part_is_truncated(server: Server, tmp_path: Path) -> None:
    serve(server)
    output = tmp_path / "result.mkv"
    req = request(server.url("list.m3u8"), output)
    req = h.JobRequest(req.source, h.OutputOptions(req.output.target, keep_work_dir=True, overwrite=True))
    original = (SAMPLES / "seg2.ts").read_bytes()
    # 空包使截断片比其余每片都大，不能拿这片与完整响应逐字节核对来源。
    padding = (bytes.fromhex("471fff10") + bytes([255]) * 184) * 400
    full = original[:564] + padding + original[564:]
    server.put("seg2.ts", full)
    asyncio.run(download(req))
    (cached,) = tmp_path.rglob("*-fresh-2-*.seg")
    cached.write_bytes(full[: 53016 + len(padding)])
    (unfinished,) = tmp_path.rglob("*-fresh-5-*.seg")
    unfinished.unlink()
    result = asyncio.run(download(req))
    assert result.merged is not None
    assert result.merged.report.streams[0].packets == 300
    assert cached.read_bytes() == full
    assert server.hits("seg2.ts") == 2


@pytest.mark.parametrize("action", ["offline", "resume", "token", "limit"])
def test_interrupted_live_gap(server: Server, tmp_path: Path, action: str) -> None:
    serve(server)
    manifest = (SAMPLES / "list.m3u8").read_text().replace("#EXT-X-PLAYLIST-TYPE:VOD\n", "")
    server.put("live.m3u8", manifest.replace("#EXT-X-ENDLIST\n", ""))
    server.put("seg2.ts", (SAMPLES / "seg2.ts").read_bytes()[:53016])
    req = request(server.url("live.m3u8"), tmp_path / "recording.mkv")
    req = h.JobRequest(req.source, req.output, live=h.LiveOptions(), concurrency=1)
    gate = server.gate("seg4.ts" if action == "token" else "seg5.ts")

    async def interrupt() -> None:
        job = h.Engine().start(req)
        assert await asyncio.to_thread(gate.arrived.wait, 10)
        job.cancel()
        assert await asyncio.to_thread(gate.abandoned.wait, 10)
        with pytest.raises(h.JobCancelledError):
            await job.wait()
        gate.release()

    async def recover() -> h.Output:
        if action == "offline":
            return await h.Engine().merge_recorded(req.output).wait()
        server.put("live.m3u8", manifest)
        if action == "limit":
            live = h.LiveOptions(max_duration=timedelta(seconds=10))
            return await download(h.JobRequest(req.source, req.output, live=live))
        if action == "token":
            # 最新片已过期，前一片的缓存截断，须用更早的完整片核对来源。
            server.status("seg3.ts", 404)
            server.put("seg2.ts", (SAMPLES / "seg2.ts").read_bytes())
            renewed = request(server.url("live.m3u8?token=2"), tmp_path / "recording.mkv")
            return await download(h.JobRequest(renewed.source, req.output, live=h.LiveOptions()))
        return await download(req)

    asyncio.run(interrupt())
    hits = server.hits("live.m3u8")
    result = asyncio.run(recover())
    if action == "offline":
        assert server.hits("live.m3u8") == hits
        assert all(server.hits(f"seg{i}.ts") == 1 for i in range(6))
    if action == "token":
        assert [server.hits(f"seg{i}.ts") for i in range(6)] == [1, 2, 1, 2, 2, 1]
    assert result.segments == (4 if action == "offline" else 5)
    (missed,) = result.missed
    assert (missed.track, missed.first, missed.last) == (0, 2, 2)
    assert isinstance(missed.reason, h.MissReason.Failed)
    assert isinstance(missed.reason.cause, h.FetchErrorKind.Incomplete)
