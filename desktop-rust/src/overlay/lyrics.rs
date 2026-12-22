//! Lyrics timeline: turns the backend's lines into drawable, individually timed tokens.

use serde::Deserialize;

#[derive(Deserialize)]
struct RawWord {
    text: String,
    start: f64,
    end: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLine {
    time: f64,
    end_time: f64,
    text: String,
    words: Option<Vec<RawWord>>,
    #[serde(default)]
    sub: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub text: String,
    pub start: f64,
    pub end: f64,
    /// Attached to the previous token (no space in between), e.g. CJK characters.
    pub glue: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub start: f64,
    pub end: f64,
    /// When the line moves in: `LEAD` early, but never while the line before is still being sung.
    pub show: f64,
    /// Empty for instrumental passages, which are drawn as breathing dots.
    pub tokens: Vec<Token>,
    /// Translation or romanization shown below the line while it is sung.
    pub sub: String,
}

impl Line {
    pub fn is_break(&self) -> bool {
        self.tokens.is_empty()
    }

    /// `lead` is at most `LEAD`: styles with less motion need less of a head start.
    pub fn shows_at(&self, lead: f64) -> f64 {
        (self.show + LEAD - lead).min(self.start)
    }
}

/// Instrumental passages shorter than this are not worth announcing.
const MIN_BREAK: f64 = 6.0;

/// Lines start moving this early, so they have arrived when the vocal starts.
pub const LEAD: f64 = 0.24;

pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x2E80..=0x303F | 0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF)
}

/// Chinese/Japanese text has no spaces: split it per character so it can wrap and highlight smoothly.
fn push_word(out: &mut Vec<Token>, text: &str, start: f64, end: f64) {
    let mut parts: Vec<String> = Vec::new();
    let mut prev_cjk = true;
    for c in text.chars() {
        let cjk = is_cjk(c);
        let closing = "、。，．！？」』）】…ー".contains(c);
        match parts.last_mut() {
            Some(p) if (!cjk && !prev_cjk) || closing => p.push(c),
            _ => parts.push(c.to_string()),
        }
        prev_cjk = cjk;
    }
    let n = parts.len().max(1) as f64;
    for (i, p) in parts.into_iter().enumerate() {
        out.push(Token {
            text: p,
            start: start + (end - start) * i as f64 / n,
            end: start + (end - start) * (i + 1) as f64 / n,
            glue: i > 0,
        });
    }
}

/// Line-synced lyrics carry no word timing: spread the words over a natural singing pace.
fn estimate_words(text: &str, start: f64, end: f64) -> Vec<Token> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let chars = text.chars().count() as f64;
    let gap = (end - start).max(0.8);
    let dur = (words.len() as f64 * 0.34 + chars * 0.032).max(1.0).min(gap - 0.08).max(0.6);
    let weight = |w: &str| w.chars().count() as f64 + 1.5;
    let total: f64 = words.iter().map(|w| weight(w)).sum();
    let mut out = Vec::new();
    let mut acc = 0.0;
    for w in words {
        let s = start + dur * acc / total;
        acc += weight(w);
        push_word(&mut out, w, s, start + dur * acc / total);
    }
    out
}

pub fn parse(json: &[u8]) -> Vec<Line> {
    let raw: Vec<RawLine> = serde_json::from_slice(json).unwrap_or_default();
    let mut out: Vec<Line> = Vec::with_capacity(raw.len() + 4);
    let mut busy_until = f64::MIN;
    for (i, r) in raw.iter().enumerate() {
        let next = raw.get(i + 1).map(|n| n.time);
        let blank = r.text.chars().all(|c| !c.is_alphanumeric());
        let mut tokens = Vec::new();
        if !blank {
            match &r.words {
                Some(ws) if !ws.is_empty() => {
                    for w in ws {
                        let first = tokens.len();
                        push_word(&mut tokens, w.text.trim(), w.start, w.end.max(w.start + 0.05));
                        // Timed syllables of Chinese/Japanese words are not separated by real spaces.
                        let cjk = |t: Option<&Token>, last: bool| {
                            t.and_then(|t| if last { t.text.chars().last() } else { t.text.chars().next() }).is_some_and(is_cjk)
                        };
                        if first > 0 && cjk(tokens.get(first - 1), true) && cjk(tokens.get(first), false) {
                            tokens[first].glue = true;
                        }
                    }
                }
                _ => tokens = estimate_words(&r.text, r.time, next.unwrap_or(r.end_time)),
            }
        }
        let sung_until = tokens.last().map_or(r.time, |t| t.end);
        let timed = r.words.as_ref().is_some_and(|w| !w.is_empty());

        if i == 0 && r.time > 2.5 {
            out.push(Line { start: f64::MIN, end: r.time, show: f64::MIN, tokens: Vec::new(), sub: String::new() });
        }
        let show = (r.time - LEAD).max(busy_until.min(r.time)).max(out.last().map_or(f64::MIN, |l: &Line| l.show));
        busy_until = if timed { sung_until } else { f64::MIN };
        out.push(Line { start: r.time, end: r.end_time, show, tokens, sub: r.sub.clone() });
        if let Some(n) = next {
            if !blank && timed && n - sung_until > MIN_BREAK {
                if let Some(l) = out.last_mut() {
                    l.end = l.end.min(sung_until + 0.5);
                }
                out.push(Line { start: sung_until + 0.5, end: n, show: sung_until + 0.5, tokens: Vec::new(), sub: String::new() });
            }
        }
    }
    out
}

/// Index of the line being sung at `t` (the first line before the song starts).
pub fn line_at(lines: &[Line], t: f64, lead: f64) -> usize {
    lines.partition_point(|l| l.shows_at(lead) <= t).saturating_sub(1)
}

/// An earlier line that is still being sung while `idx` is active (duets, overlapping vocals).
pub fn duet_at(lines: &[Line], idx: usize, t: f64) -> Option<usize> {
    let from = idx.saturating_sub(3);
    (from..idx).rev().find(|&i| !lines[i].is_break() && t < lines[i].end - 0.15 && lines[i].end > lines[idx].start + 0.6)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_and_breaks() {
        let l = parse(br#"[{"time":10,"endTime":14,"text":"hello big world","words":null},
            {"time":14,"endTime":20,"text":"x y","words":[{"text":"x","start":14,"end":14.5},{"text":"y","start":14.5,"end":15}]},
            {"time":30,"endTime":35,"text":"\u266a","words":null}]"#);
        assert_eq!(l.len(), 5, "intro + 2 lines + break + blank: {l:#?}");
        assert!(l[0].is_break() && l[3].is_break() && l[4].is_break());
        assert_eq!(l[1].tokens.len(), 3);
        assert!(l[1].tokens.windows(2).all(|w| w[0].end <= w[1].start + 1e-9));
        assert!(l[1].tokens[2].end <= 14.0);
        assert_eq!(line_at(&l, 0.0, 0.0), 0);
        assert_eq!(line_at(&l, 10.0, 0.0), 1);
        assert_eq!(line_at(&l, 25.0, 0.0), 3);
        assert_eq!(line_at(&l, 9.8, LEAD), 1, "moves in early");
        assert_eq!(line_at(&l, 9.8, 0.04), 0);
    }

    #[test]
    fn cjk_splits_per_character() {
        let l = parse(r#"[{"time":0,"endTime":4,"text":"君の名は。 love","words":null}]"#.as_bytes());
        let t: Vec<_> = l[0].tokens.iter().map(|t| (t.text.as_str(), t.glue)).collect();
        assert_eq!(t, [("君", false), ("の", true), ("名", true), ("は。", true), ("love", false)]);
    }

    #[test]
    fn timed_cjk_syllables_are_joined() {
        let l = parse(r#"[{"time":0,"endTime":4,"text":"抱き しめ ok","words":[{"text":"抱き","start":0,"end":1},{"text":"しめ","start":1,"end":2},{"text":"ok","start":2,"end":3}]}]"#.as_bytes());
        let g: Vec<_> = l[0].tokens.iter().map(|t| t.glue).collect();
        assert_eq!(g, [false, true, true, true, false]);
    }

    #[test]
    fn duets_only_when_really_overlapping() {
        let j = br#"[{"time":0,"endTime":6,"text":"a","words":null},{"time":3,"endTime":7,"text":"b","words":null},{"time":7,"endTime":9,"text":"c","words":null}]"#;
        let l = parse(j);
        assert_eq!(duet_at(&l, 1, 4.0), Some(0));
        assert_eq!(duet_at(&l, 2, 7.5), None);
    }

    #[test]
    fn a_line_waits_until_the_one_before_is_sung() {
        let l = parse(br#"[{"time":0,"endTime":4,"text":"a b","words":[{"text":"a","start":0,"end":2},{"text":"b","start":2,"end":3.9}]},
            {"time":4,"endTime":8,"text":"c","words":null},{"time":8,"endTime":9,"text":"d","words":null}]"#);
        assert_eq!(line_at(&l, 3.85, LEAD), 0);
        assert_eq!(line_at(&l, 3.91, LEAD), 1);
        assert_eq!(line_at(&l, 7.8, LEAD), 2);
        assert!(l.windows(2).all(|w| w[0].show <= w[1].show));
    }

    #[test]
    fn bad_json_is_empty() {
        assert!(parse(b"nope").is_empty());
    }
}
