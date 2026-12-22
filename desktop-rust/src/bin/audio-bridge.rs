//! WASAPI loopback audio bridge.
//!
//! Endpoints (127.0.0.1:19848 only):
//!   GET /stream  persistent binary stream of frames (Studio, ~60 fps, no per-frame HTTP overhead)
//!   GET /low-stream  persistent stream of 256-byte frames, ~60 fps (game overlay)
//!   GET /low     256 raw bytes of the lowest FFT bins (game overlay, cheap)
//!   GET /bass    5 comma-separated bass bands (legacy)
//!   GET /        JSON {active,sampleRate,device,freq[2048],wave[256]} (legacy fallback)
//!
//! Binary frame layout (little endian):
//!   b"CBA1" | sample_rate u32 | n_freq u16 | n_wave u16 | freq[n_freq] u8 | wave[n_wave] u8

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::VecDeque;
use std::f32::consts::PI;
use std::fmt::Write as FmtWrite;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::SampleFormat;
use rustfft::{num_complex::Complex, FftPlanner};

const FFT_SIZE: usize = 8192;
const OUT_FREQ_BINS: usize = 2048;
const OUT_WAVE_BINS: usize = 256;
const LOW_BINS: usize = 256;
const FRAME_HEADER: usize = 12;
const FRAME_LEN: usize = FRAME_HEADER + OUT_FREQ_BINS + OUT_WAVE_BINS;
const ACTIVE_WINDOW_MS: u64 = 2000;
const MAX_STREAMS: usize = 4;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct AudioBuffer {
    ring: VecDeque<f32>,
    sample_rate: u32,
    device_name: String,
    last_push_ms: u64,
}

impl AudioBuffer {
    fn push_frames<I: Iterator<Item = f32>>(&mut self, samples: I) {
        self.last_push_ms = now_ms();
        self.ring.extend(samples);
        let len = self.ring.len();
        if len > FFT_SIZE {
            self.ring.drain(..len - FFT_SIZE);
        }
    }
}

/// Latest DSP output shared with the HTTP workers.
struct Shared {
    frame: Mutex<Vec<u8>>,
    frame_seq: AtomicU64,
    json: Mutex<String>,
    low: Mutex<[u8; LOW_BINS]>,
    bass: Mutex<[u8; 5]>,
    last_full_req: AtomicU64,
    last_json_req: AtomicU64,
    last_low_req: AtomicU64,
    open_streams: AtomicUsize,
}

/// Only browser pages served from this machine (or our own extension) may read the data.
fn header_value<'a>(req: &'a str, name: &str) -> Option<&'a str> {
    req.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.trim().eq_ignore_ascii_case(name) {
            Some(v.trim())
        } else {
            None
        }
    })
}

fn is_local_origin(origin: &str) -> bool {
    if origin.starts_with("chrome-extension://") {
        return true;
    }
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    let Some(rest) = rest else { return false };
    let host = if rest.starts_with('[') {
        rest.split(']').next().map(|h| &rest[..h.len() + 1]).unwrap_or(rest)
    } else {
        rest.split([':', '/']).next().unwrap_or(rest)
    };
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

/// Returns Err(()) when a browser from a foreign site is calling, Ok(cors header) otherwise.
fn cors_header(req: &str) -> Result<String, ()> {
    match header_value(req, "Origin") {
        Some(o) if is_local_origin(o) => Ok(format!("Access-Control-Allow-Origin: {o}\r\nVary: Origin\r\n")),
        Some(_) => Err(()),
        None => {
            if header_value(req, "Sec-Fetch-Site").map_or(false, |v| v.eq_ignore_ascii_case("cross-site")) {
                Err(())
            } else {
                Ok(String::new())
            }
        }
    }
}

fn respond(s: &mut TcpStream, status: &str, ctype: &str, cors: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\n{cors}Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = s.write_all(head.as_bytes());
    let _ = s.write_all(body);
    let _ = s.flush();
}

fn open_default_device() -> (cpal::Device, cpal::SupportedStreamConfig, String) {
    loop {
        let host = cpal::default_host();
        if let Some(device) = host.default_output_device() {
            if let Ok(cfg) = device.default_output_config() {
                let name = device.name().unwrap_or_else(|_| "System Loopback".to_string());
                return (device, cfg, name);
            }
        }
        // No output device yet (e.g. headset unplugged during boot): wait instead of crashing.
        thread::sleep(Duration::from_secs(2));
    }
}

fn serve_stream(mut s: TcpStream, shared: Arc<Shared>, cors: String, low: bool) {
    if shared.open_streams.fetch_add(1, Ordering::SeqCst) >= MAX_STREAMS {
        shared.open_streams.fetch_sub(1, Ordering::SeqCst);
        respond(&mut s, "503 Service Unavailable", "text/plain", &cors, b"too many streams");
        return;
    }
    let _ = s.set_nodelay(true);
    let _ = s.set_write_timeout(Some(Duration::from_millis(1500)));
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n{cors}Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
    );
    let mut last_seq = 0u64;
    let mut buf = Vec::with_capacity(FRAME_LEN);
    if s.write_all(head.as_bytes()).is_ok() {
        loop {
            let active = if low { &shared.last_low_req } else { &shared.last_full_req };
            active.store(now_ms(), Ordering::Relaxed);
            let seq = shared.frame_seq.load(Ordering::Acquire);
            if seq != last_seq {
                last_seq = seq;
                buf.clear();
                if low {
                    buf.extend_from_slice(&*shared.low.lock().unwrap());
                } else {
                    buf.extend_from_slice(&shared.frame.lock().unwrap());
                }
                let want = if low { LOW_BINS } else { FRAME_LEN };
                if buf.len() == want && s.write_all(&buf).is_err() {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(4));
        }
    }
    shared.open_streams.fetch_sub(1, Ordering::SeqCst);
}

fn main() {
    let audio = Arc::new(Mutex::new(AudioBuffer {
        ring: VecDeque::from(vec![0.0f32; FFT_SIZE]),
        sample_rate: 48000,
        device_name: String::from("System Loopback"),
        last_push_ms: now_ms(),
    }));

    let (device, supported, dev_name) = open_default_device();
    let sample_rate = supported.sample_rate().0;
    let channels = (supported.channels() as usize).max(1);
    let sample_format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();

    {
        let mut guard = audio.lock().unwrap();
        guard.sample_rate = sample_rate;
        guard.device_name = dev_name.clone();
    }

    // Exit when the Windows default output device changes (Bluetooth headset etc.);
    // cobra-backend restarts the bridge on the new device within a few seconds.
    let initial_dev_name = dev_name;
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(2500));
        if let Some(cur_dev) = cpal::default_host().default_output_device() {
            if let Ok(cur_name) = cur_dev.name() {
                if cur_name != initial_dev_name {
                    std::process::exit(0);
                }
            }
        }
    });

    // A failed stream never recovers by itself (sleep, sample-rate change, driver reset) and used to
    // leave the spectrum dead until restart. cobra-backend respawns the bridge within seconds.
    let err_fn = |err| {
        eprintln!("Stream error: {err}");
        std::process::exit(1);
    };
    let stream_audio = Arc::clone(&audio);
    let stream = match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            &config,
            move |data: &[f32], _| {
                if let Ok(mut g) = stream_audio.lock() {
                    g.push_frames(
                        data.chunks(channels)
                            .map(|f| f.iter().copied().sum::<f32>() / f.len() as f32),
                    );
                }
            },
            err_fn,
            None,
        ),
        SampleFormat::I16 => device.build_input_stream(
            &config,
            move |data: &[i16], _| {
                if let Ok(mut g) = stream_audio.lock() {
                    g.push_frames(data.chunks(channels).map(|f| {
                        f.iter().map(|&v| v as f32 / i16::MAX as f32).sum::<f32>() / f.len() as f32
                    }));
                }
            },
            err_fn,
            None,
        ),
        other => {
            eprintln!("Unsupported sample format: {other:?}");
            std::process::exit(1);
        }
    };
    let Ok(stream) = stream else {
        eprintln!("Failed to open loopback stream");
        std::process::exit(1);
    };
    if stream.play().is_err() {
        std::process::exit(1);
    }

    let shared = Arc::new(Shared {
        frame: Mutex::new(Vec::with_capacity(FRAME_LEN)),
        frame_seq: AtomicU64::new(0),
        json: Mutex::new(String::from("{\"active\":true}")),
        low: Mutex::new([0u8; LOW_BINS]),
        bass: Mutex::new([0u8; 5]),
        last_full_req: AtomicU64::new(now_ms()),
        last_json_req: AtomicU64::new(0),
        last_low_req: AtomicU64::new(0),
        open_streams: AtomicUsize::new(0),
    });

    // DSP worker: ~60 Hz while somebody listens, sleeps otherwise.
    let dsp = Arc::clone(&shared);
    let dsp_audio = Arc::clone(&audio);
    thread::spawn(move || {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);
        let hann: Vec<f32> = (0..FFT_SIZE)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / (FFT_SIZE - 1) as f32).cos()))
            .collect();
        let mut samples = vec![0.0f32; FFT_SIZE];
        let mut fft_buf = vec![Complex::new(0.0f32, 0.0f32); FFT_SIZE];
        let mut smoothed_freq = vec![0.0f32; OUT_FREQ_BINS];
        let mut freq_bytes = vec![0u8; OUT_FREQ_BINS];
        let mut wave_bytes = vec![0u8; OUT_WAVE_BINS];
        let mut frame = Vec::with_capacity(FRAME_LEN);
        let mut json_scratch = String::with_capacity(12288);
        let norm = 2.0 / FFT_SIZE as f32;
        let (min_db, max_db) = (-95.0f32, -16.0f32);
        let db_range = max_db - min_db;

        loop {
            let t_now = now_ms();
            let recent = |a: &AtomicU64| t_now.saturating_sub(a.load(Ordering::Relaxed)) < ACTIVE_WINDOW_MS;
            let full_active = recent(&dsp.last_full_req) || recent(&dsp.last_json_req);
            let json_active = recent(&dsp.last_json_req);
            let low_active = recent(&dsp.last_low_req);

            if !full_active && !low_active {
                thread::sleep(Duration::from_millis(220));
                continue;
            }

            let (sr, dev) = {
                let mut g = dsp_audio.lock().unwrap();
                // WASAPI loopback delivers nothing at all while the system is silent. Without this
                // the last samples stay in the buffer and the bars freeze mid-air after a pause.
                if t_now.saturating_sub(g.last_push_ms) > 90 {
                    g.ring.iter_mut().for_each(|v| *v = 0.0);
                }
                for (dst, &src) in samples.iter_mut().zip(g.ring.iter()) {
                    *dst = src;
                }
                (g.sample_rate, if json_active { g.device_name.clone() } else { String::new() })
            };

            for i in 0..FFT_SIZE {
                fft_buf[i] = Complex::new(samples[i] * hann[i], 0.0);
            }
            fft.process(&mut fft_buf);

            // Overlay-only mode needs just the lowest bins: skip the rest of the work.
            let calc_bins = if full_active { OUT_FREQ_BINS } else { LOW_BINS };
            for b in 0..calc_bins {
                let mag = fft_buf[b].norm() * norm;
                let db = 20.0 * (mag + 1e-7).log10();
                let scaled = ((db - min_db) / db_range).clamp(0.0, 1.0);
                smoothed_freq[b] = smoothed_freq[b] * 0.45 + scaled * 0.55;
                freq_bytes[b] = (smoothed_freq[b] * 255.0) as u8;
            }

            {
                let mut low = dsp.low.lock().unwrap();
                low.copy_from_slice(&freq_bytes[..LOW_BINS]);
            }
            let bass_ranges: [(usize, usize); 5] = [(3, 7), (7, 13), (13, 21), (21, 31), (31, 43)];
            let mut b5 = [0u8; 5];
            for (idx, (lo, hi)) in bass_ranges.iter().enumerate() {
                b5[idx] = freq_bytes[*lo..*hi].iter().copied().max().unwrap_or(0);
            }
            *dsp.bass.lock().unwrap() = b5;

            if full_active {
                let step = FFT_SIZE / OUT_WAVE_BINS;
                for (i, w) in wave_bytes.iter_mut().enumerate() {
                    let chunk = &samples[i * step..(i + 1) * step];
                    let peak = chunk.iter().fold(0.0f32, |m, s| m.max(s.abs()));
                    *w = (peak.clamp(0.0, 1.0) * 255.0) as u8;
                }

                frame.clear();
                frame.extend_from_slice(b"CBA1");
                frame.extend_from_slice(&sr.to_le_bytes());
                frame.extend_from_slice(&(OUT_FREQ_BINS as u16).to_le_bytes());
                frame.extend_from_slice(&(OUT_WAVE_BINS as u16).to_le_bytes());
                frame.extend_from_slice(&freq_bytes);
                frame.extend_from_slice(&wave_bytes);
                {
                    let mut f = dsp.frame.lock().unwrap();
                    f.clear();
                    f.extend_from_slice(&frame);
                }

                if json_active {
                    let escaped_dev = dev.replace('\\', "\\\\").replace('"', "\\\"");
                    json_scratch.clear();
                    let _ = write!(
                        json_scratch,
                        "{{\"active\":true,\"sampleRate\":{sr},\"device\":\"{escaped_dev}\",\"freq\":["
                    );
                    for (i, &v) in freq_bytes.iter().enumerate() {
                        if i > 0 {
                            json_scratch.push(',');
                        }
                        let _ = write!(json_scratch, "{v}");
                    }
                    json_scratch.push_str("],\"wave\":[");
                    for (i, &v) in wave_bytes.iter().enumerate() {
                        if i > 0 {
                            json_scratch.push(',');
                        }
                        let _ = write!(json_scratch, "{v}");
                    }
                    json_scratch.push_str("]}");
                    let mut j = dsp.json.lock().unwrap();
                    j.clear();
                    j.push_str(&json_scratch);
                }
            }

            dsp.frame_seq.fetch_add(1, Ordering::Release);
            thread::sleep(Duration::from_millis(16));
        }
    });

    let listener = TcpListener::bind("127.0.0.1:19848").expect("Failed to bind 127.0.0.1:19848");
    println!("WASAPI Audio Bridge listening on http://127.0.0.1:19848");

    let (tx, rx) = mpsc::channel::<TcpStream>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..4 {
        let rx_worker = Arc::clone(&rx);
        let sh = Arc::clone(&shared);
        thread::spawn(move || loop {
            let Ok(mut s) = rx_worker.lock().unwrap().recv() else {
                break;
            };
            let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
            let mut buf = [0u8; 4096];
            let mut total = 0usize;
            while total < buf.len() {
                match s.read(&mut buf[total..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        total += n;
                        if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
            let req = String::from_utf8_lossy(&buf[..total]).into_owned();
            let Ok(cors) = cors_header(&req) else {
                respond(&mut s, "403 Forbidden", "text/plain", "", b"Forbidden");
                continue;
            };
            let target = req.split_whitespace().nth(1).unwrap_or("/");
            let path = target.split('?').next().unwrap_or("/");

            if req.starts_with("OPTIONS ") {
                let head = format!(
                    "HTTP/1.1 204 No Content\r\n{cors}Access-Control-Allow-Methods: GET, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(head.as_bytes());
                continue;
            }
            match path {
                "/stream" | "/low-stream" => {
                    let low = path == "/low-stream";
                    let sh2 = Arc::clone(&sh);
                    // Long-lived: give it its own thread so the pool stays free.
                    thread::spawn(move || serve_stream(s, sh2, cors, low));
                }
                "/low" => {
                    sh.last_low_req.store(now_ms(), Ordering::Relaxed);
                    let low = *sh.low.lock().unwrap();
                    respond(&mut s, "200 OK", "application/octet-stream", &cors, &low);
                }
                "/bass" => {
                    sh.last_low_req.store(now_ms(), Ordering::Relaxed);
                    let b = *sh.bass.lock().unwrap();
                    let body = format!("{},{},{},{},{}", b[0], b[1], b[2], b[3], b[4]);
                    respond(&mut s, "200 OK", "text/plain", &cors, body.as_bytes());
                }
                _ => {
                    sh.last_json_req.store(now_ms(), Ordering::Relaxed);
                    let body = sh.json.lock().unwrap().clone();
                    respond(&mut s, "200 OK", "application/json", &cors, body.as_bytes());
                }
            }
        });
    }

    for stream in listener.incoming().flatten() {
        let _ = tx.send(stream);
    }
}
