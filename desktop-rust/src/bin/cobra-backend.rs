#![windows_subsystem = "windows"]

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
#[serde(rename_all = "camelCase")]
struct OverlayWord {
    text: String,
    state: u8,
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
            reset_pos_token: 0,
            trans_mode: "off".into(),
            trans_lang: "id".into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OverlayState {
    active: bool,
    playing: bool,
    loading: bool,
    track_key: String,
    title: String,
    artist: String,
    prev: String,
    curr: String,
    curr2: String,
    sub_curr: String,
    next: String,
    words: Vec<OverlayWord>,
    words2: Vec<OverlayWord>,
    progress: f64,
    updated_at: u64,
    from_client: bool,
    config: OverlayConfig,
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            active: false,
            playing: false,
            loading: false,
            track_key: String::new(),
            title: String::new(),
            artist: String::new(),
            prev: String::new(),
            curr: "♪ Menunggu musik...".into(),
            curr2: String::new(),
            sub_curr: String::new(),
            next: String::new(),
            words: Vec::new(),
            words2: Vec::new(),
            progress: 0.0,
            updated_at: 0,
            from_client: false,
            config: OverlayConfig::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LyricWord {
    text: String,
    start: f64,
    end: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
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

#[derive(Default)]
struct ServerLyricsState {
    track_key: String,
    fetching: bool,
    lines: Vec<LyricLine>,
    offset_sec: f64,
    trans_lang: String,
    romanized: Vec<String>,
    translated: Vec<String>,
    translating: bool,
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

struct AppState {
    workspace: PathBuf,
    media: Mutex<MediaState>,
    overlay: Mutex<OverlayState>,
    server_lyrics: Mutex<ServerLyricsState>,
    lyrics_cache: Mutex<LyricsCache>,
    translation_cache: Mutex<LyricsCache>,
    media_scope: Mutex<String>,
    cached_cover_rgba: Mutex<(u64, Vec<u8>)>,
    last_studio_heartbeat_ms: AtomicU64,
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
    for ch in s.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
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

        let mut words = Vec::new();
        let mut s_idx = 0usize;
        while let Some(rel_sp) = inner[s_idx..].find("<span") {
            let sp_start = s_idx + rel_sp;
            let Some(sp_gt) = inner[sp_start..].find('>') else {
                break;
            };
            let s_attrs = &inner[sp_start + 5..sp_start + sp_gt];
            let s_body_start = sp_start + sp_gt + 1;
            let Some(sp_end) = inner[s_body_start..].find("</span>") else {
                break;
            };
            let s_inner = &inner[s_body_start..s_body_start + sp_end];
            s_idx = s_body_start + sp_end + 7;

            if s_attrs.contains("x-bg") {
                continue;
            }
            if let Some(wb) = extract_attr(s_attrs, "begin") {
                let raw_t = decode_xml_entities(&strip_xml_tags(s_inner))
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if !raw_t.is_empty() {
                    let ws = parse_timestamp_sec(&wb);
                    let we = extract_attr(s_attrs, "end")
                        .map(|e| parse_timestamp_sec(&e))
                        .unwrap_or(ws + 0.35);
                    words.push(LyricWord {
                        text: raw_t,
                        start: ws,
                        end: we.max(ws + 0.08),
                    });
                }
            }
        }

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
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_millis(timeout_ms))
        .build();
    let mut req = agent
        .get(url)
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
    state: &AppState,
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

    let (mut boidu_cand, mut unison_cand, mut lrclib_list, mut kugou_list) =
        (None, None, Vec::new(), Vec::new());
    thread::scope(|s| {
        s.spawn(|| boidu_cand = fetch_boidu_better_lyrics(&meta, duration));
        s.spawn(|| unison_cand = fetch_unison(&meta, duration));
        s.spawn(|| lrclib_list = fetch_lrclib(&meta, duration));
        s.spawn(|| kugou_list = fetch_kugou(&meta, duration));
    });

    let mut all = Vec::new();
    if let Some(b) = boidu_cand {
        all.push(b);
    }
    if let Some(u) = unison_cand {
        all.push(u);
    }
    all.extend(lrclib_list);
    all.extend(kugou_list);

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
        let empty = json!({ "found": false, "candidates": [] });
        state.lyrics_cache.lock().unwrap().insert(cache_key, empty.clone());
        return empty;
    }

    for c in &mut all {
        c.score = score_lyrics_candidate(c, &meta, duration);
    }
    all.sort_by(|a, b| b.score.cmp(&a.score));
    all.truncate(10);

    let best = &all[0];
    let output = json!({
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
    });
    state.lyrics_cache.lock().unwrap().insert(cache_key, output.clone());
    output
}

fn has_non_latin(text: &str) -> bool {
    text.chars().any(|c| {
        let code = c as u32;
        c.is_alphabetic() && code > 0x024F && !(0x1E00..=0x1EFF).contains(&code)
    })
}

fn split_delimited_lines(raw: &str, expected: usize) -> Vec<String> {
    let mut parts: Vec<String> = if raw.contains("|||") {
        raw.split("|||").map(|s| s.trim().to_string()).collect()
    } else if raw.contains("| | |") {
        raw.split("| | |").map(|s| s.trim().to_string()).collect()
    } else {
        raw.lines().map(|s| s.trim().to_string()).collect()
    };
    while parts.len() < expected {
        parts.push(String::new());
    }
    parts.truncate(expected);
    parts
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

    let mut all_rom = Vec::with_capacity(lines.len());
    let mut all_tr = Vec::with_capacity(lines.len());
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
        let chunk = &lines[start..end];
        let chunk_len = chunk.len();
        let query_text = chunk.join(" ||| ");
        let url = format!(
            "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl={}&dt=t&dt=rm&q={}",
            tl,
            enc(&query_text)
        );
        let mut tr_buf = String::new();
        let mut rm_buf = String::new();
        if let Some(Value::Array(root)) = http_get_json(&url, &[], 5500) {
            if let Some(Value::Array(segs)) = root.first() {
                for seg in segs {
                    if let Some(arr) = seg.as_array() {
                        if let Some(t) = arr.first().and_then(|v| v.as_str()) {
                            tr_buf.push_str(t);
                        }
                        if let Some(r) = arr.get(3).and_then(|v| v.as_str()) {
                            if !rm_buf.is_empty() {
                                rm_buf.push(' ');
                            }
                            rm_buf.push_str(r);
                        }
                    }
                }
            }
        }
        let mut tr_parts = split_delimited_lines(&tr_buf, chunk_len);
        let mut rm_parts = split_delimited_lines(&rm_buf, chunk_len);
        all_tr.append(&mut tr_parts);
        all_rom.append(&mut rm_parts);
        start = end;
    }

    let val = json!({
        "romanized": all_rom,
        "translated": all_tr,
    });
    state.translation_cache.lock().unwrap().insert(joined_key, val);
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

fn sync_server_overlay_fallback(state: &Arc<AppState>) {
    if !is_overlay_running(state) {
        return;
    }
    let media = state.media.lock().unwrap().clone();
    if !media.active || media.title.is_empty() {
        let mut ov = state.overlay.lock().unwrap();
        ov.active = false;
        ov.playing = false;
        ov.prev.clear();
        ov.curr = "♪ Menunggu musik...".into();
        ov.curr2.clear();
        ov.next.clear();
        ov.words.clear();
        ov.words2.clear();
        ov.loading = false;
        return;
    }

    let need_fetch = {
        let mut sl = state.server_lyrics.lock().unwrap();
        if sl.track_key != media.track_key && !sl.fetching {
            sl.track_key = media.track_key.clone();
            sl.fetching = true;
            sl.lines.clear();
            true
        } else {
            false
        }
    };

    if need_fetch {
        {
            let mut ov = state.overlay.lock().unwrap();
            ov.track_key = media.track_key.clone();
            ov.prev.clear();
            ov.curr = "Memuat lirik...".into();
            ov.next.clear();
            ov.words.clear();
            ov.loading = true;
        }
        let st = Arc::clone(state);
        let m_clone = media.clone();
        thread::spawn(move || {
            let res = find_best_lyrics(&st, &m_clone.title, &m_clone.artist, m_clone.duration, false, &m_clone.album);
            let mut sl = st.server_lyrics.lock().unwrap();
            if sl.track_key == m_clone.track_key {
                if let Some(lines_val) = res.get("parsedLines") {
                    if let Ok(lines) = serde_json::from_value::<Vec<LyricLine>>(lines_val.clone()) {
                        sl.lines = lines;
                    }
                }
            }
            sl.fetching = false;
            st.overlay.lock().unwrap().loading = false;
        });
    }

    let mut live_pos = media.position;
    if media.status == "Playing" {
        live_pos += (now_ms().saturating_sub(media.updated_at_ms)) as f64 / 1000.0;
    }
    let (lines, offset_sec, trans_mode, trans_lang, cached_rom, cached_tr, need_trans) = {
        let mut sl = state.server_lyrics.lock().unwrap();
        let ov_cfg = state.overlay.lock().unwrap().config.clone();
        let need = ov_cfg.trans_mode != "off"
            && !sl.lines.is_empty()
            && !sl.translating
            && (sl.trans_lang != ov_cfg.trans_lang || sl.translated.len() != sl.lines.len())
            && sl.lines.iter().any(|l| has_non_latin(&l.text));
        if need {
            sl.translating = true;
            sl.trans_lang = ov_cfg.trans_lang.clone();
        }
        (
            sl.lines.clone(),
            sl.offset_sec,
            ov_cfg.trans_mode,
            ov_cfg.trans_lang,
            sl.romanized.clone(),
            sl.translated.clone(),
            need,
        )
    };
    if need_trans {
        let st = Arc::clone(state);
        let tk = media.track_key.clone();
        let tl = trans_lang.clone();
        let texts: Vec<String> = lines.iter().map(|l| l.text.clone()).collect();
        thread::spawn(move || {
            let (_has_nl, rom, tr) = translate_and_romanize_lines(&st, &texts, &tl);
            let mut sl = st.server_lyrics.lock().unwrap();
            if sl.track_key == tk && sl.trans_lang == tl {
                sl.romanized = rom;
                sl.translated = tr;
            }
            sl.translating = false;
        });
    }
    let t = live_pos + offset_sec;
    let mut idx: isize = -1;
    for (i, line) in lines.iter().enumerate() {
        if line.time <= t {
            idx = i as isize;
        } else {
            break;
        }
    }

    let mut ov = state.overlay.lock().unwrap();
    ov.active = true;
    ov.playing = media.status == "Playing";
    ov.track_key = media.track_key.clone();
    ov.title = media.title.clone();
    ov.artist = media.artist.clone();
    ov.prev = if idx > 0 {
        lines[(idx - 1) as usize].text.clone()
    } else {
        String::new()
    };
    ov.curr = if idx >= 0 {
        let orig = &lines[idx as usize].text;
        let tr = cached_tr.get(idx as usize).map(|s| s.as_str()).unwrap_or("");
        if trans_mode == "replace" && !tr.is_empty() {
            tr.to_string()
        } else {
            orig.clone()
        }
    } else if !lines.is_empty() {
        "♪ ...".into()
    } else {
        media.title.clone()
    };
    ov.sub_curr = if idx >= 0 && trans_mode != "off" {
        let rom = cached_rom.get(idx as usize).map(|s| s.as_str()).unwrap_or("");
        let tr = cached_tr.get(idx as usize).map(|s| s.as_str()).unwrap_or("");
        match trans_mode.as_str() {
            "romanized" => rom.to_string(),
            "translated" => tr.to_string(),
            "both" => match (rom.is_empty(), tr.is_empty()) {
                (false, false) => format!("{} • {}", rom, tr),
                (false, true) => rom.to_string(),
                (true, false) => tr.to_string(),
                _ => String::new(),
            },
            _ => String::new(),
        }
    } else {
        String::new()
    };
    ov.next = if idx >= 0 && ((idx + 1) as usize) < lines.len() {
        lines[(idx + 1) as usize].text.clone()
    } else {
        String::new()
    };

    if idx >= 0 {
        let line = &lines[idx as usize];
        if let Some(ref ws) = line.words {
            ov.words = ws
                .iter()
                .map(|w| OverlayWord {
                    text: w.text.clone(),
                    state: if t >= w.end { 1 } else if t >= w.start { 2 } else { 0 },
                })
                .collect();
        } else {
            let split: Vec<&str> = line.text.split_whitespace().collect();
            let line_span = (line.end_time - line.time).max(0.8);
            let active_dur = line_span
                .min(split.len() as f64 * 0.42 + 0.6)
                .max(0.9);
            let raw_prog = (t - line.time) / active_dur;
            if raw_prog >= 1.0 {
                // Line finished: mark all words spoken so last word settles cleanly
                ov.words = split
                    .iter()
                    .map(|w| OverlayWord {
                        text: (*w).to_string(),
                        state: 1,
                    })
                    .collect();
            } else {
                let prog = raw_prog.clamp(0.0, 0.999);
                let w_idx = (prog * split.len() as f64).floor() as usize;
                ov.words = split
                    .iter()
                    .enumerate()
                    .map(|(wi, w)| OverlayWord {
                        text: (*w).to_string(),
                        state: if wi < w_idx { 1 } else if wi == w_idx { 2 } else { 0 },
                    })
                    .collect();
            }
        }

        // Duet / overlapping second active line support
        let mut duet_idx: Option<usize> = None;
        for (i, l) in lines.iter().enumerate() {
            if i != idx as usize && l.time <= t && t < l.end_time {
                duet_idx = Some(i);
                break;
            }
        }
        if let Some(di) = duet_idx {
            let dline = &lines[di];
            ov.curr2 = dline.text.clone();
            if let Some(ref ws) = dline.words {
                ov.words2 = ws
                    .iter()
                    .map(|w| OverlayWord {
                        text: w.text.clone(),
                        state: if t >= w.end { 1 } else if t >= w.start { 2 } else { 0 },
                    })
                    .collect();
            } else {
                ov.words2.clear();
            }
        } else {
            ov.curr2.clear();
            ov.words2.clear();
        }
    } else {
        ov.words.clear();
        ov.curr2.clear();
        ov.words2.clear();
    }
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
                        let mut m = state.media.lock().unwrap();
                        let prev_track = m.track_key.clone();
                        if parsed.active {
                            if parsed.cover.is_empty() && parsed.track_key == m.track_key {
                                parsed.cover = m.cover.clone();
                            }
                            let track_changed = !parsed.track_key.is_empty() && parsed.track_key != prev_track;
                            let title = parsed.title.clone();
                            let artist = parsed.artist.clone();
                            let tkey = parsed.track_key.clone();
                            *m = parsed;
                            drop(m);
                            if track_changed {
                                {
                                    let mut ov = state.overlay.lock().unwrap();
                                    ov.track_key = tkey;
                                    ov.title = title;
                                    ov.artist = artist;
                                    ov.prev.clear();
                                    ov.curr = "Memuat lirik...".into();
                                    ov.next.clear();
                                    ov.words.clear();
                                    ov.loading = true;
                                    ov.from_client = false;
                                }
                                sync_server_overlay_fallback(&state);
                            }
                        } else {
                            m.sessions = parsed.sessions;
                            m.active = false;
                        }
                    }
                }
            }
        }
        let _ = child.wait();
        *state.smtc_stdin.lock().unwrap() = None;
        thread::sleep(Duration::from_secs(2));
    });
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

fn send_http(s: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let hdr = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        content_type,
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

fn resolve_safe(root: &Path, req_path: &str) -> Option<PathBuf> {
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

    if method == "OPTIONS" {
        send_http(&mut s, "204 No Content", "text/plain", b"");
        return;
    }

    let mut content_len = 0usize;
    let mut host_hdr = String::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("host") {
                host_hdr = v.trim().to_string();
            }
        }
    }
    let mut body_bytes = buf[hdr_end..].to_vec();
    while body_bytes.len() < content_len && body_bytes.len() < 262_144 {
        match s.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => body_bytes.extend_from_slice(&tmp[..n]),
        }
    }

    let (raw_path, query_str) = raw_target.split_once('?').unwrap_or((raw_target, ""));
    let pathname = percent_decode_str(raw_path).decode_utf8_lossy().into_owned();
    let query = parse_query(query_str);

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
                        send_http(&mut s, "200 OK", "application/json", &raw[sep + 4..]);
                        return;
                    }
                }
            }
            if i + 1 < attempts {
                thread::sleep(Duration::from_millis(180));
            }
        }
        send_http(&mut s, "200 OK", "application/json", br#"{"active":false}"#);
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
        let body = serde_json::to_vec(&json!({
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
        send_http(&mut s, "200 OK", "application/json; charset=utf-8", &body);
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
        send_http(&mut s, "200 OK", "application/json", &body);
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
        send_http(&mut s, "200 OK", "application/json; charset=utf-8", &body);
        return;
    }

    if pathname.ends_with("/api/control") {
        let cmd = query.get("cmd").map(|s| s.as_str()).unwrap_or("");
        let pos = query.get("pos").map(|s| s.as_str()).unwrap_or("0");
        let val = query.get("val").map(|s| s.as_str()).unwrap_or("");
        let mut ok = false;
        if cmd == "scope" && !val.is_empty() {
            *state.media_scope.lock().unwrap() = val.to_string();
            {
                let mut ov = state.overlay.lock().unwrap();
                ov.prev.clear();
                ov.curr = "Memuat lirik...".into();
                ov.next.clear();
                ov.words.clear();
                ov.loading = true;
            }
            ok = send_smtc_command(state, &format!("scope:{}", val));
        } else if matches!(cmd, "playpause" | "play" | "pause" | "next" | "prev" | "refresh") {
            if cmd == "next" || cmd == "prev" {
                let mut ov = state.overlay.lock().unwrap();
                ov.prev.clear();
                ov.curr = "Memuat lirik...".into();
                ov.next.clear();
                ov.words.clear();
                ov.loading = true;
            }
            ok = send_smtc_command(state, cmd);
        } else if cmd == "toggle_clickthrough" {
            let mut ov = state.overlay.lock().unwrap();
            ov.config.click_through = !ov.config.click_through;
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
                    ok = send_smtc_command(state, &format!("seek:{}", sec));
                }
            }
        }
        let body = serde_json::to_vec(&json!({ "ok": ok })).unwrap_or_default();
        send_http(&mut s, "200 OK", "application/json", &body);
        return;
    }

    if pathname.ends_with("/api/lyrics") {
        let title = query.get("title").map(|s| s.as_str()).unwrap_or("");
        if title.is_empty() {
            send_http(&mut s, "200 OK", "application/json", br#"{"found":false}"#);
            return;
        }
        let artist = query.get("artist").map(|s| s.as_str()).unwrap_or("");
        let album = query.get("album").map(|s| s.as_str()).unwrap_or("");
        let duration = query.get("duration").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
        let fresh = query.get("fresh").map(|s| s == "1").unwrap_or(false);
        let result = find_best_lyrics(state, title, artist, duration, fresh, album);
        let body = serde_json::to_vec(&result).unwrap_or_default();
        send_http(&mut s, "200 OK", "application/json; charset=utf-8", &body);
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
                send_http(&mut s, "200 OK", "application/json; charset=utf-8", &body);
                return;
            }
        }
        send_http(&mut s, "400 Bad Request", "application/json", br#"{"ok":false}"#);
        return;
    }

    if pathname.ends_with("/api/overlay") {
        let action = query.get("action").map(|s| s.as_str()).unwrap_or("status");
        let mut running = is_overlay_running(state);
        if action == "on" || (action == "toggle" && !running) {
            running = start_overlay_process(state);
            if running && state.overlay.lock().unwrap().config.show_spectrum {
                wake_audio_bridge_if_needed(state);
            }
        } else if action == "off" || (action == "toggle" && running) {
            stop_overlay_process(state);
            running = false;
        }
        let avail = find_exe(&state.workspace, "lyrics-overlay.exe").is_some();
        let cfg = state.overlay.lock().unwrap().config.clone();
        let body = serde_json::to_vec(&json!({
            "running": running,
            "available": avail,
            "config": cfg,
        }))
        .unwrap_or_default();
        send_http(&mut s, "200 OK", "application/json", &body);
        return;
    }

    if pathname.ends_with("/api/overlay-state") {
        if method == "POST" {
            if let Ok(p) = serde_json::from_slice::<Value>(&body_bytes) {
                if let Some(cfg_val) = p.get("config") {
                    if let Ok(cfg) = serde_json::from_value::<OverlayConfig>(cfg_val.clone()) {
                        state.overlay.lock().unwrap().config = cfg.clone();
                        if let Ok(cfg_bytes) = serde_json::to_vec_pretty(&cfg) {
                            let _ = fs::write(state.workspace.join(".overlay-config.json"), cfg_bytes);
                        }
                    }
                }
                if let Some(off) = p.get("offsetSec").and_then(|v| v.as_f64()) {
                    state.server_lyrics.lock().unwrap().offset_sec = off;
                }
            }
            let body = serde_json::to_vec(&json!({ "ok": true, "running": is_overlay_running(state) })).unwrap_or_default();
            send_http(&mut s, "200 OK", "application/json", &body);
            return;
        }
        sync_server_overlay_fallback(state);
        let ov = state.overlay.lock().unwrap().clone();
        let mut val = serde_json::to_value(ov).unwrap_or(json!({}));
        if let Some(obj) = val.as_object_mut() {
            obj.insert("running".into(), json!(is_overlay_running(state)));
        }
        let body = serde_json::to_vec(&val).unwrap_or_default();
        send_http(&mut s, "200 OK", "application/json; charset=utf-8", &body);
        return;
    }

    if pathname.ends_with("/api/overlay-cover") {
        let (has_cov, cov_ver) = {
            let m = state.media.lock().unwrap();
            (!m.cover.is_empty(), m.cover_version)
        };
        if has_cov && cov_ver > 0 {
            let cache = state.cached_cover_rgba.lock().unwrap();
            if cache.0 == cov_ver && !cache.1.is_empty() {
                send_http(&mut s, "200 OK", "application/octet-stream", &cache.1);
                return;
            }
            drop(cache);
            if let Ok(bytes) = fs::read(state.workspace.join(".overlay-cover.rgba")) {
                *state.cached_cover_rgba.lock().unwrap() = (cov_ver, bytes.clone());
                send_http(&mut s, "200 OK", "application/octet-stream", &bytes);
                return;
            }
        }
        send_http(&mut s, "204 No Content", "application/octet-stream", b"");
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
        send_http(&mut s, "200 OK", "application/json", &body);
        return;
    }

    if pathname.ends_with("/api/overlay-feed") {
        sync_server_overlay_fallback(state);
        let m = state.media.lock().unwrap().clone();
        let ov = state.overlay.lock().unwrap().clone();
        let fetching = state.server_lyrics.lock().unwrap().fetching;
        let cfg = &ov.config;
        let words_enc = ov
            .words
            .iter()
            .map(|w| format!("{}\x1f{}", clean_line(&w.text).replace('\x1f', ""), w.state))
            .collect::<Vec<_>>()
            .join("\t");
        let words2_enc = ov
            .words2
            .iter()
            .map(|w| format!("{}\x1f{}", clean_line(&w.text).replace('\x1f', ""), w.state))
            .collect::<Vec<_>>()
            .join("\t");
        let auth_active = m.active || ov.active;
        let auth_playing = if m.active { m.status == "Playing" } else { ov.playing };
        let auth_title = if m.active && !m.title.is_empty() { &m.title } else { &ov.title };
        let auth_artist = if m.active && !m.artist.is_empty() { &m.artist } else { &ov.artist };
        let cov_ver = if !m.cover.is_empty() { m.cover_version } else { 0 };
        let b = |v: bool| if v { 1 } else { 0 };
        let payload = [
            format!("active={}", b(auth_active)),
            format!("playing={}", b(auth_playing)),
            format!("loading={}", b(ov.loading || fetching)),
            format!("title={}", clean_line(auth_title)),
            format!("artist={}", clean_line(auth_artist)),
            format!("cover_version={}", cov_ver),
            format!("prev={}", clean_line(&ov.prev)),
            format!("curr={}", clean_line(&ov.curr)),
            format!("curr2={}", clean_line(&ov.curr2)),
            format!("sub_curr={}", clean_line(&ov.sub_curr)),
            format!("next={}", clean_line(&ov.next)),
            format!("words={}", words_enc),
            format!("words2={}", words2_enc),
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
        ]
        .join("\n");
        send_http(&mut s, "200 OK", "text/plain; charset=utf-8", payload.as_bytes());
        return;
    }

    // Static files
    let www_root = state.workspace.join("../..");
    let is_port_80 = host_hdr.ends_with(":80") || !host_hdr.contains(":19847");
    let (first_root, second_root) = if is_port_80 {
        (www_root.as_path(), state.workspace.as_path())
    } else {
        (state.workspace.as_path(), www_root.as_path())
    };
    let req_clean = if pathname == "/" { "/index.html" } else { pathname.as_str() };
    let mut target = resolve_safe(first_root, req_clean).or_else(|| resolve_safe(second_root, req_clean));
    if let Some(ref p) = target {
        if p.is_dir() {
            let idx = p.join("index.html");
            target = Some(if idx.is_file() { idx } else { state.workspace.join("index.html") });
        }
    }
    if let Some(p) = target {
        if p.is_file() {
            if let Ok(bytes) = fs::read(&p) {
                send_http(&mut s, "200 OK", mime_for(&p), &bytes);
                return;
            }
        }
    }
    send_http(&mut s, "404 Not Found", "text/plain", b"Not Found");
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
    let mut initial_overlay = OverlayState::default();
    if let Ok(bytes) = fs::read(workspace.join(".overlay-config.json")) {
        if let Ok(cfg) = serde_json::from_slice::<OverlayConfig>(&bytes) {
            initial_overlay.config = cfg;
        }
    }
    let state = Arc::new(AppState {
        workspace,
        media: Mutex::new(MediaState::default()),
        overlay: Mutex::new(initial_overlay),
        server_lyrics: Mutex::new(ServerLyricsState::default()),
        lyrics_cache: Mutex::new(LyricsCache::new()),
        translation_cache: Mutex::new(LyricsCache::new()),
        media_scope: Mutex::new("music".into()),
        cached_cover_rgba: Mutex::new((0, Vec::new())),
        last_studio_heartbeat_ms: AtomicU64::new(now_ms()),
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
        let studio_active = now_ms().saturating_sub(hib_state.last_studio_heartbeat_ms.load(Ordering::Relaxed)) < 8000;
        let overlay_needs_audio = is_overlay_running(&hib_state) && hib_state.overlay.lock().unwrap().config.show_spectrum;
        if !studio_active && !overlay_needs_audio {
            if !hib_state.audio_hibernated.load(Ordering::Relaxed) {
                stop_audio_bridge_for_hibernation(&hib_state);
            }
        } else {
            wake_audio_bridge_if_needed(&hib_state);
        }
    });

    if let Ok(web_listener) = TcpListener::bind("0.0.0.0:80") {
        let st = Arc::clone(&state);
        thread::spawn(move || serve_listener(web_listener, st));
    }

    let bridge_listener = TcpListener::bind("127.0.0.1:19847").expect("Failed to bind 127.0.0.1:19847");
    serve_listener(bridge_listener, state);
}
