use std::time::Duration;

use h::remux::{Container, Origin, Shape};
use h::{Error, LiveEnd, MissReason, Stage, SubtitleSupport, Unsupported};
use hs_m3u8_core as h;
use serde_json::{Value, json};

fn seconds(d: Duration) -> f64 {
    d.as_secs_f64()
}
fn clip(c: h::Clip) -> Value {
    json!({"start":seconds(c.start),"end":c.end.map(seconds)})
}

fn variant(v: &h::VariantInfo) -> Value {
    json!({"index":v.index,"id":crate::tracks::variant_id(v),"roles":v.roles,"name":v.name,"bandwidth":v.bandwidth,"resolution":v.resolution.map(|r|json!({"width":r.width,"height":r.height})),
           "codecs":v.codecs,"frame_rate_milli":v.frame_rate,"video_range":v.video_range,
           "audio_group":v.audio_group,"subtitle_group":v.subtitle_group})
}

fn audio(a: &h::AudioInfo) -> Value {
    json!({"index":a.index,"id":crate::tracks::rendition_id(&a.key),"roles":a.roles,"codecs":a.codecs,"group":a.group,"name":a.name,"language":a.language,"default":a.default,
        "channels":a.channels,"bandwidth":a.bandwidth,"alternate":a.alternate,"separate":a.separate})
}

fn subtitle(s: &h::SubtitleInfo) -> Value {
    let (support, detail) = match &s.support {
        SubtitleSupport::NotRead => ("not_read", None),
        SubtitleSupport::Supported => ("supported", None),
        SubtitleSupport::Unsupported(fmt) => ("unsupported", Some(format!("{fmt:?}"))),
        SubtitleSupport::Unreadable(problem) => ("unreadable", Some(format!("{problem:?}"))),
    };
    json!({"index":s.index,"id":crate::tracks::rendition_id(&s.key),"roles":s.roles,"codecs":s.codecs,"bandwidth":s.bandwidth,"group":s.group,"name":s.name,"language":s.language,"default":s.default,
        "autoselect":s.autoselect,"forced":s.forced,"support":support,"detail":detail})
}

fn list<T>(items: &[T], f: impl Fn(&T) -> Value) -> Vec<Value> {
    items.iter().map(f).collect()
}

fn selection(s: &h::Selected) -> Value {
    json!({"variant":variant(&s.variant),"muxed_audio":s.muxed_audio,"audio":list(&s.audio,audio),
        "subtitles":list(&s.subtitles,subtitle),"skipped_subtitles":list(&s.skipped_subtitles,subtitle)})
}

pub fn probe(p: &h::Probe) -> Value {
    let master = p.master.as_ref().map(|m| {
        json!({"periods":list(&m.periods,|p|json!({"index":p.index,"id":p.id,"duration_us":p.duration_us})),
        "embedded_audio":m.embedded_audio,"variants":list(&m.variants,variant),"audio":list(&m.audio,audio),
        "subtitles":list(&m.subtitles,subtitle),"selected":selection(&m.selected)})
    });
    let tracks = list(&p.tracks, |t| {
        json!({"ended":t.ended,"segments":t.segments,"gaps":t.gaps,
        "duration":seconds(t.duration),"encrypted":t.encrypted,"needs_custom_key":t.needs_custom_key})
    });
    json!({"type":"probe","master":master,"tracks":tracks,"live":p.live})
}

fn counts(c: &h::SegmentCounts) -> Value {
    json!({"done":c.done,"total":c.total,"failed":c.failed,"expired":c.expired,"gap":c.gap})
}
fn files(c: &h::FileCount) -> Value {
    json!({"done":c.done,"total":c.total})
}

pub fn progress(p: &h::Progress) -> Value {
    let stage = match p.stage {
        Stage::Preparing => "preparing",
        Stage::Downloading => "downloading",
        Stage::Recording => "recording",
        Stage::Writing => "writing",
        Stage::Done => "done",
    };
    let tracks = list(&p.tracks, |t| {
        let kind = match t.kind {
            h::TrackKind::Video => "video",
            h::TrackKind::Audio => "audio",
            h::TrackKind::Subtitles => "subtitles",
        };
        json!({"kind":kind,"segments":counts(&t.segments),"bytes":t.bytes,"unrecorded_tail":t.unrecorded_tail})
    });
    let retrying = list(&p.retrying, |r| {
        json!({"purpose":format!("{:?}",r.purpose),"failure":r.failure.to_string(),
        "retry":r.retry,"delay":seconds(r.delay)})
    });
    let writing = p
        .writing
        .as_ref()
        .map(|w| json!({"merged":w.merged.as_ref().map(files),"hls":w.hls.as_ref().map(files)}));
    json!({"type":"progress","stage":stage,"segments":counts(&p.segments),"tracks":tracks,"bytes":p.bytes,
        "received":p.received,"duration":seconds(p.duration),"session":p.session,"selected":p.selected.as_ref().map(selection),
        "retrying":retrying,"writing":writing,"merge_unsupported":p.merge_unsupported.as_ref().map(ToString::to_string),
        "refresh_errors":list(&p.refresh_errors,|reason|json!(reason.as_ref().map(|r|format!("{r:?}"))))})
}

fn shape(s: &Shape) -> Value {
    match s {
        Shape::Video {
            codec,
            width,
            height,
            pixel_format,
        } => {
            json!({"kind":"video","codec":codec,"width":width,"height":height,"pixel_format":pixel_format})
        }
        Shape::Audio {
            codec,
            sample_rate,
            channels,
        } => json!({"kind":"audio","codec":codec,"sample_rate":sample_rate,"channels":channels}),
        Shape::Subtitle { codec } => json!({"kind":"subtitle","codec":codec}),
    }
}

fn merged(m: &h::MergedOutput) -> Value {
    let streams = list(&m.report.streams, |s| {
        let mut stream = shape(&s.shape);
        stream["packets"] = json!(s.packets);
        stream["duration"] = json!(seconds(s.duration));
        stream["skipped_without_dts"] = json!(s.skipped_without_dts);
        stream["skipped_before_keyframe"] = json!(s.skipped_before_keyframe);
        stream["discarded_corrupt_bytes"] = json!(s.discarded_corrupt_bytes);
        stream["discarded_cues"] = json!(s.discarded_cues);
        stream
    });
    let unused = list(&m.report.unused, |s| {
        let mut stream = shape(&s.shape);
        stream["origin"] = match s.at {
            Origin::Track { group, track } => json!({"group":group,"track":track}),
            Origin::Input(i) => json!({"input":i}),
        };
        stream["index"] = json!(s.index);
        stream["language"] = json!(s.language);
        stream
    });
    let container = match m.container {
        Container::Mp4 => "mp4",
        Container::Matroska => "mkv",
    };
    json!({"path":m.path.display().to_string(),"container":container,"streams":streams,"unused":unused,"clip":m.report.clip.map(clip)})
}

fn live(l: &h::LiveReport) -> Value {
    let end = l.end.as_ref().map(|end| match end {
        LiveEnd::Stopped => json!({"kind":"stopped"}),
        LiveEnd::EndList => json!({"kind":"end_list"}),
        LiveEnd::DurationReached => json!({"kind":"duration_reached"}),
        LiveEnd::Stalled { track, cause } => {
            json!({"kind":"stalled","track":track,"cause":format!("{cause:?}")})
        }
        LiveEnd::Broken { track, cause } => {
            json!({"kind":"broken","track":track,"cause":format!("{cause:?}")})
        }
    });
    let tails = list(&l.unrecorded_tails, |t| {
        json!({"session":t.session,"track":t.track,"after":t.after,
        "at":t.at.map(seconds),"cause":t.cause.as_ref().map(|c|format!("{c:?}"))})
    });
    json!({"end":end,"session_count":l.session_count,"new_sessions":list(&l.new_sessions,|s|json!({"session":s.session,
        "cause":format!("{:?}",s.cause)})),"unrecorded_tails":tails})
}

fn missed(m: &h::Missed) -> Value {
    let (reason, detail) = match &m.reason {
        MissReason::Expired => ("expired", None),
        MissReason::Failed(e) => ("failed", Some(e.to_string())),
        MissReason::InitFailed(e) => ("init_failed", Some(e.to_string())),
        MissReason::Unmergeable => ("unmergeable", None),
        MissReason::NoMatchingDiscontinuity => ("no_matching_discontinuity", None),
        MissReason::Gap => ("gap", None),
        MissReason::Unknown => ("unknown", None),
    };
    json!({"session":m.session,"track":m.track,"first":m.first,"last":m.last,"reason":reason,"detail":detail})
}

fn leftover(l: &h::Leftover) -> Value {
    json!({"path":l.path.display().to_string(),"message":l.to_string()})
}

pub fn output(o: &h::Output) -> Value {
    let subtitles = list(
        &o.subtitle_files,
        |f| json!({"path":f.path.display().to_string(),"cues":f.cues,"discarded_cues":f.discarded_cues}),
    );
    json!({"type":"result","merged":o.merged.as_ref().map(merged),"hls":o.hls.as_ref().map(|p|p.display().to_string()),
        "subtitle_files":subtitles,"segments":o.segments,"bytes":o.bytes,"missed":list(&o.missed,missed),
        "leftovers":list(&o.leftovers,leftover),"live":o.live.as_ref().map(live)})
}

fn classify(e: &Error, event: &mut Value) -> (&'static str, u8) {
    match e {
        Error::Segment {
            track,
            sequence,
            cause,
            ..
        } => {
            event["track"] = json!(track);
            event["sequence"] = json!(sequence);
            classify(cause, event)
        }
        Error::Key { cause, .. } => {
            event["key_request"] = json!(true);
            classify(cause, event)
        }
        Error::Cleanup { failure, leftovers } => {
            event["leftovers"] = json!(list(leftovers, leftover));
            classify(failure, event)
        }
        Error::Cancelled => ("cancelled", 130),
        Error::InvalidInput(_) => ("invalid_input", 2),
        Error::OutputExists(_) => ("output_exists", 2),
        Error::OutputOccupied { .. } => ("output_occupied", 2),
        Error::Select(e) => {
            if let h::hls::SelectError::Unmatched { kind, candidates } = e {
                event["selection"] = json!({"kind":kind,"candidates":candidates});
            }
            ("selection", 2)
        }
        Error::ClipBeyondEnd { .. } | Error::ClipLive => ("clip", 2),
        Error::LiveNotEnabled => ("live_not_enabled", 2),
        Error::Unsupported(Unsupported::Merge(_)) => ("merge_unsupported", 2),
        Error::Unsupported(Unsupported::Hls(_)) => ("hls_unsupported", 2),
        Error::Unsupported(_) => ("unsupported", 1),
        Error::WorkDir { .. } => ("work_dir", 1),
        Error::Integrity { .. } => ("integrity", 1),
        Error::Incomplete { .. } => ("incomplete", 1),
        Error::Http { kind, .. } => {
            if let h::HttpErrorKind::Status(status) = kind {
                event["status"] = json!(status);
            }
            ("http", 1)
        }
        Error::Playlist { .. } | Error::Mpd { .. } | Error::NotMediaPlaylist { .. } => {
            ("manifest", 1)
        }
        Error::NothingRecorded => ("nothing_recorded", 1),
        Error::LiveStalled { .. } => ("live_stalled", 1),
        Error::NoSpace { .. } => ("no_space", 1),
        Error::Io { .. } | Error::VolumeUnavailable { .. } => ("io", 1),
        Error::Remux(_) => ("remux", 1),
        Error::BaseFileMismatch { .. } => ("base_file_mismatch", 2),
        Error::ResponseTooLarge { .. } => ("response_too_large", 1),
        Error::KeyLength { .. } => ("key_length", 1),
        Error::HttpClientInit(_) | Error::SystemProxy(_) => ("network_setup", 1),
        Error::NotExpected { .. } | Error::Call { .. } | Error::Hook { .. } => ("request", 1),
    }
}

pub fn failure(e: &Error, incomplete: Option<h::Clip>) -> (u8, Value) {
    let mut event = json!({"type":"error","message":e.to_string(),"retryable":e.retryable(),
        "retry_after":e.retry_after().map(seconds),"incomplete_range":incomplete.map(clip)});
    let (kind, code) = classify(e, &mut event);
    let code = if e.retryable() { 3 } else { code };
    event["kind"] = json!(kind);
    event["exit_code"] = json!(code);
    (code, event)
}
