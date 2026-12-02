//! The XML inside office files as a flat stream of opens, closes and text, by local name (`w:p` is `p`): what the
//! format readers in [`super::office`] and [`super::odf`] walk. Tolerant: mismatched end tags are let through, an
//! unknown entity keeps its raw text.

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

pub enum Ev {
    /// An element opens; `empty` for `<x/>`, which gets no [`Ev::Close`]. Attributes keep their full names.
    Open {
        name: Vec<u8>,
        attrs: Vec<(Vec<u8>, String)>,
        empty: bool,
    },
    Close(Vec<u8>),
    Text(String),
}

impl Ev {
    /// An attribute of an [`Ev::Open`], by local name (`r:id` is `id`).
    pub fn attr(&self, local: &[u8]) -> Option<&str> {
        self.find(|k| k.rsplit(|&b| b == b':').next() == Some(local))
    }

    /// A relationship id: `r:id`, whatever the prefix, not a plain `id` beside it (`<p:sldId id="256" r:id="rId2"/>`).
    pub fn relationship(&self) -> Option<&str> {
        self.find(|k| k.ends_with(b":id"))
    }

    fn find(&self, mut key: impl FnMut(&[u8]) -> bool) -> Option<&str> {
        match self {
            Ev::Open { attrs, .. } => attrs.iter().find(|(k, _)| key(k)).map(|(_, v)| v.as_str()),
            _ => None,
        }
    }
}

fn open(e: &BytesStart, empty: bool) -> Ev {
    let attrs =
        e.attributes().flatten().map(|a| (a.key.as_ref().to_vec(), unescape(&String::from_utf8_lossy(&a.value)))).collect();
    Ev::Open { name: e.local_name().as_ref().to_vec(), attrs, empty }
}

/// XML's five entities and character references; anything else (an HTML `&nbsp;` in a hand-made file) stays as
/// written, where quick-xml's own unescape would fail the whole text.
fn unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.as_bytes()[..rest.len().min(12)].iter().position(|&b| b == b';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..end];
        let ch = match name {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => name
                .strip_prefix("#x")
                .or_else(|| name.strip_prefix("#X"))
                .map(|hex| u32::from_str_radix(hex, 16))
                .or_else(|| name.strip_prefix('#').map(str::parse::<u32>))
                .and_then(Result::ok)
                .and_then(char::from_u32)
                .filter(|&c| c != '\0'),
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Calls `f` for each event of `xml` (named `part` in errors) until the end, or until `f` says stop (false).
pub fn walk(xml: &str, part: &str, mut f: impl FnMut(Ev) -> bool) -> Result<(), String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_end_names = false;
    loop {
        let ev = match reader.read_event().map_err(|e| format!("{part} inside it isn't valid XML ({e}); is the file damaged?"))? {
            Event::Start(e) => open(&e, false),
            Event::Empty(e) => open(&e, true),
            Event::End(e) => Ev::Close(e.local_name().as_ref().to_vec()),
            Event::Text(t) => Ev::Text(unescape(&String::from_utf8_lossy(&t))),
            Event::CData(t) => Ev::Text(String::from_utf8_lossy(&t).into_owned()),
            Event::Eof => return Ok(()),
            _ => continue,
        };
        if !f(ev) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_by_local_name_with_entities_resolved() {
        let mut seen = Vec::new();
        walk(r#"<w:p a:x="1 &amp; 2"><w:t>a &lt; b &nbsp;&#65;&#x42;</w:t><w:br/></w:p>"#, "x.xml", |ev| {
            seen.push(match &ev {
                Ev::Open { name, empty, .. } => format!("open {} {empty} {:?}", String::from_utf8_lossy(name), ev.attr(b"x")),
                Ev::Close(name) => format!("close {}", String::from_utf8_lossy(name)),
                Ev::Text(t) => format!("text {t}"),
            });
            true
        })
        .unwrap();
        assert_eq!(
            seen,
            [
                "open p false Some(\"1 & 2\")",
                "open t false None",
                "text a < b &nbsp;AB", // an unknown entity stays as written
                "close t",
                "open br true None",
                "close p"
            ]
        );
        assert!(walk("<a><b", "x.xml", |_| true).unwrap_err().contains("x.xml inside it isn't valid XML"));
        assert_eq!(unescape("é&amp;é&;&#0;&#xZZ;&"), "é&é&;&#0;&#xZZ;&");
    }
}
