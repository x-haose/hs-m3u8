"""限速、只下一段、只要音频、直播从末尾往回录，以及按画质与语言偏好选轨。"""

import asyncio
from datetime import timedelta
from pathlib import Path

import pytest

from conftest import Server, assert_survives_pickle, fixture
from hs_m3u8 import (
    AudioChoice,
    Clip,
    Engine,
    InvalidInputError,
    JobRequest,
    LiveOptions,
    Output,
    OutputOptions,
    Preference,
    Selected,
    Shape,
    Source,
    SubtitleChoice,
    Target,
    VariantChoice,
    VariantOrder,
)

# 去掉限速后最多等多久下完，秒；没去掉时要几分钟，只在出错时才会等满
LIFTED_LIMIT = 60.0


def put_long(server: Server, name: str, *, end: bool) -> None:
    """播放列表 `name`：ts_long 的 4 个 1 秒的分片；`end` 为有 EXT-X-ENDLIST。"""
    playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n"
    for i in range(4):
        server.put(f"seg{i}.ts", fixture(f"ts_long/seg{i}.ts"))
        playlist += f"#EXTINF:1,\nseg{i}.ts\n"
    server.put(name, playlist + ("#EXT-X-ENDLIST\n" if end else ""))


def put_master(server: Server) -> None:
    """主播放列表：三档清晰度，同一音频组（英语默认、德语）与字幕组（简体中文、日语）。

    1080p 有 H.264 与帧率高的 HEVC HDR 两个变体。音频与视频分开。
    """
    for kind, folder, count in (("video", "v", 2), ("audio", "a1", 3), ("audio", "a2", 3)):
        server.put(f"{folder}/init.mp4", fixture(f"fmp4_a/{kind}/init.mp4"))
        playlist = f'#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI="{folder}/init.mp4"\n'
        for i in range(count):
            server.put(f"{folder}/seg{i}.m4s", fixture(f"fmp4_a/{kind}/seg{i}.m4s"))
            playlist += f"#EXTINF:1,\n{folder}/seg{i}.m4s\n"
        server.put(f"{folder}.m3u8", playlist + "#EXT-X-ENDLIST\n")
    server.put("sub.m3u8", "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\nsub.vtt\n#EXT-X-ENDLIST\n")
    server.put(
        "master.m3u8",
        "#EXTM3U\n"
        '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="English",LANGUAGE="en",DEFAULT=YES,URI="a1.m3u8"\n'
        '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="Deutsch",LANGUAGE="de",URI="a2.m3u8"\n'
        '#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="sub",NAME="简体",LANGUAGE="zh-Hans",URI="sub.m3u8"\n'
        '#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="sub",NAME="日本語",LANGUAGE="ja",URI="sub.m3u8"\n'
        '#EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=1280x720,CODECS="avc1.64001f",AUDIO="aud",SUBTITLES="sub"\nv.m3u8\n'
        '#EXT-X-STREAM-INF:BANDWIDTH=2000,RESOLUTION=1920x1080,CODECS="avc1.640028",AUDIO="aud",SUBTITLES="sub"\n'
        "v.m3u8\n"
        '#EXT-X-STREAM-INF:BANDWIDTH=3000,RESOLUTION=1920x1080,CODECS="hvc1.2.4.L123",FRAME-RATE=59.940,VIDEO-RANGE=PQ,'
        'AUDIO="aud",SUBTITLES="sub"\nv.m3u8\n',
    )


def run(request: JobRequest) -> Output:
    async def main() -> Output:
        return await Engine().start(request).wait()

    return asyncio.run(main())


def select(server: Server, preference: Preference) -> Selected:
    async def main() -> Selected:
        probe = await Engine().probe(Source(server.url("master.m3u8"), preference=preference))
        assert probe.master is not None
        return probe.master.selected

    return asyncio.run(main())


@pytest.mark.parametrize("limited", ["job", "engine"])
def test_speed_limits_hold_until_lifted(server: Server, tmp_path: Path, limited: str) -> None:
    """限到每秒 1 字节时，别的引擎上同样的任务下完了它还没下完；运行中去掉限速后下完。"""
    put_long(server, "index.m3u8", end=True)
    source = Source(server.url("index.m3u8"))

    async def main() -> None:
        engine = Engine()
        if limited == "engine":
            engine.set_speed_limit(1)
        speed_limit = 1 if limited == "job" else None
        request = JobRequest(source, OutputOptions(Target.Mp4(tmp_path / "slow.mp4")), speed_limit=speed_limit)
        job = engine.start(request)
        await Engine().start(JobRequest(source, OutputOptions(Target.Mp4(tmp_path / "fast.mp4")))).wait()
        assert job.progress().segments.done == 0
        if limited == "engine":
            engine.set_speed_limit(None)
        else:
            job.set_speed_limit(None)
        await asyncio.wait_for(job.wait(), LIFTED_LIMIT)

    asyncio.run(main())
    assert (tmp_path / "slow.mp4").is_file()


def test_a_clip_downloads_only_its_segments(server: Server, tmp_path: Path) -> None:
    """只下与这一段重叠的分片，报告里有实际的起止；空的一段与直播报参数错误。"""
    put_long(server, "index.m3u8", end=True)
    put_long(server, "live.m3u8", end=False)
    source = Source(server.url("index.m3u8"))
    clip = Clip(start=timedelta(seconds=1), end=timedelta(seconds=2))
    request = JobRequest(source, OutputOptions(Target.Mp4(tmp_path / "out.mp4")), clip=clip)

    output = run(request)

    assert output.mp4 is not None
    actual = output.mp4.report.clip
    assert actual is not None
    assert actual.end is not None
    assert actual.start <= clip.start < actual.end
    assert server.hits("seg3.ts") == 0
    assert_survives_pickle(output)
    assert_survives_pickle(request)
    empty = Clip(start=timedelta(seconds=2), end=timedelta(seconds=2))
    options = OutputOptions(Target.Mp4(tmp_path / "error.mp4"))
    for url, wrong in (("index.m3u8", empty), ("live.m3u8", clip)):
        with pytest.raises(InvalidInputError):
            run(JobRequest(Source(server.url(url)), options, clip=wrong))


def test_audio_only_skips_the_video(server: Server, tmp_path: Path) -> None:
    """有独立音频时只下它，不下视频分片。"""
    put_master(server)
    options = OutputOptions(Target.Mp4(tmp_path / "out.m4a"))

    output = run(JobRequest(Source(server.url("master.m3u8")), options, audio_only=True))

    assert output.mp4 is not None
    assert [type(stream.shape) for stream in output.mp4.report.streams] == [Shape.Audio]
    assert server.hits("v/seg0.m4s") == 0


def test_live_recording_can_start_near_the_end(server: Server, tmp_path: Path) -> None:
    """从末尾往回 1 秒录：只录最新的一个分片。"""
    put_long(server, "live.m3u8", end=False)
    live = LiveOptions(from_end=timedelta(seconds=1))
    request = JobRequest(Source(server.url("live.m3u8")), OutputOptions(Target.Mp4(tmp_path / "out.mp4")), live=live)

    async def main() -> Output:
        job = Engine().start(request)
        job.stop()
        return await job.wait()

    output = asyncio.run(main())

    assert output.segments == 1
    assert [server.hits(f"seg{i}.ts") for i in range(4)] == [0, 0, 0, 1]


def test_variants_are_chosen_by_height_and_order(server: Server) -> None:
    """画质上限与取向；变体写的帧率与动态范围看得到。"""
    put_master(server)
    best = select(server, Preference(variant=VariantChoice.Preferred())).variant
    assert (best.index, best.frame_rate, best.video_range) == (2, 59.94, "PQ")
    compatible = VariantChoice.Preferred(order=VariantOrder.Compatibility())
    assert select(server, Preference(variant=compatible)).variant.index == 1
    assert select(server, Preference(variant=VariantChoice.Preferred(max_height=720))).variant.index == 0


def test_tracks_are_chosen_by_language(server: Server) -> None:
    """按次序取第一种有的语言，或有的都要；语言代码按同一种语言匹配；一项也没给时构造即报错。"""
    put_master(server)
    first = select(
        server,
        Preference(
            audio=AudioChoice.PreferFirstLanguage(["fr", "de"]), subtitles=SubtitleChoice.PreferFirstLanguage(["ja"])
        ),
    )
    assert [audio.language for audio in first.audios] == ["de"]
    assert [subtitle.language for subtitle in first.subtitles] == ["ja"]
    each = select(
        server,
        Preference(
            audio=AudioChoice.PreferLanguages(["de", "en"]), subtitles=SubtitleChoice.PreferLanguages(["chi", "fr"])
        ),
    )
    assert [audio.language for audio in each.audios] == ["en", "de"]
    assert [subtitle.language for subtitle in each.subtitles] == ["zh-Hans"]
    with pytest.raises(InvalidInputError):
        Preference(audio=AudioChoice.PreferLanguages([]))
