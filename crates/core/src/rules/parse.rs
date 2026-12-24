use std::fmt::{self, Display};
use std::str::FromStr;

use super::{Compare, Condition, Role, Take, TrackRule};

impl FromStr for TrackRule {
    type Err = String;
    fn from_str(text: &str) -> Result<Self, String> {
        let mut rule = Self::default();
        let mut quantity = None;
        for term in text.split(',').map(str::trim) {
            let bad = || {
                format!(
                    "选轨条件无效 {term:?}，示例 height<=720、lang=zh、role!=commentary、?role=main、each=2"
                )
            };
            let (flag, body) = match term.as_bytes().first() {
                Some(b'!') => ('!', &term[1..]),
                Some(b'?') => ('?', &term[1..]),
                _ => (' ', term),
            };
            let at = body.find(['<', '>', '=', '!']).ok_or_else(bad)?;
            let (field, rest) = body.split_at(at);
            let (op, value) = ["!=", "<=", ">=", "=", "<", ">"]
                .into_iter()
                .find_map(|op| rest.strip_prefix(op).map(|v| (op, v.trim())))
                .ok_or_else(bad)?;
            let field = field.trim();
            if value.is_empty()
                || value.starts_with(['=', '>', '<', '!'])
                || value.chars().any(char::is_control)
            {
                return Err(bad());
            }
            if matches!(field, "each" | "take") {
                if quantity.is_some() || flag != ' ' || op != "=" {
                    return Err(bad());
                }
                let limit = match value {
                    "all" => None,
                    "best" => Some(std::num::NonZeroUsize::MIN),
                    n => Some(n.parse().map_err(|_| bad())?),
                };
                quantity = Some(if field == "each" {
                    Take::Each(limit)
                } else {
                    limit.map_or(Take::All, Take::First)
                });
                continue;
            }
            let cmp = match op {
                "!=" if flag != ' ' => return Err(bad()),
                "<" => Compare::Lt,
                "<=" => Compare::Le,
                ">" => Compare::Gt,
                ">=" => Compare::Ge,
                _ => Compare::Eq,
            };
            let values = || {
                let items: Vec<_> = value.split('|').map(|s| s.trim().to_owned()).collect();
                if cmp != Compare::Eq || items.iter().any(String::is_empty) {
                    Err(bad())
                } else {
                    Ok(items)
                }
            };
            let number = || value.parse::<u32>().map_err(|_| bad());
            let c = match field {
                "id" => Condition::Id(values()?),
                "index" if cmp == Compare::Eq => {
                    Condition::Index(value.parse().map_err(|_| bad())?)
                }
                "lang" => Condition::Language(values()?),
                "name" => Condition::Name(values()?),
                "codec" => Condition::Codec(values()?),
                "role" => Condition::Role(
                    values()?
                        .iter()
                        .map(|v| role(v).ok_or_else(bad))
                        .collect::<Result<_, _>>()?,
                ),
                "channels" => Condition::Channels(cmp, number()?),
                "width" => Condition::Width(cmp, number()?),
                "height" => Condition::Height(cmp, number()?),
                "resolution" if cmp == Compare::Eq => {
                    let (w, h) = value.split_once(['x', 'X']).ok_or_else(bad)?;
                    Condition::Resolution(
                        w.parse().map_err(|_| bad())?,
                        h.parse().map_err(|_| bad())?,
                    )
                }
                "fps" => Condition::FrameRate(
                    cmp,
                    decimal(value, 3)
                        .and_then(|v| v.try_into().ok())
                        .ok_or_else(bad)?,
                ),
                "bitrate" => Condition::Bandwidth(cmp, value.parse().map_err(|_| bad())?),
                "duration" => Condition::Duration(cmp, decimal(value, 6).ok_or_else(bad)?),
                _ => return Err(bad()),
            };
            if flag == '!' || op == "!=" {
                rule.exclude.push(c)
            } else if flag == '?' {
                rule.prefer.push(c)
            } else {
                rule.require.push(c)
            }
        }
        rule.take = quantity.unwrap_or_default();
        Ok(rule)
    }
}

fn decimal(s: &str, places: usize) -> Option<u64> {
    let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
    if frac.len() > places
        || !s.bytes().all(|b| b == b'.' || b.is_ascii_digit())
        || whole.is_empty()
        || s.ends_with('.')
    {
        return None;
    }
    format!("{whole}{frac:0<places$}").parse().ok()
}

pub(super) fn role(name: &str) -> Option<Role> {
    match name.trim().to_ascii_lowercase().as_str() {
        "main" | "主声" | "原声" => Some(Role::Main),
        "dub" | "dubbing" | "配音" => Some(Role::Dub),
        "commentary" | "解说" => Some(Role::Commentary),
        "description"
        | "audio description"
        | "public.accessibility.describes-video"
        | "口述影像" => Some(Role::Description),
        "forced" | "forced-subtitle" | "forced_subtitle" | "强制字幕" => Some(Role::Forced),
        _ => None,
    }
}

impl Display for Compare {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Eq => "=",
            Self::Ge => ">=",
            Self::Gt => ">",
        })
    }
}

impl Display for Condition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(s) => write!(f, "id={}", s.join("|")),
            Self::Index(i) => write!(f, "index={i}"),
            Self::Name(s) => write!(f, "name={}", s.join("|")),
            Self::Language(s) => write!(f, "lang={}", s.join("|")),
            Self::Codec(s) => write!(f, "codec={}", s.join("|")),
            Self::Role(s) => write!(
                f,
                "role={}",
                s.iter()
                    .map(|r| format!("{r:?}").to_ascii_lowercase())
                    .collect::<Vec<_>>()
                    .join("|")
            ),
            Self::Resolution(w, h) => write!(f, "resolution={w}x{h}"),
            Self::Width(c, n) => write!(f, "width{c}{n}"),
            Self::Height(c, n) => write!(f, "height{c}{n}"),
            Self::Channels(c, n) => write!(f, "channels{c}{n}"),
            Self::FrameRate(c, n) => write!(f, "fps{c}{}.{:03}", n / 1000, n % 1000),
            Self::Bandwidth(c, n) => write!(f, "bitrate{c}{n}"),
            Self::Duration(c, n) => write!(f, "duration{c}{}.{:06}", n / 1000000, n % 1000000),
        }
    }
}
