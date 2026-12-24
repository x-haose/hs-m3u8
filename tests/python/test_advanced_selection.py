"""按 DASH 角色选择同语言内容，核对探测、成品和无匹配时的错误。"""

import asyncio
import pickle
from pathlib import Path

import pytest

import hs_m3u8 as h
from conftest import Server
from test_streaming import SAMPLES, check_tone, download, frames, serve


def roles(server: Server) -> str:
    serve(server)
    mpd = (SAMPLES / "dash/test.mpd").read_text().replace('lang="eng"', 'lang="zho"')
    for index, role in [(1, "commentary"), (2, "main")]:
        marker = f'<Representation id="{index}"'
        mpd = mpd.replace(marker, f'<Role schemeIdUri="urn:mpeg:dash:role:2011" value="{role}"/>{marker}')
    server.put("dash/roles.mpd", mpd)
    return server.url("dash/roles.mpd")


def test_rules_and_probe_round_trip(server: Server, tmp_path: Path) -> None:
    url = roles(server)
    main = h.Source(url, video_rule="fps=25,height<=180", audio_rule="lang=zh,role=main,channels=1", period="id=0")
    restored = pickle.loads(pickle.dumps(main))
    assert main == restored
    assert main != h.Source(url)
    probe = asyncio.run(h.Engine().probe(main))
    assert probe == pickle.loads(pickle.dumps(probe))
    master = probe.master
    assert master is not None
    assert master.periods[0].id == "0"
    assert [a.roles for a in master.audio] == [("commentary",), ("main",)]
    assert master.selected.audios[0].index == 1
    for name, source, hz in [("main", main, 800), ("commentary", h.Source(url, audio_rule="role=commentary"), 400)]:
        path = tmp_path / f"{name}.mp4"
        out = asyncio.run(download(h.JobRequest(source, h.OutputOptions(h.Target.Mp4(path)))))
        assert out.merged is not None
        assert [s.packets for s in out.merged.report.streams] == [300, 564]
        assert frames(path) == frames(SAMPLES / "base.mp4")
        check_tone(path, 0, hz)


def test_missing_language_reports_candidates(server: Server) -> None:
    url = roles(server)
    with pytest.raises(h.InvalidInputError):
        h.Source(url, audio_rule="each=0")
    assert server.hits("dash/roles.mpd") == 0
    with pytest.raises(h.SelectError) as failure:
        asyncio.run(h.Engine().probe(h.Source(url, audio_rule="lang=ja")))
    why = failure.value.reason
    assert isinstance(why, h.SelectFailure.Unmatched)
    assert "lang=ja" in why.candidates[0]
    assert "commentary" in why.candidates[0]
    assert not failure.value.retryable
    assert server.hits("dash/init-stream0.m4s") == 0
