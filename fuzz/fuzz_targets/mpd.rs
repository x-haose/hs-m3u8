//! 任意文本当作 MPD 解析并取出各轨的分片，任意字节当作文件开头的分片索引读：不 panic。
#![no_main]

use std::collections::HashMap;
use std::time::{Duration, UNIX_EPOCH};

use hs_m3u8_dash::{looks_like_mpd, parse, read_index};
use hs_m3u8_hls::Url;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let index = read_index(data);
    looks_like_mpd(data);
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let url = Url::parse("https://example.com/a/manifest.mpd").expect("常量地址");
    let Ok(presentation) = parse(text, &url, UNIX_EPOCH + Duration::from_secs(1_800_000_000))
    else {
        return;
    };
    let master = &presentation.master;
    let renditions = master.renditions.iter().filter_map(|r| r.uri.as_ref());
    for track in master.variants.iter().map(|v| &v.uri).chain(renditions) {
        let track = &presentation.track(track).expect("列出的轨都在清单里");
        let Ok(files) = presentation.indexed(track) else {
            continue;
        };
        let Ok(index) = &index else {
            if files.is_empty() {
                let _ = presentation.media(track, &HashMap::new());
            }
            continue;
        };
        let indexes = files
            .into_iter()
            .map(|file| (file, index.clone()))
            .collect();
        let _ = presentation.media(track, &indexes);
    }
});
