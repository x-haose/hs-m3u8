//! TTML（W3C TTML2，含 EBU-TT-D、IMSC 的文字配置）的解析：取出各段文字与起止，样式只留斜体、粗体、下划线。

use std::collections::HashMap;

use roxmltree::{Document, Node};

use crate::{Cue, Error};

/// 帧与刻度的换算。
struct Clock {
    frames: f64,
    ticks: f64,
}

struct Reader<'a> {
    clock: Clock,
    /// `xml:id` → 样式
    styles: HashMap<&'a str, Node<'a, 'a>>,
    cues: Vec<Cue>,
}

/// 解析 TTML 文档；正文写成 WebVTT 的写法（标签与字符引用）。没有文字的段不要。
///
/// 简化：不看位置与颜色；子元素都按并列（timeContainer="par"）算时间。见到用 seq 的来源时再按顺序接。
pub fn ttml(text: &str) -> Result<Vec<Cue>, Error> {
    let document = Document::parse(text).map_err(|e| Error::Ttml(e.to_string()))?;
    let root = document.root_element();
    if root.tag_name().name() != "tt" {
        return Err(Error::Ttml("根元素不是 tt".to_owned()));
    }
    let number = |name| attribute(root, name)?.parse::<f64>().ok();
    let written = number("frameRate").filter(|rate| *rate > 0.0);
    let multiplier = attribute(root, "frameRateMultiplier").and_then(|value| {
        let (a, b) = value.split_once([' ', ':'])?;
        Some(a.trim().parse::<f64>().ok()? / b.trim().parse::<f64>().ok()?)
    });
    let frames = written.unwrap_or(30.0) * multiplier.filter(|m| *m > 0.0).unwrap_or(1.0);
    let mut reader = Reader {
        clock: Clock {
            frames,
            ticks: number("tickRate")
                .filter(|rate| *rate > 0.0)
                .unwrap_or(written.unwrap_or(1.0)),
        },
        styles: root
            .descendants()
            .filter(|n| n.tag_name().name() == "style")
            .filter_map(|n| Some((attribute(n, "id")?, n)))
            .collect(),
        cues: Vec::new(),
    };
    for body in root.children().filter(|n| n.tag_name().name() == "body") {
        reader.walk(body, 0, i64::MAX);
    }
    Ok(reader.cues)
}

/// 属性的值，不看命名空间（TTML 的几个版本用的不同）。
fn attribute<'a>(node: Node<'a, 'a>, name: &str) -> Option<&'a str> {
    let found = node.attributes().find(|a| a.name() == name);
    found.map(|a| a.value())
}

impl<'a> Reader<'a> {
    /// `node` 里的各段；`start_us`、`end_us` 为上级的起止，`node` 写的时间从上级的起点算起。
    fn walk(&mut self, node: Node<'a, 'a>, start_us: i64, end_us: i64) {
        let time = |name| {
            let us = self.clock.parse(attribute(node, name)?.trim())?;
            start_us.checked_add(us)
        };
        let start = time("begin").unwrap_or(start_us);
        let duration = time("dur").map(|end| end.saturating_add(start - start_us));
        let end = [time("end"), duration].into_iter().flatten().min();
        let end = end.map_or(end_us, |end| end.min(end_us));
        let timed = |n: Node<'a, 'a>| attribute(n, "begin").is_some();
        let is_text = matches!(node.tag_name().name(), "p" | "span");
        if is_text && !node.descendants().skip(1).any(timed) {
            let mut text = String::new();
            self.text(node, &mut text);
            let lines: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            if !lines.is_empty() && end > start {
                self.cues.push(Cue {
                    start_us: start,
                    end_us: end,
                    id: None,
                    settings: String::new(),
                    text: lines.join("\n"),
                });
            }
            return;
        }
        for child in node.children().filter(Node::is_element) {
            self.walk(child, start, end);
        }
    }

    /// 把 `node` 里的文字接在 `out` 后面：换行只认 `br`，其余空白合成一个空格。
    fn text(&self, node: Node<'a, 'a>, out: &mut String) {
        let tags = [
            ("i", "fontStyle", &["italic", "oblique"][..]),
            ("b", "fontWeight", &["bold"]),
            ("u", "textDecoration", &["underline"]),
        ];
        let tags = tags.map(|(tag, name, values)| {
            let value = self.style(node, name);
            (tag, value.is_some_and(|value| values.contains(&value)))
        });
        for (tag, _) in tags.iter().filter(|(_, on)| *on) {
            *out += &format!("<{tag}>");
        }
        for child in node.children() {
            match child.tag_name().name() {
                "br" => out.push('\n'),
                "span" => self.text(child, out),
                _ => {
                    for c in child
                        .text()
                        .filter(|_| child.is_text())
                        .unwrap_or_default()
                        .chars()
                    {
                        match c {
                            '&' => *out += "&amp;",
                            '<' => *out += "&lt;",
                            '>' => *out += "&gt;",
                            c if c.is_whitespace() => {
                                if !out.ends_with([' ', '\n']) {
                                    out.push(' ');
                                }
                            }
                            c => out.push(c),
                        }
                    }
                }
            }
        }
        for (tag, _) in tags.iter().rev().filter(|(_, on)| *on) {
            *out += &format!("</{tag}>");
        }
    }

    /// `node` 写的样式 `name`，没写时取它引用的样式里的。
    fn style(&self, node: Node<'a, 'a>, name: &str) -> Option<&'a str> {
        attribute(node, name).or_else(|| {
            let references = attribute(node, "style")?.split_whitespace();
            references
                .filter_map(|id| attribute(*self.styles.get(id)?, name))
                .next_back()
        })
    }
}

impl Clock {
    /// 时间表达式（TTML2 12.3.1）换成微秒：`时:分:秒[.小数|:帧]`，或带单位的数（`h`、`m`、`s`、`ms`、`f`、`t`）。
    fn parse(&self, value: &str) -> Option<i64> {
        let parts: Vec<&str> = value.split(':').collect();
        let number = |text: &str| text.parse::<f64>().ok().filter(|n| *n >= 0.0);
        let seconds = match parts[..] {
            [hours, minutes, seconds] => {
                number(hours)? * 3600.0 + number(minutes)? * 60.0 + number(seconds)?
            }
            [hours, minutes, seconds, frames] => {
                number(hours)? * 3600.0
                    + number(minutes)? * 60.0
                    + number(seconds)?
                    + number(frames)? / self.frames
            }
            [offset] => {
                let unit = offset.find(|c: char| c.is_ascii_alphabetic())?;
                let (amount, unit) = offset.split_at(unit);
                let scale = match unit {
                    "h" => 3600.0,
                    "m" => 60.0,
                    "s" => 1.0,
                    "ms" => 0.001,
                    "f" => 1.0 / self.frames,
                    "t" => 1.0 / self.ticks,
                    _ => return None,
                };
                number(amount)? * scale
            }
            _ => return None,
        };
        let us = (seconds * 1_000_000.0).round();
        // 2^53 微秒约 285 年，f64 在这个范围里精确
        (us < 9e15).then_some(us as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cues(body: &str) -> Vec<(i64, i64, String)> {
        let text = format!(
            "<tt xmlns=\"http://www.w3.org/ns/ttml\" xmlns:ttp=\"http://www.w3.org/ns/ttml#parameter\" \
             xmlns:tts=\"http://www.w3.org/ns/ttml#styling\" ttp:frameRate=\"25\" ttp:tickRate=\"10\">\
             <head><styling><style xml:id=\"s1\" tts:fontStyle=\"italic\"/></styling></head>{body}</tt>"
        );
        let cues = ttml(&text).unwrap().into_iter();
        cues.map(|c| (c.start_us / 1000, c.end_us / 1000, c.text))
            .collect()
    }

    #[test]
    fn paragraphs_become_cues() {
        let found = cues(
            "<body begin=\"1s\"><div><p begin=\"00:00:01.500\" end=\"00:00:02:05\">\n  A &amp; B &lt;\n <br/>\n\
             <span style=\"s1\">C</span> D<br/></p>\
             <p begin=\"5t\" dur=\"500ms\"><span tts:fontWeight=\"bold\">x</span></p>\
             <p begin=\"3s\" end=\"4s\"> <br/> </p></div></body>",
        );
        assert_eq!(
            found,
            [
                (2500, 3200, "A &amp; B &lt;\n<i>C</i> D".to_owned()),
                (1500, 2000, "<b>x</b>".to_owned()),
            ]
        );
    }

    /// 一段里各词有自己的时间时各成一条；上级的结束截短下级的。
    #[test]
    fn timed_spans_become_their_own_cues() {
        let found = cues(
            "<body><div end=\"3s\"><p begin=\"1s\"><span begin=\"0s\" end=\"1s\">a</span>\
             <span begin=\"1s\">b</span></p></div></body>",
        );
        assert_eq!(
            found,
            [(1000, 2000, "a".to_owned()), (2000, 3000, "b".to_owned())]
        );
    }

    #[test]
    fn other_documents_are_errors() {
        assert!(matches!(ttml("<html/>"), Err(Error::Ttml(_))));
        assert!(matches!(ttml("<tt>"), Err(Error::Ttml(_))));
    }
}
