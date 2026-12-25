"""仅下字幕、外部音轨/字幕导入、已有成品零视频流量补轨、以及任务目录增量补轨的 Python 端到端测试。"""

import asyncio
from datetime import timedelta
from pathlib import Path

import pytest

from conftest import MEDIA, Server, assert_survives_pickle, fixture
from hs_m3u8 import (
    AudioChoice,
    BaseFileMismatchError,
    Clip,
    Container,
    Engine,
    ExistingFile,
    ExternalAudio,
    ExternalSubtitle,
    InvalidInputError,
    JobRequest,
    Output,
    OutputOptions,
    Preference,
    Shape,
    Source,
    SubtitleChoice,
    SubtitleFileFormat,
    SubtitleOutput,
    SupplementRequest,
    Target,
    file_sha256,
)
from test_streaming import SAMPLES, decode, frames


def put_hls(server: Server) -> None:
    """fmp4_a 视频 + 两路独立音频（en/de）+ 两路 WebVTT 字幕（zh-Hans/en）。"""
    for kind, folder, count in (("video", "v", 2), ("audio", "a1", 3), ("audio", "a2", 3)):
        server.put(f"{folder}/init.mp4", fixture(f"fmp4_a/{kind}/init.mp4"))
        playlist = f'#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI="{folder}/init.mp4"\n'
        for i in range(count):
            server.put(f"{folder}/seg{i}.m4s", fixture(f"fmp4_a/{kind}/seg{i}.m4s"))
            playlist += f"#EXTINF:1,\n{folder}/seg{i}.m4s\n"
        server.put(f"{folder}.m3u8", playlist + "#EXT-X-ENDLIST\n")
    header = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\n\n"
    server.put("zh/0.vtt", f"{header}00:00.200 --> 00:01.300\n第一句\n")
    server.put("zh/1.vtt", f"{header}00:01.500 --> 00:01.900\n第二句\n")
    server.put(
        "zh.m3u8", "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nzh/0.vtt\n#EXTINF:1,\nzh/1.vtt\n#EXT-X-ENDLIST\n"
    )
    server.put("en/0.vtt", f"{header}00:00.300 --> 00:01.200\nFirst\n")
    server.put("en/1.vtt", f"{header}00:01.600 --> 00:01.950\nSecond\n")
    server.put(
        "en.m3u8", "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nen/0.vtt\n#EXTINF:1,\nen/1.vtt\n#EXT-X-ENDLIST\n"
    )
    server.put(
        "master.m3u8",
        "#EXTM3U\n"
        '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="English",LANGUAGE="en",DEFAULT=YES,URI="a1.m3u8"\n'
        '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="Deutsch",LANGUAGE="de",URI="a2.m3u8"\n'
        '#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="简体",LANGUAGE="zh-Hans",DEFAULT=YES,URI="zh.m3u8"\n'
        '#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",URI="en.m3u8"\n'
        '#EXT-X-STREAM-INF:BANDWIDTH=200000,RESOLUTION=320x180,AUDIO="aud",SUBTITLES="subs"\nv.m3u8\n',
    )


def run_job(request: JobRequest) -> Output:
    async def main() -> Output:
        return await Engine().start(request).wait()

    return asyncio.run(main())


def run_supplement(request: SupplementRequest) -> Output:
    async def main() -> Output:
        return await Engine().supplement_file(request).wait()

    return asyncio.run(main())


def test_subtitles_only_target_and_clip(server: Server, tmp_path: Path) -> None:
    """`Target.Subtitles` 仅下载字幕（音视频 0 请求），支持整片与 clip 裁切，可 pickle。"""
    put_hls(server)
    target = Target.Subtitles(path=tmp_path / "subs.srt", format=SubtitleFileFormat.Srt())
    assert_survives_pickle(target)
    req = JobRequest(
        Source(server.url("master.m3u8"), preference=Preference(subtitles=SubtitleChoice.All())),
        OutputOptions(target),
        clip=Clip(start=timedelta(seconds=1), end=timedelta(milliseconds=1700)),
    )
    assert_survives_pickle(req)

    output = run_job(req)

    assert output.merged is None
    assert output.hls is None
    assert [f.path.name for f in output.subtitle_files] == ["subs.zh-Hans.srt", "subs.en.srt"]
    zh_text = output.subtitle_files[0].path.read_text(encoding="utf-8")
    assert "第一句" in zh_text
    assert "第二句" in zh_text
    for media_path in ("v.m3u8", "v/init.mp4", "v/seg0.m4s", "a1.m3u8", "a1/seg0.m4s"):
        assert server.hits(media_path) == 0


def test_external_audio_and_subtitles_in_job_request(server: Server, tmp_path: Path) -> None:
    """下载任务导入本地外部音轨与外部 SRT 字幕，可 pickle。"""
    put_hls(server)
    ext_srt = tmp_path / "ext.srt"
    ext_srt.write_text("1\n00:00:00,200 --> 00:00:01,500\n外部字幕\n", encoding="utf-8")
    ext_audio = ExternalAudio(MEDIA / "files/audio_aac.m4a", language="fr", name="French")
    ext_sub = ExternalSubtitle(ext_srt, language="ja", name="日本語", forced=True, offset_ms=50)
    assert_survives_pickle(ext_audio)
    assert_survives_pickle(ext_sub)

    out_path = tmp_path / "ext.mkv"
    req = JobRequest(
        Source(server.url("master.m3u8")),
        OutputOptions(Target.File(path=out_path, container=Container.Matroska())),
        external_audio=(ext_audio,),
        external_subtitles=(ext_sub,),
    )
    assert_survives_pickle(req)
    output = run_job(req)

    assert output.merged is not None
    assert [type(s.shape) for s in output.merged.report.streams] == [
        Shape.Video,
        Shape.Audio,
        Shape.Audio,
        Shape.Subtitle,
    ]
    assert b"\xe5\xa4\x96\xe9\x83\xa8\xe5\xad\x97\xe5\xb9\x95" in decode(out_path, "-map", "0:s:0", "-f", "srt")


def test_supplement_file_and_base_mismatch(server: Server, tmp_path: Path) -> None:
    """已有成品零视频流量补轨、SHA-256 篡改拒绝（零网络请求）与纯本地补轨。"""
    put_hls(server)
    base_path = tmp_path / "base.mp4"
    base_path.write_bytes((SAMPLES / "base.mp4").read_bytes())
    digest = file_sha256(base_path)
    assert len(digest) == 32

    existing = ExistingFile(base_path, expected_sha256=digest, keep_subtitles=True)
    assert_survives_pickle(existing)
    assert "ExistingFile" in repr(existing)

    # 1. 非法 SHA-256 长度立即抛 InvalidInputError
    with pytest.raises(InvalidInputError):
        ExistingFile(base_path, expected_sha256=b"short")

    # 2. 篡改 1 字节后调 supplement_file 报 BaseFileMismatchError，零网络请求
    tampered = tmp_path / "tampered.mp4"
    tampered.write_bytes(base_path.read_bytes() + b"\xff")
    bad_req = SupplementRequest(
        ExistingFile(tampered, expected_sha256=digest),
        OutputOptions(Target.File(path=tmp_path / "bad.mkv", container=Container.Matroska())),
        source=Source(
            server.url("master.m3u8"),
            preference=Preference(audio=AudioChoice.Off(), subtitles=SubtitleChoice.All()),
        ),
    )
    assert_survives_pickle(bad_req)
    assert "SupplementRequest" in repr(bad_req)
    with pytest.raises(BaseFileMismatchError) as exc_info:
        run_supplement(bad_req)
    assert exc_info.value.path == tampered
    assert server.hits("master.m3u8") == 0

    # 3. 校验通过：补双语远端字幕 + 独立音轨，视频流量严格 0，画面逐帧一致
    out_mkv = tmp_path / "supplemented.mkv"
    ok_req = SupplementRequest(
        existing,
        OutputOptions(
            Target.File(path=out_mkv, container=Container.Matroska()),
            subtitles=SubtitleOutput(embed=True, files=SubtitleFileFormat.Srt()),
        ),
        source=Source(
            server.url("master.m3u8"),
            preference=Preference(audio=AudioChoice.Default(), subtitles=SubtitleChoice.All()),
        ),
    )
    output = run_supplement(ok_req)
    assert output.merged is not None
    assert [type(s.shape) for s in output.merged.report.streams] == [
        Shape.Video,
        Shape.Audio,
        Shape.Audio,
        Shape.Audio,
        Shape.Subtitle,
        Shape.Subtitle,
    ]
    assert len(output.subtitle_files) == 2
    for video_path in ("v.m3u8", "v/init.mp4", "v/seg0.m4s", "v/seg1.m4s"):
        assert server.hits(video_path) == 0
    assert frames(out_mkv) == frames(base_path)

    # 4. 纯本地补轨（source=None）
    local_srt = tmp_path / "local.srt"
    local_srt.write_text("1\n00:00:00,500 --> 00:00:02,000\nLocal\n", encoding="utf-8")
    local_out = tmp_path / "local.mkv"
    local_req = SupplementRequest(
        existing,
        OutputOptions(Target.File(path=local_out, container=Container.Matroska())),
        external_subtitles=(ExternalSubtitle(local_srt, language="en"),),
    )
    local_res = run_supplement(local_req)
    assert local_res.merged is not None
    assert b"Local" in decode(local_out, "-map", "0:s:0", "-f", "srt")


def test_append_reuses_work_dir_without_redownloading_video(server: Server, tmp_path: Path) -> None:
    """`JobRequest(..., append=True)` 复用已有 `.hsdl` 任务目录的视频/音轨，仅下载新增轨。"""
    put_hls(server)
    work_dir = tmp_path / "shared.hsdl"
    first = JobRequest(
        Source(
            server.url("master.m3u8"),
            preference=Preference(audio=AudioChoice.Default(), subtitles=SubtitleChoice.Off()),
        ),
        OutputOptions(
            Target.File(path=tmp_path / "v1.mkv", container=Container.Matroska()),
            work_dir=work_dir,
            keep_work_dir=True,
        ),
    )
    run_job(first)
    v_hits = (server.hits("v/init.mp4"), server.hits("v/seg0.m4s"), server.hits("v/seg1.m4s"))
    a1_hits = server.hits("a1/seg0.m4s")

    second = JobRequest(
        Source(
            server.url("master.m3u8"),
            preference=Preference(audio=AudioChoice.All(), subtitles=SubtitleChoice.Default()),
        ),
        OutputOptions(
            Target.File(path=tmp_path / "v2.mkv", container=Container.Matroska()),
            work_dir=work_dir,
        ),
        append=True,
    )
    assert_survives_pickle(second)
    output = run_job(second)
    assert output.merged is not None
    assert [type(s.shape) for s in output.merged.report.streams] == [
        Shape.Video,
        Shape.Audio,
        Shape.Audio,
        Shape.Subtitle,
    ]
    assert (server.hits("v/init.mp4"), server.hits("v/seg0.m4s"), server.hits("v/seg1.m4s")) == v_hits
    assert server.hits("a1/seg0.m4s") == a1_hits
    assert server.hits("a2/seg0.m4s") == 1
    assert server.hits("zh/0.vtt") == 1
