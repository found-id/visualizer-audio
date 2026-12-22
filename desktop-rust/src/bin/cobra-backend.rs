#![windows_subsystem = "windows"]

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const LYRICS_CACHE_MAX: usize = 100;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn enc(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

fn find_workspace_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent();
        for _ in 0..5 {
            if let Some(dir) = cur {
                if dir.join("index.html").exists() && dir.join("app.js").exists() {
                    return dir.to_path_buf();
                }
                cur = dir.parent();
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn find_exe(workspace: &Path, name: &str) -> Option<PathBuf> {
    let candidates = [
        workspace.join("desktop-rust").join("target").join("release").join(name),
        workspace.join("bin").join(name),
        workspace.join(name),
    ];
    candidates.into_iter().find(|p| p.exists())
}

#[cfg(target_os = "windows")]
mod win_focus {
    type Hwnd = isize;
    type Bool = i32;

    #[link(name = "user32")]
    extern "system" {
        fn EnumWindows(cb: extern "system" fn(Hwnd, isize) -> Bool, lparam: isize) -> Bool;
        fn IsWindowVisible(hwnd: Hwnd) -> Bool;
        fn IsIconic(hwnd: Hwnd) -> Bool;
        fn GetWindowTextW(hwnd: Hwnd, buf: *mut u16, max_count: i32) -> i32;
        fn ShowWindow(hwnd: Hwnd, cmd: i32) -> Bool;
        fn SetForegroundWindow(hwnd: Hwnd) -> Bool;
        fn keybd_event(vk: u8, scan: u8, flags: u32, extra: usize);
    }

    extern "system" fn enum_cb(hwnd: Hwnd, lparam: isize) -> Bool {
        unsafe {
            if IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut buf = [0u16; 256];
            let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
            if len > 0 {
                let title = String::from_utf16_lossy(&buf[..len as usize]);
                if title == "Cobra Audio" || title.starts_with("Cobra Audio -") {
                    let out_ptr = lparam as *mut Hwnd;
                    *out_ptr = hwnd;
                    return 0;
                }
            }
            1
        }
    }

    pub fn focus_existing_studio() -> bool {
        let mut found: Hwnd = 0;
        unsafe {
            EnumWindows(enum_cb, (&mut found as *mut Hwnd) as isize);
            if found != 0 {
                let cmd = if IsIconic(found) != 0 { 9 } else { 5 };
                ShowWindow(found, cmd);
                keybd_event(0x12, 0, 0, 0);
                SetForegroundWindow(found);
                keybd_event(0x12, 0, 2, 0);
                return true;
            }
        }
        false
    }
}

#[cfg(not(target_os = "windows"))]
mod win_focus {
    pub fn focus_existing_studio() -> bool {
        false
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SessionInfo {
    #[serde(default)]
    app_id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaState {
    #[serde(default)]
    active: bool,
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: String,
    #[serde(default)]
    album: String,
    #[serde(default)]
    source_app: String,
    #[serde(default = "default_stopped")]
    status: String,
    #[serde(default)]
    position: f64,
    #[serde(default)]
    duration: f64,
    #[serde(default)]
    track_key: String,
    #[serde(default)]
    cover_version: u64,
    #[serde(default)]
    cover: String,
    #[serde(default)]
    has_cover: bool,
    #[serde(default)]
    sessions: Vec<SessionInfo>,
    #[serde(skip)]
    updated_at_ms: u64,
}

fn default_stopped() -> String {
    "Stopped".to_string()
}

impl Default for MediaState {
    fn default() -> Self {
        Self {
            active: false,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            source_app: String::new(),
            status: default_stopped(),
            position: 0.0,
            duration: 0.0,
            track_key: String::new(),
            cover_version: 0,
            cover: String::new(),
            has_cover: false,
            sessions: Vec::new(),
            updated_at_ms: now_ms(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct OverlayConfig {
    pos: String,
    bar_width: f64,
    scale: f64,
    opacity: f64,
    show_prev_next: bool,
    dof_blur: bool,
    lyrics_style: String,
    anim_style: String,
    click_through: bool,
    click_through_hotkey: String,
    show_bg: bool,
    glass_effect: bool,
    real_blur: bool,
    blur_radius: f64,
    bar_radius: f64,
    bg_color: String,
    bg_opacity: f64,
    show_outline: bool,
    outline_color: String,
    text_color: String,
    active_color: String,
    text_shadow: bool,
    shadow_strength: f64,
    text_glow: bool,
    text_outline: bool,
    show_spectrum: bool,
    spectrum_style: String,
    spectrum_bars: i32,
    spectrum_gain: f64,
    spectrum_color: String,
    lyrics_bg: bool,
    lyrics_bg_mode: String,
    lyrics_bg_opacity: f64,
    show_controls: bool,
    auto_hide_bar: bool,
    show_progress: bool,
    max_fps: u32,
    blur_fps: u32,
    blur_quality: String,
    reset_pos_token: u64,
    trans_mode: String,
    trans_lang: String,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            pos: "top".into(),
            bar_width: 460.0,
            scale: 1.15,
            opacity: 0.95,
            show_prev_next: true,
            dof_blur: true,
            lyrics_style: "cinema".into(),
            anim_style: "apple".into(),
            click_through: false,
            click_through_hotkey: "Alt+T".into(),
            show_bg: true,
            glass_effect: true,
            real_blur: true,
            blur_radius: 10.0,
            bar_radius: 16.0,
            bg_color: "#0f1014".into(),
            bg_opacity: 0.68,
            show_outline: true,
            outline_color: "#ffffff".into(),
            text_color: "#ffffff".into(),
            active_color: "#7dd3fc".into(),
            text_shadow: true,
            shadow_strength: 0.65,
            text_glow: false,
            text_outline: false,
            show_spectrum: true,
            spectrum_style: "pill".into(),
            spectrum_bars: 7,
            spectrum_gain: 1.35,
            spectrum_color: "#ffffff".into(),
            lyrics_bg: false,
            lyrics_bg_mode: "feather".into(),
            lyrics_bg_opacity: 0.45,
            show_controls: true,
            auto_hide_bar: false,
            show_progress: true,
            max_fps: 60,
            blur_fps: 60,
            blur_quality: "standard".into(),
            reset_pos_token: 0,
            trans_mode: "off".into(),
            trans_lang: "id".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LyricWord {
    text: String,
    start: f64,
    end: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LyricLine {
    time: f64,
    end_time: f64,
    text: String,
    words: Option<Vec<LyricWord>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LyricsCandidate {
    source: String,
    format: String,
    track_name: String,
    artist_name: String,
    duration: f64,
    synced: bool,
    rich_sync: bool,
    synced_lyrics: String,
    #[serde(default)]
    ttml_lyrics: String,
    parsed_lines: Option<Vec<LyricLine>>,
    plain_lyrics: String,
    #[serde(default)]
    score: i32,
}

/// Lyrics shown by the overlay. `version` changes whenever `lines` does, so the overlay downloads
/// them once per song and animates from its own clock.
#[derive(Default)]
struct ServerLyricsState {
    track_key: String,
    fetching: bool,
    /// Song length the search was made with. Players often report it a moment after the title.
    duration: f64,
    /// Studio sent these lyrics: they are what the user sees there, so nothing replaces them.
    from_studio: bool,
    version: u64,
    lines: Arc<Vec<LyricLine>>,
    offset_sec: f64,
    /// Language of `romanized`/`translated`, or of the request in flight.
    trans_lang: String,
    romanized: Vec<String>,
    translated: Vec<String>,
}

struct LyricsCache {
    map: HashMap<String, Value>,
    order: VecDeque<String>,
}

impl LyricsCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }
    fn get(&self, key: &str) -> Option<Value> {
        self.map.get(key).cloned()
    }
    fn insert(&mut self, key: String, val: Value) {
        if self.map.contains_key(&key) {
            self.order.retain(|k| k != &key);
        }
        self.map.insert(key.clone(), val);
        self.order.push_back(key);
        while self.order.len() > LYRICS_CACHE_MAX {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }
}

/// Where song info can come from. `publish_media` picks one of them for everybody else.
#[derive(Default)]
struct MediaSources {
    /// Windows media session (smtc-worker.ps1).
    smtc: MediaState,
    /// Music tab reported by the browser extension. Works in browsers that do not talk to Windows.
    ext: MediaState,
    ext_tab: (String, i64),
    /// Cover of the extension's song: (image address, data URI once loaded).
    ext_art: (String, String),
    /// Button presses waiting for the extension.
    ext_cmds: Vec<(String, i64, String)>,
    /// Cover found online for a song that came without one: (track key, data URI).
    found_cover: (String, String),
    /// Current track without cover, and since when.
    bare_since: (String, u64),
}

struct AppState {
    workspace: PathBuf,
    media: Mutex<MediaState>,
    sources: Mutex<MediaSources>,
    ext_wake: Condvar,
    overlay: Mutex<OverlayConfig>,
    /// Until when a pending next/prev is shown as loading.
    nav_until_ms: AtomicU64,
    server_lyrics: Mutex<ServerLyricsState>,
    lyrics_cache: Mutex<LyricsCache>,
    translation_cache: Mutex<LyricsCache>,
    media_scope: Mutex<String>,
    cached_cover_rgba: Mutex<(u64, Vec<u8>)>,
    last_studio_heartbeat_ms: AtomicU64,
    /// Last request from Studio or the overlay (not the browser extension).
    last_request_ms: AtomicU64,
    audio_hibernated: AtomicBool,
    audio_proc: Mutex<Option<Child>>,
    overlay_proc: Mutex<Option<Child>>,
    smtc_stdin: Mutex<Option<ChildStdin>>,
    ad_active: AtomicBool,
    ad_skippable: AtomicBool,
    ad_skip_requested: AtomicBool,
    ad_updated_ms: AtomicU64,
}

// --- Text & Lyrics Parsing ---

fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_space = true;
    // Unicode aware: Japanese, Korean, Cyrillic... titles must not collapse to an empty string,
    // which made every candidate score the same and picked wrong lyrics.
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_string()
}

fn strip_parens_and_brackets(s: &str, only_noise: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '(' || chars[i] == '[' || chars[i] == '【' {
            let close = match chars[i] {
                '(' => ')',
                '[' => ']',
                _ => '】',
            };
            if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == close) {
                let inner: String = chars[i + 1..i + 1 + rel_end].iter().collect();
                let low = inner.to_ascii_lowercase();
                let is_noise = !only_noise
                    || chars[i] == '【'
                    || [
                        "official", "video", "audio", "lyrics", "lyric", "mv", "m/v", "hd", "4k",
                        "hq", "visualizer", "sub", "eng", "indo", "live", "prod", "ft.", "feat",
                        "featuring", "explicit", "clean", "radio edit",
                    ]
                    .iter()
                    .any(|kw| low.contains(kw));
                if is_noise {
                    out.push(' ');
                    i += rel_end + 2;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn strip_track_noise(input: &str) -> String {
    let base = input.split('|').next().unwrap_or(input);
    let mut s = strip_parens_and_brackets(base, true);
    for pat in [" - Topic", " - topic"] {
        if s.ends_with(pat) {
            s.truncate(s.len() - pat.len());
        }
    }
    for kw in [
        "slowed + reverb",
        "slowed+reverb",
        "slowed",
        "reverbed",
        "sped up",
        "nightcore",
        "tiktok version",
        "bass boosted",
        "8d audio",
    ] {
        if let Some(pos) = s.to_ascii_lowercase().find(kw) {
            s.replace_range(pos..pos + kw.len(), " ");
        }
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct TrackMeta {
    clean_title: String,
    clean_artist: String,
    clean_album: String,
    want_slowed: bool,
    want_sped_up: bool,
    want_nightcore: bool,
    want_remix: bool,
    want_acoustic: bool,
    want_instrumental: bool,
}

fn parse_track_metadata(raw_title: &str, raw_artist: &str, raw_album: &str) -> TrackMeta {
    let mut clean_title = strip_track_noise(raw_title);
    let mut clean_artist = raw_artist.trim().to_string();
    for suffix in ["- Topic", "- topic", "VEVO", "vevo", "Official", "official"] {
        if clean_artist.ends_with(suffix) {
            clean_artist.truncate(clean_artist.len() - suffix.len());
            clean_artist = clean_artist.trim().to_string();
        }
    }

    if let Some(pos) = clean_title.find(" - ") {
        let maybe_artist = clean_title[..pos].trim();
        let maybe_title = clean_title[pos + 3..].trim();
        let artist_norm = normalize_text(&clean_artist);
        let maybe_artist_norm = normalize_text(maybe_artist);
        if (artist_norm.is_empty()
            || artist_norm == "youtube"
            || artist_norm == "youtube music"
            || artist_norm == "brave"
            || artist_norm == "chrome"
            || artist_norm.contains(&maybe_artist_norm)
            || maybe_artist_norm.contains(&artist_norm))
            && maybe_title.chars().count() >= 2
        {
            clean_artist = maybe_artist.to_string();
            clean_title = maybe_title.to_string();
        }
    }

    clean_title = strip_parens_and_brackets(&clean_title, false)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if clean_title.is_empty() {
        clean_title = raw_title.trim().to_string();
    }

    let low = raw_title.to_ascii_lowercase();
    TrackMeta {
        clean_title,
        clean_artist,
        clean_album: strip_track_noise(raw_album),
        want_slowed: low.contains("slowed"),
        want_sped_up: low.contains("sped up"),
        want_nightcore: low.contains("nightcore"),
        want_remix: low.contains("remix"),
        want_acoustic: low.contains("acoustic"),
        want_instrumental: low.contains("instrumental"),
    }
}

fn token_similarity(a: &str, b: &str) -> f64 {
    let na = normalize_text(a);
    let nb = normalize_text(b);
    if na.is_empty() || nb.is_empty() {
        return 0.0;
    }
    if na == nb {
        return 1.0;
    }
    if na.contains(&nb) || nb.contains(&na) {
        return 0.85;
    }
    let ta: HashSet<&str> = na.split_whitespace().collect();
    let tb: HashSet<&str> = nb.split_whitespace().collect();
    let inter = ta.iter().filter(|w| tb.contains(*w)).count();
    inter as f64 / ta.len().max(tb.len()).max(1) as f64
}

fn parse_lrc_time(mm: &str, ss: &str, frac: &str) -> Option<f64> {
    let m: f64 = mm.parse().ok()?;
    let s: f64 = ss.parse().ok()?;
    let ms = if frac.is_empty() {
        0.0
    } else {
        let mut f = frac.to_string();
        while f.len() < 3 {
            f.push('0');
        }
        f[..3].parse::<f64>().unwrap_or(0.0) / 1000.0
    };
    Some(m * 60.0 + s + ms)
}

fn parse_timestamp_sec(ts: &str) -> f64 {
    let s = ts.trim();
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() == 3 {
        let h = parts[0].parse::<f64>().unwrap_or(0.0);
        let m = parts[1].parse::<f64>().unwrap_or(0.0);
        let sec = parts[2].parse::<f64>().unwrap_or(0.0);
        return h * 3600.0 + m * 60.0 + sec;
    }
    if parts.len() == 2 {
        let m = parts[0].parse::<f64>().unwrap_or(0.0);
        let sec = parts[1].parse::<f64>().unwrap_or(0.0);
        return m * 60.0 + sec;
    }
    if let Some(v) = s.strip_suffix("ms") {
        return v.parse::<f64>().unwrap_or(0.0) / 1000.0;
    }
    if let Some(v) = s.strip_suffix('s') {
        return v.parse::<f64>().unwrap_or(0.0);
    }
    s.parse::<f64>().unwrap_or(0.0)
}

fn parse_bracket_tag(s: &str, open: char, close: char) -> Option<(f64, usize)> {
    if !s.starts_with(open) {
        return None;
    }
    let end = s.find(close)?;
    let inner = &s[1..end];
    let colon = inner.find(':')?;
    let mm = &inner[..colon];
    let rest = &inner[colon + 1..];
    if mm.is_empty() || mm.len() > 2 || !mm.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (ss, frac) = if let Some(dot) = rest.find(|c| c == '.' || c == ':') {
        (&rest[..dot], &rest[dot + 1..])
    } else {
        (rest, "")
    };
    if ss.len() != 2 || !ss.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !frac.is_empty() && (frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let t = parse_lrc_time(mm, ss, frac)?;
    Some((t, end + 1))
}

fn parse_enhanced_lrc_to_lines(lrc_text: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    for raw_line in lrc_text.lines() {
        let mut s = raw_line.trim();
        let mut line_times = Vec::new();
        while !s.is_empty() {
            if let Some((t, len)) = parse_bracket_tag(s, '[', ']') {
                line_times.push(t);
                s = s[len..].trim_start();
            } else {
                break;
            }
        }
        if line_times.is_empty() {
            continue;
        }

        // Parse optional <mm:ss.xx> word-sync tags
        let mut words: Vec<LyricWord> = Vec::new();
        let mut idx = 0;
        let bytes = s.as_bytes();
        let mut raw_word_spans: Vec<(f64, String)> = Vec::new();
        while idx < bytes.len() {
            if bytes[idx] == b'<' {
                if let Some((wt, len)) = parse_bracket_tag(&s[idx..], '<', '>') {
                    let after = &s[idx + len..];
                    let next_tag = after.find('<').unwrap_or(after.len());
                    let w_text = after[..next_tag].trim().to_string();
                    raw_word_spans.push((wt, w_text));
                    idx += len + next_tag;
                    continue;
                }
            }
            idx += 1;
        }
        for i in 0..raw_word_spans.len() {
            let (ws, ref w_text) = raw_word_spans[i];
            if w_text.is_empty() {
                continue;
            }
            let next_ws = if i + 1 < raw_word_spans.len() {
                raw_word_spans[i + 1].0
            } else {
                ws + (w_text.chars().count() as f64 * 0.06).max(0.25)
            };
            words.push(LyricWord {
                text: w_text.clone(),
                start: ws,
                end: next_ws.max(ws + 0.08),
            });
        }

        let clean_text = if !words.is_empty() {
            words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ")
        } else if s.is_empty() {
            "♪".to_string()
        } else {
            s.to_string()
        };

        for t in line_times {
            lines.push(LyricLine {
                time: t,
                end_time: t + 5.0,
                text: clean_text.clone(),
                words: if words.is_empty() { None } else { Some(words.clone()) },
            });
        }
    }
    lines.sort_by(|a, b| a.time.partial_cmp(&b.time).unwrap_or(std::cmp::Ordering::Equal));
    for i in 0..lines.len() {
        let next_t = if i + 1 < lines.len() {
            lines[i + 1].time
        } else {
            lines[i].time + 5.0
        };
        lines[i].end_time = next_t.max(lines[i].time + 0.4);
    }
    lines
}

fn decode_xml_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn strip_xml_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        if ch == '<' {
            in_tag = true;
        } else if ch == '>' {
            in_tag = false;
            out.push(' ');
        } else if !in_tag {
            out.push(ch);
        }
    }
    out
}

fn extract_attr(attrs: &str, name: &str) -> Option<String> {
    let pat = format!("{}=\"", name);
    let pos = attrs.find(&pat)?;
    let rest = &attrs[pos + pat.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// Collects the timed spans of one line. Background vocals and translations are skipped including
/// their nested spans, and syllables ("beau" + "ti" + "ful") are joined back into one word.
fn parse_ttml_words(inner: &str) -> Vec<LyricWord> {
    let mut words: Vec<LyricWord> = Vec::new();
    let mut skip_depth = 0usize;
    let mut stack: Vec<Option<(f64, Option<f64>)>> = Vec::new();
    let mut gap = true;
    let mut any_space = false;
    let mut glued: Vec<bool> = Vec::new();
    let mut rest = inner;
    while !rest.is_empty() {
        if let Some(tag_body) = rest.strip_prefix('<') {
            let Some(gt) = tag_body.find('>') else { break };
            let tag = &tag_body[..gt];
            rest = &tag_body[gt + 1..];
            if tag.starts_with("/span") {
                if skip_depth > 0 {
                    skip_depth -= 1;
                } else {
                    stack.pop();
                }
            } else if tag.starts_with("span") && !tag.ends_with('/') {
                if skip_depth > 0 || ["x-bg", "x-translation", "x-roman"].iter().any(|r| tag.contains(r)) {
                    skip_depth += 1;
                } else {
                    let begin = extract_attr(tag, "begin").map(|b| parse_timestamp_sec(&b));
                    stack.push(begin.map(|b| (b, extract_attr(tag, "end").map(|e| parse_timestamp_sec(&e)))));
                }
            } else if tag.starts_with("br") {
                gap = true;
            }
            continue;
        }
        let end = rest.find('<').unwrap_or(rest.len());
        let raw = decode_xml_entities(&rest[..end]);
        rest = &rest[end..];
        if skip_depth > 0 {
            continue;
        }
        let text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() {
            gap |= !raw.is_empty();
            any_space |= !raw.is_empty() && !words.is_empty();
            continue;
        }
        if let Some(Some((ws, we))) = stack.last() {
            let lead = raw.starts_with(char::is_whitespace);
            any_space |= lead && !words.is_empty();
            glued.push(!gap && !lead && !words.is_empty());
            words.push(LyricWord { text, start: *ws, end: we.unwrap_or(ws + 0.35).max(ws + 0.08) });
            gap = raw.ends_with(char::is_whitespace);
            any_space |= gap;
        }
    }
    // Files without any whitespace at all use one span per word, not per syllable.
    if !any_space {
        return words;
    }
    let mut out: Vec<LyricWord> = Vec::with_capacity(words.len());
    for (w, g) in words.into_iter().zip(glued) {
        match out.last_mut() {
            Some(l) if g => {
                l.text.push_str(&w.text);
                l.end = l.end.max(w.end);
            }
            _ => out.push(w),
        }
    }
    out
}

fn parse_ttml_to_lines(ttml: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel_p) = ttml[search_from..].find("<p") {
        let p_start = search_from + rel_p;
        let Some(rel_gt) = ttml[p_start..].find('>') else {
            break;
        };
        let attrs = &ttml[p_start + 2..p_start + rel_gt];
        let body_start = p_start + rel_gt + 1;
        let Some(rel_end) = ttml[body_start..].find("</p>") else {
            break;
        };
        let inner = &ttml[body_start..body_start + rel_end];
        search_from = body_start + rel_end + 4;

        let Some(begin_s) = extract_attr(attrs, "begin") else {
            continue;
        };
        let start_time = parse_timestamp_sec(&begin_s);
        let end_time = extract_attr(attrs, "end")
            .map(|e| parse_timestamp_sec(&e))
            .unwrap_or(start_time + 4.0);

        let words = parse_ttml_words(inner);

        let text = if !words.is_empty() {
            words.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ")
        } else {
            decode_xml_entities(&strip_xml_tags(inner))
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        if !text.is_empty() {
            lines.push(LyricLine {
                time: start_time,
                end_time: end_time.max(start_time + 0.4),
                text,
                words: if words.is_empty() { None } else { Some(words) },
            });
        }
    }
    lines.sort_by(|a, b| a.time.partial_cmp(&b.time).unwrap_or(std::cmp::Ordering::Equal));
    lines
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut val = 0u32;
    let mut bits = -8i32;
    for b in input.bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let d = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32;
        val = (val << 6) + d;
        bits += 6;
        if bits >= 0 {
            out.push(((val >> bits) & 0xFF) as u8);
            bits -= 8;
        }
    }
    Some(out)
}

fn encode_base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let v = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i > c.len() { '=' } else { ABC[(v >> (18 - 6 * i) & 63) as usize] as char });
        }
    }
    out
}

fn score_lyrics_candidate(c: &LyricsCandidate, meta: &TrackMeta, target_dur: f64) -> i32 {
    let mut score = 0.0_f64;
    let title_sim = token_similarity(&c.track_name, &meta.clean_title);
    let artist_sim = if meta.clean_artist.is_empty() {
        0.5
    } else {
        token_similarity(&c.artist_name, &meta.clean_artist)
    };
    score += title_sim * 55.0;
    score += artist_sim * 35.0;
    if c.rich_sync {
        score += 32.0;
    }
    if c.synced {
        score += 45.0;
    }
    match c.source.as_str() {
        "Unison (Better Lyrics)" => score += 18.0,
        "LRCLIB Exact" => score += 14.0,
        "KuGou Legato" => score += 8.0,
        _ => {}
    }
    if target_dur > 0.0 && c.duration > 0.0 {
        let diff = (c.duration - target_dur).abs();
        if diff <= 1.5 {
            score += 35.0;
        } else if diff <= 3.5 {
            score += 24.0;
        } else if diff <= 7.0 {
            score += 10.0;
        } else if diff <= 15.0 {
            score -= 12.0;
        } else {
            score -= (diff * 1.5).min(75.0);
        }
    }
    let cand_lower = format!("{} {}", c.track_name, c.artist_name).to_ascii_lowercase();
    let unwanted = [
        ("karaoke", false),
        ("instrumental", meta.want_instrumental),
        ("cover", false),
        ("tribute", false),
        ("slowed", meta.want_slowed),
        ("sped up", meta.want_sped_up),
        ("nightcore", meta.want_nightcore),
        ("remix", meta.want_remix),
        ("acoustic", meta.want_acoustic),
    ];
    for (kw, wanted) in unwanted {
        if !wanted && cand_lower.contains(kw) {
            score -= 55.0;
        }
    }
    let line_src = if !c.synced_lyrics.is_empty() {
        &c.synced_lyrics
    } else {
        &c.plain_lyrics
    };
    let line_count = line_src.lines().filter(|l| !l.trim().is_empty()).count();
    if line_count < 4 {
        score -= 40.0;
    } else if line_count >= 10 {
        score += 8.0;
    }
    score.round() as i32
}

fn http_get_json(url: &str, extra_headers: &[(&str, &str)], timeout_ms: u64) -> Option<Value> {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    let mut req = AGENT
        .get_or_init(|| ureq::AgentBuilder::new().max_idle_connections_per_host(3).build())
        .get(url)
        .timeout(Duration::from_millis(timeout_ms))
        .set("User-Agent", "CobraAudio/3.0 (https://github.com/found-id/visualizer-audio)")
        .set("Accept", "application/json");
    for (k, v) in extra_headers {
        req = req.set(k, v);
    }
    let resp = req.call().ok()?;
    resp.into_json::<Value>().ok()
}

fn fetch_boidu_better_lyrics(meta: &TrackMeta, target_dur: f64) -> Option<LyricsCandidate> {
    let mut url = format!("https://lyrics-api.boidu.dev/getLyrics?s={}", enc(&meta.clean_title));
    if !meta.clean_artist.is_empty() {
        url.push_str(&format!("&a={}", enc(&meta.clean_artist)));
    }
    if target_dur > 0.0 {
        url.push_str(&format!("&d={}", target_dur.round() as i64));
    }
    let json = http_get_json(&url, &[], 3500)?;
    let ttml = json.get("ttml").and_then(|v| v.as_str())?;
    let lines = parse_ttml_to_lines(ttml);
    if lines.is_empty() {
        return None;
    }
    let has_word = lines.iter().any(|l| l.words.is_some());
    let plain = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
    Some(LyricsCandidate {
        source: "Unison (Better Lyrics)".into(),
        format: "ttml".into(),
        track_name: meta.clean_title.clone(),
        artist_name: meta.clean_artist.clone(),
        duration: target_dur,
        synced: true,
        rich_sync: has_word,
        synced_lyrics: String::new(),
        ttml_lyrics: ttml.to_string(),
        parsed_lines: Some(lines),
        plain_lyrics: plain,
        score: 0,
    })
}

fn fetch_unison(meta: &TrackMeta, target_dur: f64) -> Option<LyricsCandidate> {
    let mut url = format!("https://unison.betterlyrics.org/lyrics?song={}", enc(&meta.clean_title));
    if !meta.clean_artist.is_empty() {
        url.push_str(&format!("&artist={}", enc(&meta.clean_artist)));
    }
    if target_dur > 0.0 {
        url.push_str(&format!("&duration={}", target_dur.round() as i64));
    }
    if !meta.clean_album.is_empty() {
        url.push_str(&format!("&album={}", enc(&meta.clean_album)));
    }
    let json = http_get_json(&url, &[("x-key-id", "cobra-audio-client")], 3500)?;
    let d = json.get("data")?;
    let lyrics = d.get("lyrics")?.as_str()?;
    let fmt = d.get("format").and_then(|v| v.as_str()).unwrap_or("plain");

    if fmt == "ttml" {
        let lines = parse_ttml_to_lines(lyrics);
        if lines.is_empty() {
            return None;
        }
        let has_word = lines.iter().any(|l| l.words.is_some());
        let plain = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
        return Some(LyricsCandidate {
            source: "Unison (Better Lyrics)".into(),
            format: "ttml".into(),
            track_name: meta.clean_title.clone(),
            artist_name: meta.clean_artist.clone(),
            duration: target_dur,
            synced: true,
            rich_sync: has_word,
            synced_lyrics: String::new(),
            ttml_lyrics: lyrics.to_string(),
            parsed_lines: Some(lines),
            plain_lyrics: plain,
            score: 0,
        });
    }
    if fmt == "lrc" {
        let lines = parse_enhanced_lrc_to_lines(lyrics);
        let has_rich = lines.iter().any(|l| l.words.is_some());
        let plain = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
        return Some(LyricsCandidate {
            source: "Unison (Better Lyrics)".into(),
            format: if has_rich { "rich-lrc" } else { "lrc" }.into(),
            track_name: meta.clean_title.clone(),
            artist_name: meta.clean_artist.clone(),
            duration: target_dur,
            synced: !lines.is_empty(),
            rich_sync: has_rich || d.get("syncType").and_then(|v| v.as_str()) == Some("richsync"),
            synced_lyrics: lyrics.to_string(),
            ttml_lyrics: String::new(),
            parsed_lines: Some(lines),
            plain_lyrics: plain,
            score: 0,
        });
    }
    Some(LyricsCandidate {
        source: "Unison (Better Lyrics)".into(),
        format: "plain".into(),
        track_name: meta.clean_title.clone(),
        artist_name: meta.clean_artist.clone(),
        duration: target_dur,
        synced: false,
        rich_sync: false,
        synced_lyrics: String::new(),
        ttml_lyrics: String::new(),
        parsed_lines: None,
        plain_lyrics: lyrics.to_string(),
        score: 0,
    })
}

fn map_lrclib_item(item: &Value, meta: &TrackMeta, is_exact: bool) -> Option<LyricsCandidate> {
    let synced_str = item.get("syncedLyrics").and_then(|v| v.as_str()).unwrap_or("");
    let plain_str = item.get("plainLyrics").and_then(|v| v.as_str()).unwrap_or("");
    if synced_str.is_empty() && plain_str.is_empty() {
        return None;
    }
    let parsed = if synced_str.is_empty() {
        None
    } else {
        Some(parse_enhanced_lrc_to_lines(synced_str))
    };
    let has_rich = parsed
        .as_ref()
        .map(|ls| ls.iter().any(|l| l.words.is_some()))
        .unwrap_or(false);
    Some(LyricsCandidate {
        source: if is_exact { "LRCLIB Exact" } else { "LRCLIB" }.into(),
        format: if has_rich {
            "rich-lrc"
        } else if !synced_str.is_empty() {
            "lrc"
        } else {
            "plain"
        }
        .into(),
        track_name: item
            .get("trackName")
            .and_then(|v| v.as_str())
            .unwrap_or(&meta.clean_title)
            .to_string(),
        artist_name: item
            .get("artistName")
            .and_then(|v| v.as_str())
            .unwrap_or(&meta.clean_artist)
            .to_string(),
        duration: item.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0),
        synced: !synced_str.is_empty(),
        rich_sync: has_rich,
        synced_lyrics: synced_str.to_string(),
        ttml_lyrics: String::new(),
        parsed_lines: parsed,
        plain_lyrics: plain_str.to_string(),
        score: 0,
    })
}

fn fetch_lrclib(meta: &TrackMeta, target_dur: f64) -> Vec<LyricsCandidate> {
    let exact_url = if !meta.clean_title.is_empty() && !meta.clean_artist.is_empty() && target_dur > 0.0 {
        let mut u = format!(
            "https://lrclib.net/api/get?track_name={}&artist_name={}&duration={}",
            enc(&meta.clean_title),
            enc(&meta.clean_artist),
            target_dur.round() as i64
        );
        if !meta.clean_album.is_empty() {
            u.push_str(&format!("&album_name={}", enc(&meta.clean_album)));
        }
        Some(u)
    } else {
        None
    };
    let pair_url = if !meta.clean_title.is_empty() && !meta.clean_artist.is_empty() {
        Some(format!(
            "https://lrclib.net/api/search?track_name={}&artist_name={}",
            enc(&meta.clean_title),
            enc(&meta.clean_artist)
        ))
    } else {
        None
    };
    let q_url = {
        let q = if meta.clean_artist.is_empty() {
            meta.clean_title.clone()
        } else {
            format!("{} {}", meta.clean_artist, meta.clean_title)
        };
        if !q.is_empty() {
            Some(format!("https://lrclib.net/api/search?q={}", enc(&q)))
        } else {
            None
        }
    };

    let (mut exact_res, mut pair_res, mut q_res) = (None, None, None);
    thread::scope(|s| {
        if let Some(ref u) = exact_url {
            s.spawn(|| exact_res = http_get_json(u, &[], 3500));
        }
        if let Some(ref u) = pair_url {
            s.spawn(|| pair_res = http_get_json(u, &[], 3800));
        }
        if let Some(ref u) = q_url {
            s.spawn(|| q_res = http_get_json(u, &[], 3800));
        }
    });

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(v) = exact_res {
        if let Some(c) = map_lrclib_item(&v, meta, true) {
            seen.insert(format!("{}|{}|{}", c.track_name, c.artist_name, c.duration));
            out.push(c);
        }
    }
    for arr_opt in [pair_res, q_res] {
        if let Some(Value::Array(arr)) = arr_opt {
            for item in arr {
                if let Some(c) = map_lrclib_item(&item, meta, false) {
                    let k = format!("{}|{}|{}", c.track_name, c.artist_name, c.duration);
                    if seen.insert(k) {
                        out.push(c);
                    }
                }
            }
        }
    }
    out
}

fn fetch_kugou(meta: &TrackMeta, target_dur: f64) -> Vec<LyricsCandidate> {
    let kw = if meta.clean_artist.is_empty() {
        meta.clean_title.clone()
    } else {
        format!("{} - {}", meta.clean_artist, meta.clean_title)
    };
    let mut url = format!(
        "https://lyrics.kugou.com/search?ver=1&man=yes&client=pc&keyword={}",
        enc(&kw)
    );
    if target_dur > 0.0 {
        url.push_str(&format!("&duration={}", (target_dur * 1000.0).round() as i64));
    }
    let Some(res) = http_get_json(&url, &[], 3500) else {
        return Vec::new();
    };
    let Some(cands) = res.get("candidates").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for c in cands.iter().take(2) {
        let (Some(id), Some(key)) = (
            c.get("id").and_then(|v| v.as_str()),
            c.get("accesskey").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        let dl_url = format!(
            "https://lyrics.kugou.com/download?ver=1&client=pc&id={}&accesskey={}&fmt=lrc&charset=utf8",
            enc(id),
            enc(key)
        );
        if let Some(dl) = http_get_json(&dl_url, &[], 3500) {
            if let Some(b64) = dl.get("content").and_then(|v| v.as_str()) {
                if let Some(bytes) = decode_base64(b64) {
                    if let Ok(lrc_text) = String::from_utf8(bytes) {
                        let lines = parse_enhanced_lrc_to_lines(&lrc_text);
                        if lines.len() >= 3 {
                            let plain = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
                            out.push(LyricsCandidate {
                                source: "KuGou Legato".into(),
                                format: "lrc".into(),
                                track_name: c
                                    .get("song")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(&meta.clean_title)
                                    .to_string(),
                                artist_name: c
                                    .get("singer")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(&meta.clean_artist)
                                    .to_string(),
                                duration: c
                                    .get("duration")
                                    .and_then(|v| v.as_f64())
                                    .map(|d| d / 1000.0)
                                    .unwrap_or(target_dur),
                                synced: true,
                                rich_sync: false,
                                synced_lyrics: lrc_text,
                                ttml_lyrics: String::new(),
                                parsed_lines: Some(lines),
                                plain_lyrics: plain,
                                score: 0,
                            });
                        }
                    }
                }
            }
        }
    }
    out
}

fn find_best_lyrics(
    state: &Arc<AppState>,
    title: &str,
    artist: &str,
    duration: f64,
    force_fresh: bool,
    album: &str,
) -> Value {
    let meta = parse_track_metadata(title, artist, album);
    let cache_key = format!(
        "{}|{}|{}",
        meta.clean_title,
        meta.clean_artist,
        (duration / 5.0).round() as i64
    );

    if !force_fresh {
        if let Some(cached) = state.lyrics_cache.lock().unwrap().get(&cache_key) {
            return cached;
        }
    }

    // Ask every provider at once, but do not wait for the slowest one when the answer is already good.
    let meta = Arc::new(meta);
    let (tx, rx) = mpsc::channel::<Vec<LyricsCandidate>>();
    type Provider = fn(&TrackMeta, f64) -> Vec<LyricsCandidate>;
    let providers: [Provider; 4] = [
        |m, d| fetch_boidu_better_lyrics(m, d).into_iter().collect(),
        |m, d| fetch_unison(m, d).into_iter().collect(),
        fetch_lrclib,
        fetch_kugou,
    ];
    for f in providers {
        let (tx, meta) = (tx.clone(), Arc::clone(&meta));
        thread::spawn(move || {
            let _ = tx.send(f(&meta, duration));
        });
    }
    drop(tx);
    let mut all: Vec<LyricsCandidate> = Vec::new();
    let mut good_since: Option<Instant> = None;
    loop {
        let wait = good_since.map_or(Duration::from_secs(12), |t| Duration::from_millis(1100).saturating_sub(t.elapsed()));
        let Ok(batch) = rx.recv_timeout(wait) else { break };
        all.extend(batch);
        if force_fresh {
            continue;
        }
        let best = |rich: bool| {
            all.iter()
                .filter(|c| c.synced && (c.rich_sync || !rich))
                .map(|c| score_lyrics_candidate(c, &meta, duration))
                .max()
                .unwrap_or(0)
        };
        if best(true) >= 180 {
            break;
        }
        if good_since.is_none() && best(false) >= 150 {
            good_since = Some(Instant::now());
        }
    }

    if all.is_empty() && !meta.clean_artist.is_empty() {
        let ovh_url = format!(
            "https://api.lyrics.ovh/v1/{}/{}",
            enc(&meta.clean_artist),
            enc(&meta.clean_title)
        );
        if let Some(ovh) = http_get_json(&ovh_url, &[], 2000) {
            if let Some(lyrics) = ovh.get("lyrics").and_then(|v| v.as_str()) {
                all.push(LyricsCandidate {
                    source: "Lyrics.ovh".into(),
                    format: "plain".into(),
                    track_name: meta.clean_title.clone(),
                    artist_name: meta.clean_artist.clone(),
                    duration,
                    synced: false,
                    rich_sync: false,
                    synced_lyrics: String::new(),
                    ttml_lyrics: String::new(),
                    parsed_lines: None,
                    plain_lyrics: lyrics.to_string(),
                    score: 0,
                });
            }
        }
    }

    if all.is_empty() {
        // Not cached: a miss is often a temporary network failure, and caching it would hide
        // the lyrics for this song until the app restarts.
        return json!({ "found": false, "candidates": [] });
    }
    let output = rank_candidates(all.clone(), &meta, duration);
    state.lyrics_cache.lock().unwrap().insert(cache_key.clone(), output.clone());

    // Late answers still complete the list of alternatives for next time.
    let state = Arc::clone(state);
    thread::spawn(move || {
        let late: Vec<_> = rx.into_iter().flatten().collect();
        if !late.is_empty() {
            all.extend(late);
            let full = rank_candidates(all, &meta, duration);
            state.lyrics_cache.lock().unwrap().insert(cache_key, full);
        }
    });
    output
}

fn rank_candidates(mut all: Vec<LyricsCandidate>, meta: &TrackMeta, duration: f64) -> Value {
    for c in &mut all {
        c.score = score_lyrics_candidate(c, meta, duration);
    }
    all.sort_by(|a, b| b.score.cmp(&a.score));
    all.truncate(10);
    let best = &all[0];
    json!({
        "found": true,
        "synced": best.synced,
        "richSync": best.rich_sync,
        "format": best.format,
        "source": best.source,
        "trackName": best.track_name,
        "artistName": best.artist_name,
        "duration": best.duration,
        "syncedLyrics": best.synced_lyrics,
        "ttmlLyrics": best.ttml_lyrics,
        "parsedLines": best.parsed_lines,
        "plainLyrics": best.plain_lyrics,
        "candidates": all,
    })
}

fn has_non_latin(text: &str) -> bool {
    text.chars().any(|c| {
        let code = c as u32;
        c.is_alphabetic() && code > 0x024F && !(0x1E00..=0x1EFF).contains(&code)
    })
}

/// Google often returns the separator as "| | |". A changed number of parts means the lines can no
/// longer be matched up: show nothing rather than the translation of a different line.
fn split_delimited_lines(raw: &str, expected: usize) -> Option<Vec<String>> {
    let parts: Vec<String> = raw.replace("| | |", "|||").split("|||").map(|s| s.trim().to_string()).collect();
    (parts.len() == expected).then_some(parts)
}

/// Word-timed Japanese/Chinese lyrics arrive as "広 がる 夜 に". The spaces are not real and make
/// both the translation and the romanization worse.
fn join_cjk_spaces(line: &str) -> String {
    let cjk = |c: Option<char>| c.is_some_and(|c| matches!(c as u32, 0x3000..=0x30FF | 0x3400..=0x9FFF));
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == ' ' && cjk(out.chars().last()) && cjk(chars.peek().copied()) {
            continue;
        }
        out.push(c);
    }
    out
}

/// One Google Translate request: (translation, romanization).
fn google_translate(text: &str, tl: &str) -> Option<(String, String)> {
    let url = format!(
        "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl={}&dt=t&dt=rm&q={}",
        tl,
        enc(text)
    );
    let root = http_get_json(&url, &[], 8000)?;
    let (mut tr, mut rom) = (String::new(), String::new());
    for seg in root.get(0)?.as_array()? {
        tr.push_str(seg.get(0).and_then(|v| v.as_str()).unwrap_or(""));
        if let Some(r) = seg.get(3).and_then(|v| v.as_str()) {
            rom.push_str(r);
            rom.push(' ');
        }
    }
    (!tr.is_empty()).then_some((tr, rom))
}

/// Returns (translated, romanized, request succeeded), one entry per line.
fn translate_chunk(chunk: &[String], tl: &str) -> (Vec<String>, Vec<String>, bool) {
    let n = chunk.len();
    let blank = || vec![String::new(); n];
    let lines: Vec<String> = chunk.iter().map(|l| join_cjk_spaces(l)).collect();
    let Some((tr, rom)) = google_translate(&lines.join(" ||| "), tl) else {
        return (blank(), blank(), false);
    };
    let rom = split_delimited_lines(&rom, n).unwrap_or_else(blank);
    if let Some(tr) = split_delimited_lines(&tr, n) {
        return (tr, rom, true);
    }
    // The separators survive romanization but are often dropped by the translation. Line breaks
    // survive translation (and are dropped by the romanization), so ask once more that way.
    let tr = google_translate(&lines.join("\n"), tl).and_then(|(tr, _)| {
        let parts: Vec<String> = tr.split('\n').map(|s| s.trim().to_string()).collect();
        (parts.len() == n).then_some(parts)
    });
    let ok = tr.is_some();
    (tr.unwrap_or_else(blank), rom, ok)
}

fn translate_and_romanize_lines(
    state: &AppState,
    lines: &[String],
    target_lang: &str,
) -> (bool, Vec<String>, Vec<String>) {
    let any_non_latin = lines.iter().any(|l| has_non_latin(l));
    if !any_non_latin || lines.is_empty() {
        return (false, vec![String::new(); lines.len()], vec![String::new(); lines.len()]);
    }
    let tl = if target_lang == "en" { "en" } else { "id" };
    let joined_key = format!("{}|{}", tl, lines.join("\n"));
    if let Some(cached) = state.translation_cache.lock().unwrap().get(&joined_key) {
        let rom = serde_json::from_value::<Vec<String>>(cached.get("romanized").cloned().unwrap_or(json!([])))
            .unwrap_or_default();
        let tr = serde_json::from_value::<Vec<String>>(cached.get("translated").cloned().unwrap_or(json!([])))
            .unwrap_or_default();
        if rom.len() == lines.len() && tr.len() == lines.len() {
            return (true, rom, tr);
        }
    }

    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < lines.len() {
        let mut end = start;
        let mut approx_chars = 0usize;
        while end < lines.len() && (end - start) < 22 {
            let add_len = lines[end].len() + 5;
            if end > start && approx_chars + add_len > 950 {
                break;
            }
            approx_chars += add_len;
            end += 1;
        }
        chunks.push(&lines[start..end]);
        start = end;
    }
    let (mut all_rom, mut all_tr, mut complete) = (Vec::new(), Vec::new(), true);
    // A few requests at a time: quick, without hammering the service.
    for group in chunks.chunks(4) {
        thread::scope(|sc| {
            let jobs: Vec<_> = group.iter().map(|c| (c.len(), sc.spawn(move || translate_chunk(c, tl)))).collect();
            for (n, job) in jobs {
                let (tr, rom, ok) =
                    job.join().unwrap_or_else(|_| (vec![String::new(); n], vec![String::new(); n], false));
                all_tr.extend(tr);
                all_rom.extend(rom);
                complete &= ok;
            }
        });
    }

    // A line without foreign script "romanizes" to itself.
    for (rom, line) in all_rom.iter_mut().zip(lines) {
        if !has_non_latin(line) {
            rom.clear();
        }
    }
    // Do not remember a network failure.
    if complete {
        let val = json!({ "romanized": all_rom, "translated": all_tr });
        state.translation_cache.lock().unwrap().insert(joined_key, val);
    }
    (true, all_rom, all_tr)
}

// --- Process Lifecycle ---

fn start_audio_bridge(state: &Arc<AppState>) {
    if state.audio_hibernated.load(Ordering::Relaxed) {
        return;
    }
    let mut guard = state.audio_proc.lock().unwrap();
    if let Some(ref mut child) = *guard {
        if child.try_wait().ok().flatten().is_none() {
            return;
        }
    }
    // Another bridge instance already owns the port (e.g. started by server.js): don't spawn a
    // second one that would only fail to bind and exit, every watchdog tick.
    if let Ok(addr) = "127.0.0.1:19848".parse::<SocketAddr>() {
        if guard.is_none() && TcpStream::connect_timeout(&addr, Duration::from_millis(60)).is_ok() {
            return;
        }
    }
    let Some(exe) = find_exe(&state.workspace, "audio-bridge.exe") else {
        return;
    };
    if let Ok(child) = Command::new(exe)
        .current_dir(&state.workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    {
        *guard = Some(child);
    }
}

fn stop_audio_bridge_for_hibernation(state: &Arc<AppState>) {
    state.audio_hibernated.store(true, Ordering::Relaxed);
    let mut guard = state.audio_proc.lock().unwrap();
    if let Some(ref mut child) = *guard {
        let _ = child.kill();
    }
    *guard = None;
}

fn wake_audio_bridge_if_needed(state: &Arc<AppState>) {
    if state.audio_hibernated.swap(false, Ordering::Relaxed) {
        start_audio_bridge(state);
    }
}

fn is_overlay_running(state: &AppState) -> bool {
    let mut guard = state.overlay_proc.lock().unwrap();
    if let Some(ref mut child) = *guard {
        if child.try_wait().ok().flatten().is_none() {
            return true;
        }
        *guard = None;
    }
    false
}

fn start_overlay_process(state: &Arc<AppState>) -> bool {
    if is_overlay_running(state) {
        return true;
    }
    let Some(exe) = find_exe(&state.workspace, "lyrics-overlay.exe") else {
        return false;
    };
    if let Ok(child) = Command::new(exe)
        .current_dir(&state.workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        *state.overlay_proc.lock().unwrap() = Some(child);
        return true;
    }
    false
}

fn stop_overlay_process(state: &AppState) {
    let mut guard = state.overlay_proc.lock().unwrap();
    if let Some(ref mut child) = *guard {
        let _ = child.kill();
    }
    *guard = None;
}

/// A playing tab reports every second. A paused one in the background only once a minute.
fn ext_alive(ext: &MediaState, now: u64) -> bool {
    let age = now.saturating_sub(ext.updated_at_ms);
    ext.active && age < if ext.status == "Playing" { 6_000 } else { 130_000 }
}

/// Whether the browser extension's song should be shown instead of what Windows reports.
fn prefer_ext(smtc: &MediaState, ext: &MediaState, scope: &str, now: u64) -> bool {
    if !ext_alive(ext, now) || !matches!(scope, "music" | "auto") {
        return false;
    }
    if !smtc.active {
        return true;
    }
    let playing = |m: &MediaState| m.status == "Playing";
    match (playing(ext), playing(smtc)) {
        (true, false) => true,
        (false, true) => false,
        // Both: usually the same tab seen twice, and the extension knows it better. A real music
        // app stays on top.
        _ => {
            let app = smtc.source_app.to_lowercase();
            !["spotify", "itunes", "applemusic", "tidal", "foobar", "aimp", "musicbee", "deezer", "vlc", "winamp"]
                .iter()
                .any(|p| app.contains(p))
        }
    }
}

/// Chooses the current song and hands it to Studio and the overlay.
fn publish_media(state: &Arc<AppState>) {
    let now = now_ms();
    let scope = state.media_scope.lock().unwrap().clone();
    let mut wanted_cover = None;
    let track_changed = {
        let mut src = state.sources.lock().unwrap();
        let src = &mut *src;
        let pick = if prefer_ext(&src.smtc, &src.ext, &scope, now) { &src.ext } else { &src.smtc };
        let mut m = state.media.lock().unwrap();
        m.sessions.clone_from(&src.smtc.sessions);
        if !pick.active {
            m.active = false;
            return;
        }
        // Songs often arrive a moment before their cover; only then look for one online.
        if !pick.cover.is_empty() || pick.title.is_empty() {
            src.bare_since.0.clear();
        } else if src.bare_since.0 != pick.track_key {
            src.bare_since = (pick.track_key.clone(), now);
        } else if now.saturating_sub(src.bare_since.1) > 4_000 && src.found_cover.0 != pick.track_key {
            src.found_cover = (pick.track_key.clone(), String::new());
            wanted_cover = Some((pick.track_key.clone(), pick.title.clone(), pick.artist.clone()));
        }
        let cover = match &src.found_cover {
            (key, found) if pick.cover.is_empty() && *key == pick.track_key => found,
            _ => &pick.cover,
        };
        let changed = !pick.track_key.is_empty() && pick.track_key != m.track_key;
        if changed || *cover != m.cover {
            m.cover_version += 1;
            m.cover.clone_from(cover);
        }
        m.active = true;
        m.title.clone_from(&pick.title);
        m.artist.clone_from(&pick.artist);
        m.album.clone_from(&pick.album);
        m.source_app.clone_from(&pick.source_app);
        m.status.clone_from(&pick.status);
        m.track_key.clone_from(&pick.track_key);
        m.position = pick.position;
        m.duration = pick.duration;
        m.updated_at_ms = pick.updated_at_ms;
        changed
    };
    if track_changed {
        state.nav_until_ms.store(0, Ordering::Relaxed);
        ensure_overlay_lyrics(state);
    }
    if let Some((key, title, artist)) = wanted_cover {
        let st = Arc::clone(state);
        thread::spawn(move || {
            if let Some(cover) = find_cover_online(&title, &artist) {
                let mut src = st.sources.lock().unwrap();
                if src.found_cover.0 == key {
                    src.found_cover.1 = cover;
                }
            }
        });
    }
}

/// Downloads a cover as data URI. The address comes from a web page, so only plain public https
/// hosts are accepted and redirects are not followed.
fn fetch_cover(url: &str) -> Option<String> {
    let host = host_only(url.strip_prefix("https://")?.split('/').next()?);
    let tld = host.rsplit('.').next().unwrap_or("");
    if !host.contains('.') || host.contains('@') || tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) || tld == "local" {
        return None;
    }
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    let resp = AGENT
        .get_or_init(|| ureq::AgentBuilder::new().redirects(0).build())
        .get(url)
        .timeout(Duration::from_secs(6))
        .call()
        .ok()?;
    let mime = resp.content_type().to_string();
    if resp.status() != 200 || !mime.starts_with("image/") || mime.contains("svg") {
        return None;
    }
    let mut bytes = Vec::new();
    resp.into_reader().take(4_000_000).read_to_end(&mut bytes).ok()?;
    Some(format!("data:{mime};base64,{}", encode_base64(&bytes)))
}

/// YouTube's usual thumbnail has black bars; the wide one does not, but not every video has it.
fn fetch_song_art(url: &str) -> Option<String> {
    let wide = url.split('?').next().filter(|u| u.contains("ytimg.com/") && u.ends_with("/hqdefault.jpg"));
    wide.and_then(|u| fetch_cover(&u.replace("hqdefault", "hq720"))).or_else(|| fetch_cover(url))
}

/// Album cover from the iTunes catalogue, only if title and artist really match.
fn find_cover_online(title: &str, artist: &str) -> Option<String> {
    let meta = parse_track_metadata(title, artist, "");
    if meta.clean_artist.is_empty() {
        return None;
    }
    let url = format!(
        "https://itunes.apple.com/search?media=music&entity=song&limit=8&term={}",
        enc(&format!("{} {}", meta.clean_artist, meta.clean_title))
    );
    let res = http_get_json(&url, &[], 5000)?;
    let art = res["results"].as_array()?.iter().find_map(|r| {
        let same = token_similarity(r["trackName"].as_str()?, &meta.clean_title) >= 0.6
            && token_similarity(r["artistName"].as_str()?, &meta.clean_artist) >= 0.5;
        same.then(|| r["artworkUrl100"].as_str()).flatten()
    })?;
    fetch_cover(&art.replace("100x100", "600x600"))
}

/// The cover as the overlay draws it: 96x96 RGBA, cropped to a square.
fn cover_rgba(data_uri: &str) -> Option<Vec<u8>> {
    let bytes = decode_base64(data_uri.split_once(";base64,")?.1)?;
    let img = image::load_from_memory(&bytes).ok()?;
    let side = img.width().min(img.height());
    let img = img.crop_imm((img.width() - side) / 2, (img.height() - side) / 2, side, side);
    Some(img.resize_exact(96, 96, image::imageops::FilterType::CatmullRom).to_rgba8().into_raw())
}

#[derive(Deserialize)]
#[serde(default)]
#[derive(Default)]
struct ExtReport {
    client: String,
    tab: i64,
    app: String,
    title: String,
    artist: String,
    album: String,
    art: String,
    playing: bool,
    position: f64,
    duration: f64,
}

/// Takes one report of the browser extension. An empty title means the tab stopped or was closed.
fn accept_ext_report(src: &mut MediaSources, r: ExtReport, now: u64) {
    let cut = |s: &str| clean_line(s).chars().take(300).collect::<String>();
    let tab = (r.client.chars().take(16).collect::<String>(), r.tab);
    let title = cut(&r.title);
    if title.is_empty() {
        if src.ext_tab == tab {
            src.ext.active = false;
        }
        return;
    }
    // Several music tabs: stay with the current one until it stops and another one plays.
    let takes_over = !ext_alive(&src.ext, now) || (r.playing && src.ext.status != "Playing");
    if src.ext_tab != tab && !takes_over {
        return;
    }
    let artist = cut(&r.artist);
    let sane = |v: f64| if v.is_finite() { v.clamp(0.0, 360_000.0) } else { 0.0 };
    let cover = if src.ext_art.0 == r.art { src.ext_art.1.clone() } else { String::new() };
    src.ext_tab = tab;
    src.ext = MediaState {
        active: true,
        track_key: format!("{title}|{artist}"),
        title,
        artist,
        album: cut(&r.album),
        source_app: if r.app.is_empty() { "Browser".into() } else { cut(&r.app) },
        status: if r.playing { "Playing" } else { "Paused" }.into(),
        position: sane(r.position),
        duration: sane(r.duration),
        cover,
        updated_at_ms: now,
        ..MediaState::default()
    };
}

/// Sends a button press to whoever provides the current song.
fn send_media_command(state: &AppState, cmd: &str) -> bool {
    {
        let scope = state.media_scope.lock().unwrap().clone();
        let mut src = state.sources.lock().unwrap();
        if prefer_ext(&src.smtc, &src.ext, &scope, now_ms()) {
            let (client, tab) = src.ext_tab.clone();
            if src.ext_cmds.len() < 20 {
                src.ext_cmds.push((client, tab, cmd.to_string()));
            }
            state.ext_wake.notify_all();
            return true;
        }
    }
    send_smtc_command(state, cmd)
}

fn send_smtc_command(state: &AppState, cmd: &str) -> bool {
    let mut guard = state.smtc_stdin.lock().unwrap();
    if let Some(ref mut stdin) = *guard {
        if writeln!(stdin, "{}", cmd).is_ok() {
            let _ = stdin.flush();
            return true;
        }
    }
    false
}

fn set_overlay_lyrics(sl: &mut ServerLyricsState, lines: Vec<LyricLine>) {
    // The same lyrics again: a new version would only restart the overlay's animation.
    if !lines.is_empty() && *sl.lines == lines {
        return;
    }
    sl.lines = Arc::new(lines);
    sl.trans_lang.clear();
    sl.romanized.clear();
    sl.translated.clear();
    sl.version += 1;
}

/// Fetches translation/romanization for the overlay's current lyrics when the user wants them.
fn ensure_overlay_translation(state: &Arc<AppState>) {
    let (mode, lang) = {
        let ov = state.overlay.lock().unwrap();
        (ov.trans_mode.clone(), ov.trans_lang.clone())
    };
    let lines = {
        let mut sl = state.server_lyrics.lock().unwrap();
        if mode == "off" || sl.trans_lang == lang || !sl.lines.iter().any(|l| has_non_latin(&l.text)) {
            return;
        }
        sl.trans_lang = lang.clone();
        Arc::clone(&sl.lines)
    };
    let st = Arc::clone(state);
    thread::spawn(move || {
        let texts: Vec<String> = lines.iter().map(|l| l.text.clone()).collect();
        for attempt in 1..=3 {
            let (_, rom, tr) = translate_and_romanize_lines(&st, &texts, &lang);
            let complete = tr.iter().zip(&texts).all(|(t, src)| !t.is_empty() || src.trim().is_empty());
            {
                let mut sl = st.server_lyrics.lock().unwrap();
                if !Arc::ptr_eq(&sl.lines, &lines) || sl.trans_lang != lang {
                    return; // another song or language by now
                }
                if tr.iter().chain(&rom).any(|t| !t.is_empty()) {
                    sl.romanized = rom;
                    sl.translated = tr;
                    sl.version += 1;
                }
            }
            if complete {
                return;
            }
            thread::sleep(Duration::from_secs(4 * attempt));
        }
    });
}

/// The lyrics as the overlay should show them, with the optional second line in `sub`.
fn overlay_lyrics_json(sl: &ServerLyricsState, mode: &str) -> Value {
    let at = |v: &[String], i: usize| v.get(i).cloned().unwrap_or_default();
    let lines = sl.lines.iter().enumerate().map(|(i, l)| {
        let (rom, tr) = (at(&sl.romanized, i), at(&sl.translated, i));
        if mode == "replace" && !tr.is_empty() {
            return json!({ "time": l.time, "endTime": l.end_time, "text": tr, "words": null });
        }
        let sub = match mode {
            "romanized" => rom,
            "translated" => tr,
            "both" if !rom.is_empty() && !tr.is_empty() => format!("{rom} • {tr}"),
            "both" => rom + &tr,
            _ => String::new(),
        };
        json!({ "time": l.time, "endTime": l.end_time, "text": l.text, "words": l.words, "sub": sub })
    });
    Value::Array(lines.collect())
}

/// Makes sure the lyrics of the current song are loaded (or loading) while the overlay is open.
fn ensure_overlay_lyrics(state: &Arc<AppState>) {
    if !is_overlay_running(state) {
        return;
    }
    let (active, key, title, artist, album, duration) = {
        let m = state.media.lock().unwrap();
        (m.active, m.track_key.clone(), m.title.clone(), m.artist.clone(), m.album.clone(), m.duration)
    };
    if !active || title.is_empty() {
        return;
    }
    {
        let mut sl = state.server_lyrics.lock().unwrap();
        if sl.track_key == key {
            // The first search ran before the real length was known and may have picked another
            // version of the song, seconds apart. Search again; the old lines stay until then.
            if sl.fetching || sl.from_studio || duration <= 0.0 || (duration - sl.duration).abs() < 3.0 {
                return;
            }
        } else {
            sl.track_key = key.clone();
            sl.from_studio = false;
            set_overlay_lyrics(&mut sl, Vec::new());
        }
        sl.duration = duration;
        sl.fetching = true;
    }
    let st = Arc::clone(state);
    thread::spawn(move || {
        let res = find_best_lyrics(&st, &title, &artist, duration, false, &album);
        let lines = res
            .get("parsedLines")
            .and_then(|v| serde_json::from_value::<Vec<LyricLine>>(v.clone()).ok())
            .unwrap_or_default();
        let mut sl = st.server_lyrics.lock().unwrap();
        // Ignore the answer when the song changed meanwhile, or Studio already chose lyrics.
        if sl.track_key == key && sl.fetching {
            sl.fetching = false;
            // Searching again found nothing: what is on screen is still the best there is.
            if !lines.is_empty() || sl.lines.is_empty() {
                set_overlay_lyrics(&mut sl, lines);
            }
        }
        drop(sl);
        ensure_overlay_translation(&st);
    });
}

fn spawn_smtc_worker(state: Arc<AppState>) {
    thread::spawn(move || loop {
        let script = state.workspace.join("smtc-worker.ps1");
        let Ok(mut child) = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .current_dir(&state.workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        else {
            thread::sleep(Duration::from_secs(2));
            continue;
        };

        *state.smtc_stdin.lock().unwrap() = child.stdin.take();
        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            for line_res in reader.lines() {
                let Ok(line) = line_res else { break };
                let trimmed = line.trim();
                if let Some(json_str) = trimmed.strip_prefix("SMTC_JSON:") {
                    if let Ok(mut parsed) = serde_json::from_str::<MediaState>(json_str) {
                        parsed.updated_at_ms = now_ms();
                        {
                            let mut src = state.sources.lock().unwrap();
                            if parsed.active {
                                // The worker only sends the picture when it changes.
                                if parsed.cover.is_empty() && parsed.has_cover && parsed.track_key == src.smtc.track_key {
                                    parsed.cover = std::mem::take(&mut src.smtc.cover);
                                }
                                src.smtc = parsed;
                            } else {
                                // Keep the song and its picture: it may come right back.
                                src.smtc.active = false;
                                src.smtc.sessions = parsed.sessions;
                            }
                        }
                        publish_media(&state);
                    }
                }
            }
        }
        let _ = child.wait();
        *state.smtc_stdin.lock().unwrap() = None;
        state.sources.lock().unwrap().smtc.active = false;
        publish_media(&state);
        thread::sleep(Duration::from_secs(2));
    });
}

fn save_overlay_config(state: &AppState, cfg: &OverlayConfig) {
    if let Ok(bytes) = serde_json::to_vec_pretty(cfg) {
        let _ = fs::write(state.workspace.join(".overlay-config.json"), bytes);
    }
}

// --- HTTP Server ---

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some(eq) = pair.find('=') {
            let k = percent_decode_str(&pair[..eq].replace('+', " ")).decode_utf8_lossy().into_owned();
            let v = percent_decode_str(&pair[eq + 1..].replace('+', " ")).decode_utf8_lossy().into_owned();
            map.insert(k, v);
        } else {
            let k = percent_decode_str(&pair.replace('+', " ")).decode_utf8_lossy().into_owned();
            map.insert(k, String::new());
        }
    }
    map
}

/// `cors` is either empty or a ready-made `Access-Control-Allow-Origin: ...\r\nVary: Origin\r\n` block.
fn send_http(s: &mut TcpStream, cors: &str, status: &str, content_type: &str, body: &[u8]) {
    let hdr = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\n{}Access-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        content_type,
        cors,
        body.len()
    );
    let _ = s.write_all(hdr.as_bytes());
    let _ = s.write_all(body);
    let _ = s.flush();
}

fn mime_for(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

// --- Request security ---
//
// The backend only ever talks to pages served from this machine, our own browser extension
// and the native overlay (which sends no Origin). Everything else is refused so that random
// websites cannot drive media controls, launch processes or read state.

fn is_local_host_name(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

/// Splits "host:port" (or "[::1]:port") and returns the host part.
fn host_only(authority: &str) -> &str {
    if authority.starts_with('[') {
        match authority.find(']') {
            Some(i) => &authority[..=i],
            None => authority,
        }
    } else {
        authority.split(':').next().unwrap_or(authority)
    }
}

fn is_local_origin(origin: &str) -> bool {
    if origin.starts_with("chrome-extension://") {
        return true;
    }
    let Some(rest) = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://")) else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    is_local_host_name(host_only(authority))
}

/// Static assets that may be served. Dot-folders (.git, .desktop-profile with browser cookies,
/// .overlay-config.json, ...) and build/tool folders are never exposed.
fn is_public_static_path(rel: &str) -> bool {
    let rel = rel.trim_start_matches('/');
    if rel.contains('\\') || rel.contains("..") {
        return false;
    }
    let mut segments = rel.split('/').filter(|s| !s.is_empty());
    let first = segments.clone().next().unwrap_or("");
    if matches!(first.to_ascii_lowercase().as_str(), "desktop-rust" | "bin" | "browser-extension") {
        return false;
    }
    !segments.any(|seg| seg.starts_with('.'))
}

fn resolve_safe(root: &Path, req_path: &str) -> Option<PathBuf> {
    if !is_public_static_path(req_path) {
        return None;
    }
    let rel = req_path.trim_start_matches('/');
    let joined = root.join(rel);
    let canon_root = fs::canonicalize(root).ok()?;
    let canon_target = fs::canonicalize(&joined).ok()?;
    if canon_target.starts_with(&canon_root) {
        Some(canon_target)
    } else {
        None
    }
}

fn clean_line(s: &str) -> String {
    s.replace(['\r', '\n', '\t'], " ").trim().to_string()
}

fn handle_client(mut s: TcpStream, state: &Arc<AppState>) {
    let _ = s.set_read_timeout(Some(Duration::from_millis(1500)));
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut header_end = None;
    loop {
        match s.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    break;
                }
                if buf.len() > 65536 {
                    break;
                }
            }
        }
    }
    let Some(hdr_end) = header_end else { return };
    let hdr_str = String::from_utf8_lossy(&buf[..hdr_end]);
    let mut lines = hdr_str.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let raw_target = parts.next().unwrap_or("/");

    let mut content_len = 0usize;
    let mut host_hdr = String::new();
    let mut origin_hdr: Option<String> = None;
    let mut fetch_site = String::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            let k = k.trim();
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("host") {
                host_hdr = v.trim().to_string();
            } else if k.eq_ignore_ascii_case("origin") {
                origin_hdr = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("sec-fetch-site") {
                fetch_site = v.trim().to_ascii_lowercase();
            }
        }
    }

    // DNS-rebinding guard: the Host must be a loopback name.
    let host_ok = host_hdr.is_empty() || is_local_host_name(host_only(&host_hdr));
    let (origin_ok, cors) = match origin_hdr.as_deref() {
        Some(o) if is_local_origin(o) => (true, format!("Access-Control-Allow-Origin: {o}\r\nVary: Origin\r\n")),
        Some(_) => (false, String::new()),
        // No Origin: native overlay / launcher / same-origin navigation. Block cross-site
        // subresource tricks such as <img src="http://127.0.0.1:19847/api/control?...">.
        None => (fetch_site != "cross-site", String::new()),
    };
    if !host_ok || !origin_ok {
        send_http(&mut s, "", "403 Forbidden", "text/plain", b"Forbidden");
        return;
    }

    if method == "OPTIONS" {
        send_http(&mut s, &cors, "204 No Content", "text/plain", b"");
        return;
    }
    let mut body_bytes = buf[hdr_end..].to_vec();
    while body_bytes.len() < content_len && body_bytes.len() < 2_097_152 {
        match s.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => body_bytes.extend_from_slice(&tmp[..n]),
        }
    }

    let (raw_path, query_str) = raw_target.split_once('?').unwrap_or((raw_target, ""));
    let pathname = percent_decode_str(raw_path).decode_utf8_lossy().into_owned();
    let query = parse_query(query_str);
    if !["/api/yt-ad", "/api/now-playing", "/api/ext-poll"].iter().any(|p| pathname.ends_with(p)) {
        state.last_request_ms.store(now_ms(), Ordering::Relaxed);
    }

    if pathname.ends_with("/api/audio") {
        state.last_studio_heartbeat_ms.store(now_ms(), Ordering::Relaxed);
        let was_hib = state.audio_hibernated.load(Ordering::Relaxed);
        wake_audio_bridge_if_needed(state);
        let attempts = if was_hib { 5 } else { 2 };
        let addr: SocketAddr = "127.0.0.1:19848".parse().unwrap();
        for i in 0..attempts {
            if let Ok(mut asock) = TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
                let _ = asock.set_read_timeout(Some(Duration::from_millis(400)));
                if asock.write_all(b"GET /audio HTTP/1.1\r\nHost: 127.0.0.1:19848\r\nConnection: close\r\n\r\n").is_ok() {
                    let mut raw = Vec::new();
                    let _ = asock.read_to_end(&mut raw);
                    if let Some(sep) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        send_http(&mut s, &cors, "200 OK", "application/json", &raw[sep + 4..]);
                        return;
                    }
                }
            }
            if i + 1 < attempts {
                thread::sleep(Duration::from_millis(180));
            }
        }
        send_http(&mut s, &cors, "200 OK", "application/json", br#"{"active":false}"#);
        return;
    }

    if pathname.ends_with("/api/media") {
        state.last_studio_heartbeat_ms.store(now_ms(), Ordering::Relaxed);
        let m = state.media.lock().unwrap().clone();
        let scope = state.media_scope.lock().unwrap().clone();
        let mut pos = m.position;
        if m.active && m.status == "Playing" {
            let elapsed = (now_ms().saturating_sub(m.updated_at_ms)) as f64 / 1000.0;
            pos = if m.duration > 0.0 {
                (pos + elapsed).min(m.duration)
            } else {
                pos + elapsed
            };
        }
        let (ad_active, ad_skippable) = if now_ms().saturating_sub(state.ad_updated_ms.load(Ordering::Relaxed)) < 4500 {
            (
                state.ad_active.load(Ordering::Relaxed),
                state.ad_skippable.load(Ordering::Relaxed),
            )
        } else {
            (false, false)
        };
        let overlay_running = is_overlay_running(state);
        let click_through = state.overlay.lock().unwrap().click_through;
        let body = serde_json::to_vec(&json!({
            "overlayRunning": overlay_running,
            "overlayClickThrough": click_through,
            "active": m.active,
            "title": m.title,
            "artist": m.artist,
            "album": m.album,
            "sourceApp": m.source_app,
            "status": m.status,
            "position": (pos * 100.0).round() / 100.0,
            "duration": m.duration,
            "trackKey": m.track_key,
            "coverVersion": m.cover_version,
            "hasCover": !m.cover.is_empty(),
            "scope": scope,
            "sessions": m.sessions,
            "adActive": ad_active,
            "adSkippable": ad_skippable,
        }))
        .unwrap_or_default();
        send_http(&mut s, &cors, "200 OK", "application/json; charset=utf-8", &body);
        return;
    }

    if pathname.ends_with("/api/now-playing") {
        let report: ExtReport = serde_json::from_slice(&body_bytes).unwrap_or_default();
        let art = report.art.clone();
        let load = {
            let mut src = state.sources.lock().unwrap();
            accept_ext_report(&mut src, report, now_ms());
            let new = src.ext.active && !art.is_empty() && src.ext_art.0 != art;
            if new {
                src.ext_art = (art.clone(), String::new());
            }
            new
        };
        publish_media(state);
        send_http(&mut s, &cors, "200 OK", "application/json", br#"{"ok":true}"#);
        if load {
            let st = Arc::clone(state);
            thread::spawn(move || {
                let Some(cover) = fetch_song_art(&art) else { return };
                {
                    let mut src = st.sources.lock().unwrap();
                    if src.ext_art.0 != art {
                        return;
                    }
                    src.ext_art.1.clone_from(&cover);
                    src.ext.cover = cover;
                }
                publish_media(&st);
            });
        }
        return;
    }

    // Answers as soon as a button is pressed, or empty after a while. On its own thread, so a waiting
    // browser never blocks the few request workers.
    if pathname.ends_with("/api/ext-poll") {
        let client = serde_json::from_slice::<ExtReport>(&body_bytes).unwrap_or_default().client;
        let st = Arc::clone(state);
        thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(20);
            let mut src = st.sources.lock().unwrap();
            let cmds: Vec<Value> = loop {
                let (mine, rest) = std::mem::take(&mut src.ext_cmds).into_iter().partition::<Vec<_>, _>(|c| c.0 == client);
                src.ext_cmds = rest;
                let left = until.saturating_duration_since(Instant::now());
                if !mine.is_empty() || left.is_zero() {
                    break mine.into_iter().map(|(_, tab, cmd)| json!({ "tab": tab, "cmd": cmd })).collect();
                }
                src = st.ext_wake.wait_timeout(src, left).unwrap().0;
            };
            drop(src);
            let body = serde_json::to_vec(&json!({ "cmds": cmds })).unwrap_or_default();
            send_http(&mut s, &cors, "200 OK", "application/json", &body);
        });
        return;
    }

    if pathname.ends_with("/api/yt-ad") {
        let active = query.get("active").map(|s| s == "1" || s == "true").unwrap_or(false);
        let skippable = query.get("skippable").map(|s| s == "1" || s == "true").unwrap_or(false);
        state.ad_active.store(active, Ordering::Relaxed);
        state.ad_skippable.store(active && skippable, Ordering::Relaxed);
        state.ad_updated_ms.store(now_ms(), Ordering::Relaxed);
        let skip = state.ad_skip_requested.swap(false, Ordering::Relaxed);
        let body = serde_json::to_vec(&json!({ "ok": true, "skip": skip })).unwrap_or_default();
        send_http(&mut s, &cors, "200 OK", "application/json", &body);
        return;
    }

    if pathname.ends_with("/api/cover") {
        let m = state.media.lock().unwrap();
        let body = serde_json::to_vec(&json!({
            "trackKey": m.track_key,
            "coverVersion": m.cover_version,
            "cover": m.cover,
        }))
        .unwrap_or_default();
        send_http(&mut s, &cors, "200 OK", "application/json; charset=utf-8", &body);
        return;
    }

    if pathname.ends_with("/api/control") {
        let cmd = query.get("cmd").map(|s| s.as_str()).unwrap_or("");
        let pos = query.get("pos").map(|s| s.as_str()).unwrap_or("0");
        let val = query.get("val").map(|s| s.as_str()).unwrap_or("");
        let mut ok = false;
        // The scope is forwarded line-by-line to the SMTC worker: keep it to a safe charset so a
        // value can never smuggle extra commands (e.g. "music\nseek:0").
        let val: String = val
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-' | '|' | ','))
            .take(96)
            .collect();
        let val = val.as_str();
        if cmd == "scope" && !val.is_empty() {
            *state.media_scope.lock().unwrap() = val.to_string();
            ok = send_smtc_command(state, &format!("scope:{}", val));
        } else if matches!(cmd, "playpause" | "play" | "pause" | "next" | "prev" | "refresh") {
            if cmd == "next" || cmd == "prev" {
                // Time-limited: "prev" often just restarts the same song, so waiting for a track
                // change would leave the overlay loading forever.
                state.nav_until_ms.store(now_ms() + 1500, Ordering::Relaxed);
            }
            ok = send_media_command(state, cmd);
        } else if cmd == "toggle_clickthrough" || cmd == "set_clickthrough" {
            let cfg = {
                let mut ov = state.overlay.lock().unwrap();
                ov.click_through = if cmd == "set_clickthrough" { val == "1" } else { !ov.click_through };
                ov.clone()
            };
            save_overlay_config(state, &cfg);
            ok = true;
        } else if cmd == "skip_ad" {
            state.ad_skip_requested.store(true, Ordering::Relaxed);
            ok = true;
        } else if cmd == "seek" {
            if let Ok(sec) = pos.parse::<f64>() {
                if sec >= 0.0 {
                    {
                        let mut m = state.media.lock().unwrap();
                        m.position = sec;
                        m.updated_at_ms = now_ms();
                    }
                    ok = send_media_command(state, &format!("seek:{}", sec));
                }
            }
        }
        let body = serde_json::to_vec(&json!({ "ok": ok })).unwrap_or_default();
        send_http(&mut s, &cors, "200 OK", "application/json", &body);
        return;
    }

    if pathname.ends_with("/api/lyrics") {
        let title = query.get("title").map(|s| s.as_str()).unwrap_or("");
        if title.is_empty() {
            send_http(&mut s, &cors, "200 OK", "application/json", br#"{"found":false}"#);
            return;
        }
        let artist = query.get("artist").map(|s| s.as_str()).unwrap_or("");
        let album = query.get("album").map(|s| s.as_str()).unwrap_or("");
        let duration = query.get("duration").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
        let fresh = query.get("fresh").map(|s| s == "1").unwrap_or(false);
        let result = find_best_lyrics(state, title, artist, duration, fresh, album);
        let body = serde_json::to_vec(&result).unwrap_or_default();
        send_http(&mut s, &cors, "200 OK", "application/json; charset=utf-8", &body);
        return;
    }

    if pathname.ends_with("/api/translate-lyrics") {
        if method == "POST" {
            if let Ok(p) = serde_json::from_slice::<Value>(&body_bytes) {
                let target_lang = p.get("targetLang").and_then(|v| v.as_str()).unwrap_or("id");
                let lines: Vec<String> = p
                    .get("lines")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .map(|x| x.as_str().unwrap_or("").to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                let (has_nl, rom, tr) = translate_and_romanize_lines(state, &lines, target_lang);
                let body = serde_json::to_vec(&json!({
                    "ok": true,
                    "hasNonLatin": has_nl,
                    "romanized": rom,
                    "translated": tr,
                }))
                .unwrap_or_default();
                send_http(&mut s, &cors, "200 OK", "application/json; charset=utf-8", &body);
                return;
            }
        }
        send_http(&mut s, &cors, "400 Bad Request", "application/json", br#"{"ok":false}"#);
        return;
    }

    if pathname.ends_with("/api/overlay") {
        let action = query.get("action").map(|s| s.as_str()).unwrap_or("status");
        let mut running = is_overlay_running(state);
        if action == "on" || (action == "toggle" && !running) {
            running = start_overlay_process(state);
            if running && state.overlay.lock().unwrap().show_spectrum {
                wake_audio_bridge_if_needed(state);
            }
        } else if action == "off" || (action == "toggle" && running) {
            stop_overlay_process(state);
            running = false;
        }
        let avail = find_exe(&state.workspace, "lyrics-overlay.exe").is_some();
        let cfg = state.overlay.lock().unwrap().clone();
        let body = serde_json::to_vec(&json!({
            "running": running,
            "available": avail,
            "config": cfg,
        }))
        .unwrap_or_default();
        send_http(&mut s, &cors, "200 OK", "application/json", &body);
        return;
    }

    if pathname.ends_with("/api/overlay-state") {
        if method == "POST" {
            if let Ok(p) = serde_json::from_slice::<Value>(&body_bytes) {
                if let Some(patch) = p.get("config").and_then(|v| v.as_object()) {
                    // Merge, so a client that does not know a setting can never reset it.
                    let mut ov = state.overlay.lock().unwrap();
                    let mut merged = serde_json::to_value(&*ov).unwrap_or_default();
                    if let Some(obj) = merged.as_object_mut() {
                        obj.extend(patch.iter().map(|(k, v)| (k.clone(), v.clone())));
                    }
                    if let Ok(cfg) = serde_json::from_value::<OverlayConfig>(merged) {
                        let retranslate = (&ov.trans_mode, &ov.trans_lang) != (&cfg.trans_mode, &cfg.trans_lang);
                        *ov = cfg.clone();
                        drop(ov);
                        save_overlay_config(state, &cfg);
                        if retranslate {
                            state.server_lyrics.lock().unwrap().version += 1;
                            ensure_overlay_translation(state);
                        }
                    }
                }
                if let Some(off) = p.get("offsetSec").and_then(|v| v.as_f64()) {
                    state.server_lyrics.lock().unwrap().offset_sec = off;
                }
            }
            let body = serde_json::to_vec(&json!({ "ok": true, "running": is_overlay_running(state) })).unwrap_or_default();
            send_http(&mut s, &cors, "200 OK", "application/json", &body);
            return;
        }
        let body = serde_json::to_vec(&json!({
            "running": is_overlay_running(state),
            "config": state.overlay.lock().unwrap().clone(),
        }))
        .unwrap_or_default();
        send_http(&mut s, &cors, "200 OK", "application/json; charset=utf-8", &body);
        return;
    }

    if pathname.ends_with("/api/overlay-lyrics") {
        if method == "POST" {
            // Studio shows these lyrics: the overlay uses exactly the same ones.
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Chosen {
                track_key: String,
                lines: Vec<LyricLine>,
            }
            let ok = match serde_json::from_slice::<Chosen>(&body_bytes) {
                Ok(c) if state.media.lock().unwrap().track_key == c.track_key => {
                    let mut sl = state.server_lyrics.lock().unwrap();
                    sl.track_key = c.track_key;
                    sl.fetching = false;
                    sl.from_studio = true;
                    set_overlay_lyrics(&mut sl, c.lines);
                    drop(sl);
                    ensure_overlay_translation(state);
                    true
                }
                _ => false,
            };
            let body = serde_json::to_vec(&json!({ "ok": ok })).unwrap_or_default();
            send_http(&mut s, &cors, "200 OK", "application/json", &body);
            return;
        }
        let mode = state.overlay.lock().unwrap().trans_mode.clone();
        let lines = overlay_lyrics_json(&state.server_lyrics.lock().unwrap(), &mode);
        let body = serde_json::to_vec(&lines).unwrap_or_default();
        send_http(&mut s, &cors, "200 OK", "application/json; charset=utf-8", &body);
        return;
    }

    if pathname.ends_with("/api/overlay-cover") {
        let mut cache = state.cached_cover_rgba.lock().unwrap();
        let (cover, version) = {
            let m = state.media.lock().unwrap();
            (if m.cover_version == cache.0 { String::new() } else { m.cover.clone() }, m.cover_version)
        };
        if version != cache.0 {
            *cache = (version, cover_rgba(&cover).unwrap_or_default());
        }
        if !cache.1.is_empty() {
            send_http(&mut s, &cors, "200 OK", "application/octet-stream", &cache.1);
            return;
        }
        drop(cache);
        send_http(&mut s, &cors, "204 No Content", "application/octet-stream", b"");
        return;
    }

    if pathname.ends_with("/api/open-studio") {
        let mut ok = win_focus::focus_existing_studio();
        if !ok {
            if let Some(exe) = find_exe(&state.workspace, "Cobra Audio.exe") {
                ok = Command::new(exe).current_dir(&state.workspace).spawn().is_ok();
            }
        }
        let body = serde_json::to_vec(&json!({ "ok": ok })).unwrap_or_default();
        send_http(&mut s, &cors, "200 OK", "application/json", &body);
        return;
    }

    if pathname.ends_with("/api/overlay-feed") {
        ensure_overlay_lyrics(state);
        let cfg = state.overlay.lock().unwrap().clone();
        let (fetching, lyrics_version, offset_sec) = {
            let sl = state.server_lyrics.lock().unwrap();
            (sl.fetching, sl.version, sl.offset_sec)
        };
        let loading = fetching || state.nav_until_ms.load(Ordering::Relaxed) > now_ms();
        let b = |v: bool| if v { 1 } else { 0 };
        let mut payload = {
            // Borrow instead of cloning: the state holds the full-size cover as base64.
            let m = state.media.lock().unwrap();
            let playing = m.active && m.status == "Playing";
            let mut pos = m.position;
            if playing {
                pos += now_ms().saturating_sub(m.updated_at_ms) as f64 / 1000.0;
            }
            if m.duration > 0.0 {
                pos = pos.min(m.duration);
            }
            vec![
                format!("active={}", b(m.active)),
                format!("playing={}", b(playing)),
                format!("loading={}", b(m.active && loading)),
                format!("title={}", clean_line(&m.title)),
                format!("artist={}", clean_line(&m.artist)),
                format!("cover_version={}", if m.cover.is_empty() { 0 } else { m.cover_version }),
                format!("pos_ms={}", (pos * 1000.0) as i64),
                format!("dur_ms={}", (m.duration * 1000.0) as i64),
            ]
        };
        payload.extend([
            format!("offset_ms={}", (offset_sec * 1000.0) as i64),
            format!("lyrics_version={}", lyrics_version),
            format!("pos={}", clean_line(&cfg.pos)),
            format!("bar_w={}", cfg.bar_width.round() as i32),
            format!("scale={:.2}", cfg.scale),
            format!("opacity={:.2}", cfg.opacity),
            format!("show_prev_next={}", b(cfg.show_prev_next)),
            format!("dof_blur={}", b(cfg.dof_blur)),
            format!("lyrics_style={}", clean_line(&cfg.lyrics_style)),
            format!("anim_style={}", clean_line(&cfg.anim_style)),
            format!("click_through={}", b(cfg.click_through)),
            format!("click_through_hotkey={}", clean_line(&cfg.click_through_hotkey)),
            format!("show_bg={}", b(cfg.show_bg)),
            format!("glass_effect={}", b(cfg.glass_effect)),
            format!("real_blur={}", b(cfg.real_blur)),
            format!("blur_radius={}", cfg.blur_radius.round() as i32),
            format!("bar_radius={}", cfg.bar_radius.round() as i32),
            format!("bg_color={}", clean_line(&cfg.bg_color)),
            format!("bg_opacity={:.2}", cfg.bg_opacity),
            format!("show_outline={}", b(cfg.show_outline)),
            format!("outline_color={}", clean_line(&cfg.outline_color)),
            format!("text_color={}", clean_line(&cfg.text_color)),
            format!("active_color={}", clean_line(&cfg.active_color)),
            format!("text_shadow={}", b(cfg.text_shadow)),
            format!("shadow_strength={:.2}", cfg.shadow_strength),
            format!("text_glow={}", b(cfg.text_glow)),
            format!("text_outline={}", b(cfg.text_outline)),
            format!("show_spectrum={}", b(cfg.show_spectrum)),
            format!("spectrum_style={}", clean_line(&cfg.spectrum_style)),
            format!("spectrum_bars={}", cfg.spectrum_bars),
            format!("spectrum_gain={:.2}", cfg.spectrum_gain),
            format!("spectrum_color={}", clean_line(&cfg.spectrum_color)),
            format!("lyrics_bg={}", b(cfg.lyrics_bg)),
            format!("lyrics_bg_mode={}", clean_line(&cfg.lyrics_bg_mode)),
            format!("lyrics_bg_opacity={:.2}", cfg.lyrics_bg_opacity),
            format!("show_controls={}", b(cfg.show_controls)),
            format!("auto_hide_bar={}", b(cfg.auto_hide_bar)),
            format!("show_progress={}", b(cfg.show_progress)),
            format!("max_fps={}", cfg.max_fps),
            format!("blur_fps={}", cfg.blur_fps),
            format!("blur_quality={}", clean_line(&cfg.blur_quality)),
            format!("reset_pos_token={}", cfg.reset_pos_token),
            format!(
                "ad_active={}",
                b(now_ms().saturating_sub(state.ad_updated_ms.load(Ordering::Relaxed)) < 4500
                    && state.ad_active.load(Ordering::Relaxed))
            ),
            format!(
                "ad_skippable={}",
                b(now_ms().saturating_sub(state.ad_updated_ms.load(Ordering::Relaxed)) < 4500
                    && state.ad_skippable.load(Ordering::Relaxed))
            ),
        ]);
        let payload = payload.join("\n");
        send_http(&mut s, &cors, "200 OK", "text/plain; charset=utf-8", payload.as_bytes());
        return;
    }

    // Static files: only this project's own public assets, never the rest of laragon/www.
    let req_clean = if pathname == "/" { "/index.html" } else { pathname.as_str() };
    let mut target = resolve_safe(&state.workspace, req_clean);
    if let Some(ref p) = target {
        if p.is_dir() {
            let idx = p.join("index.html");
            target = Some(if idx.is_file() { idx } else { state.workspace.join("index.html") });
        }
    }
    if let Some(p) = target {
        if p.is_file() {
            if let Ok(bytes) = fs::read(&p) {
                send_http(&mut s, &cors, "200 OK", mime_for(&p), &bytes);
                return;
            }
        }
    }
    send_http(&mut s, &cors, "404 Not Found", "text/plain", b"Not Found");
}

/// Hydrogen looks for this named event before it sends anything, so it never has to try the port.
/// The handle stays open on purpose: the event disappears together with this process.
fn announce(name: &str) {
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateEventW(security: *const u8, manual_reset: i32, initial: i32, name: *const u16) -> isize;
    }
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    unsafe { CreateEventW(std::ptr::null(), 1, 0, wide.as_ptr()) };
}

fn serve_listener(listener: TcpListener, state: Arc<AppState>) {
    let (tx, rx) = mpsc::channel::<TcpStream>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..8 {
        let rx_w = Arc::clone(&rx);
        let st_w = Arc::clone(&state);
        thread::spawn(move || loop {
            let Ok(stream) = rx_w.lock().unwrap().recv() else { break };
            handle_client(stream, &st_w);
        });
    }
    for stream in listener.incoming().flatten() {
        let _ = tx.send(stream);
    }
}

fn main() {
    let workspace = find_workspace_dir();
    let mut initial_overlay = OverlayConfig::default();
    if let Ok(bytes) = fs::read(workspace.join(".overlay-config.json")) {
        if let Ok(cfg) = serde_json::from_slice::<OverlayConfig>(&bytes) {
            initial_overlay = cfg;
        }
    }
    let state = Arc::new(AppState {
        workspace,
        media: Mutex::new(MediaState::default()),
        sources: Mutex::new(MediaSources::default()),
        ext_wake: Condvar::new(),
        overlay: Mutex::new(initial_overlay),
        nav_until_ms: AtomicU64::new(0),
        server_lyrics: Mutex::new(ServerLyricsState::default()),
        lyrics_cache: Mutex::new(LyricsCache::new()),
        translation_cache: Mutex::new(LyricsCache::new()),
        media_scope: Mutex::new("music".into()),
        cached_cover_rgba: Mutex::new((0, Vec::new())),
        last_studio_heartbeat_ms: AtomicU64::new(now_ms()),
        last_request_ms: AtomicU64::new(now_ms()),
        audio_hibernated: AtomicBool::new(false),
        audio_proc: Mutex::new(None),
        overlay_proc: Mutex::new(None),
        smtc_stdin: Mutex::new(None),
        ad_active: AtomicBool::new(false),
        ad_skippable: AtomicBool::new(false),
        ad_skip_requested: AtomicBool::new(false),
        ad_updated_ms: AtomicU64::new(0),
    });

    start_audio_bridge(&state);
    spawn_smtc_worker(Arc::clone(&state));

    // Hibernation watchdog
    let hib_state = Arc::clone(&state);
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(4));
        let idle_ms = now_ms().saturating_sub(hib_state.last_studio_heartbeat_ms.load(Ordering::Relaxed));
        let studio_active = idle_ms < 8000;
        let overlay_running = is_overlay_running(&hib_state);
        // The overlay polls constantly and a hidden Studio pings once a minute, so silence means
        // both are closed: do not linger in the background forever.
        let unused_ms = now_ms().saturating_sub(hib_state.last_request_ms.load(Ordering::Relaxed));
        if unused_ms > 10 * 60_000 {
            stop_audio_bridge_for_hibernation(&hib_state);
            std::process::exit(0); // the SMTC worker exits once its stdin closes
        }
        let overlay_needs_audio = overlay_running && hib_state.overlay.lock().unwrap().show_spectrum;
        if !studio_active && !overlay_needs_audio {
            if !hib_state.audio_hibernated.load(Ordering::Relaxed) {
                stop_audio_bridge_for_hibernation(&hib_state);
            }
        } else {
            // Clears the hibernation flag and (re)spawns the bridge if it is not alive. The bridge
            // exits on purpose when the Windows output device changes, so this also restarts it
            // on the new device.
            hib_state.audio_hibernated.store(false, Ordering::Relaxed);
            start_audio_bridge(&hib_state);
        }
    });

    // Loopback only. The old 0.0.0.0:80 listener exposed the whole laragon/www folder
    // (source code, .git, browser profile) to the local network and is gone on purpose.
    let bridge_listener = TcpListener::bind("127.0.0.1:19847").expect("Failed to bind 127.0.0.1:19847");
    announce("Local\\CobraAudio.19847");
    serve_listener(bridge_listener, state);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(ttml: &str) -> Vec<String> {
        parse_ttml_words(ttml).into_iter().map(|w| w.text).collect()
    }

    #[test]
    fn ttml_joins_syllables_and_skips_background() {
        let t = r#"<span begin="1.0" end="1.2">beau</span><span begin="1.2" end="1.4">ti</span><span begin="1.4" end="1.6">ful</span> <span begin="2.0" end="2.4">day</span><span ttm:role="x-bg"><span begin="3" end="4">(ooh)</span> <span begin="4" end="5">yeah</span></span>"#;
        assert_eq!(words(t), ["beautiful", "day"]);
        let w = parse_ttml_words(t);
        assert!((w[0].start - 1.0).abs() < 1e-9 && (w[0].end - 1.6).abs() < 1e-9);
    }

    #[test]
    fn ttml_without_whitespace_keeps_words() {
        assert_eq!(words(r#"<span begin="1">hello</span><span begin="2">world</span>"#), ["hello", "world"]);
        assert_eq!(words(r#"<span begin="1">hello </span><span begin="2">world</span>"#), ["hello", "world"]);
    }

    #[test]
    fn matching_is_unicode_aware() {
        assert_eq!(token_similarity("夜に駆ける", "夜に駆ける"), 1.0);
        assert_eq!(token_similarity("夜に駆ける", "群青"), 0.0);
        assert_eq!(normalize_text("Beyoncé - HALO!"), "beyoncé halo");
    }

    fn song(app: &str, status: &str, at: u64) -> MediaState {
        MediaState { active: true, source_app: app.into(), status: status.into(), updated_at_ms: at, ..Default::default() }
    }

    #[test]
    fn picks_the_right_source() {
        let (none, now) = (MediaState::default(), 1_000_000);
        let tab = song("Browser", "Playing", now - 1000);
        assert!(prefer_ext(&none, &tab, "music", now), "browser without Windows media session");
        assert!(prefer_ext(&song("MSEdge", "Playing", now), &tab, "music", now), "same tab seen twice");
        assert!(!prefer_ext(&song("Spotify.exe", "Playing", now), &tab, "music", now), "music app wins");
        assert!(prefer_ext(&song("Spotify.exe", "Paused", now), &tab, "music", now));
        assert!(!prefer_ext(&none, &tab, "Spotify.exe", now), "locked to another app");
        assert!(!prefer_ext(&none, &song("Browser", "Playing", now - 9000), "music", now), "tab is gone");
        assert!(prefer_ext(&none, &song("Browser", "Paused", now - 60_000), "music", now), "paused background tab");
    }

    #[test]
    fn extension_tabs_take_turns() {
        let mut src = MediaSources::default();
        let rep = |tab, title: &str, playing| ExtReport { client: "a".into(), tab, title: title.into(), playing, duration: f64::NAN, ..Default::default() };
        accept_ext_report(&mut src, rep(1, "One\n", true), 1000);
        assert_eq!((src.ext.title.as_str(), src.ext.track_key.as_str(), src.ext.duration), ("One", "One|", 0.0));
        accept_ext_report(&mut src, rep(2, "Two", true), 1500);
        assert_eq!(src.ext.title, "One", "first tab keeps playing");
        accept_ext_report(&mut src, rep(1, "One", false), 2000);
        accept_ext_report(&mut src, rep(2, "Two", true), 2500);
        assert_eq!(src.ext.title, "Two");
        accept_ext_report(&mut src, rep(1, "", false), 2600);
        assert!(src.ext.active, "closing another tab changes nothing");
        accept_ext_report(&mut src, rep(2, "", false), 2700);
        assert!(!src.ext.active);
    }

    #[test]
    fn covers_decode_and_stay_public() {
        for n in 0..5usize {
            let data: Vec<u8> = (0..n as u8).map(|i| i * 77 + 3).collect();
            assert_eq!(decode_base64(&encode_base64(&data)).unwrap(), data);
        }
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(160, 90, image::Rgb([200, 40, 10])).write_to(&mut png, image::ImageFormat::Png).unwrap();
        let px = cover_rgba(&format!("data:image/png;base64,{}", encode_base64(png.get_ref()))).unwrap();
        assert_eq!((px.len(), &px[..4]), (96 * 96 * 4, &[200u8, 40, 10, 255][..]));
        for bad in ["http://i.ytimg.com/a.jpg", "https://127.0.0.1/a", "https://localhost/a", "https://[::1]/a", "https://x@10.0.0.1/a", "https://nas.local/a"] {
            assert!(fetch_cover(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn cjk_spaces() {
        assert_eq!(join_cjk_spaces("空 が 広 がる my love 夜 に"), "空が広がる my love 夜に");
    }

    #[test]
    fn translation_never_shifts_lines() {
        assert_eq!(split_delimited_lines("a ||| b | | | c", 3).unwrap(), ["a", "b", "c"]);
        assert!(split_delimited_lines("a ||| b", 3).is_none());
        assert!(has_non_latin("夜") && has_non_latin("ночь") && !has_non_latin("café ♪"));
    }

    #[test]
    fn config_merge_defaults() {
        let c: OverlayConfig = serde_json::from_str(r#"{"pos":"bottom"}"#).unwrap();
        assert!(c.pos == "bottom" && c.max_fps == 60 && c.show_progress);
    }
}
