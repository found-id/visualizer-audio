# 🧠 Analisa Sistem & Arsitektur Cobra Audio

Dokumen ini merangkum arsitektur teknis, alur data real-time, serta optimasi performa pada sistem **Cobra Audio**.

---

## 1. Arsitektur 4-Layer

| Layer | Komponen | Bahasa / Teknologi | Peran Utama |
| :--- | :--- | :--- | :--- |
| **Audio Engine** | `desktop-rust/src/bin/audio-bridge.rs` | Rust (`cpal`, `rustfft`) | Menangkap audio output Windows via WASAPI Loopback, menghitung FFT 8192-point, dan melayani data spektrum di `http://127.0.0.1:19848`. |
| **Media & Lyrics Bridge** | `server.js` + `smtc-worker.ps1` | Node.js + PowerShell WinRT | Membaca Windows SMTC (*title, artist, album, cover art, timeline*), melakukan *music-priority scoring*, mengambil lirik paralel (Unison, LRCLIB, KuGou), dan melayani API di `http://127.0.0.1:19847`. |
| **Desktop Launcher** | `desktop-rust/src/bin/studio-launcher.rs` (`Cobra Audio.exe`) | Rust + Win32 API | Menjalankan `server.js`, membuka jendela aplikasi mandiri bebas address bar, dan menjaga *single-instance focus*. |
| **Game Lyrics Overlay** | `desktop-rust/src/bin/lyrics-overlay.rs` | Rust (`eframe`/`egui`) + Win32 GDI | Jendela transparan *always-on-top* dengan *Real Backdrop Blur*, 3–12 bar spectrum, font **Satoshi + CJK**, dan animasi kata per kata. |
| **Studio Web UI** | `index.html`, `style.css`, `app.js` | HTML5 Canvas, CSS Liquid Glass, JS | Visualizer spektrum penuh, panel pengaturan, dan manajemen preset (CRUD) berbasis `localStorage`. |

---

## 2. Alur Data Real-Time
1. **Audio Spectrum**: `audio-bridge.exe` → HTTP JSON (`127.0.0.1:19848`) → dikonsumsi oleh `app.js` (saat Studio aktif) dan `lyrics-overlay.exe` (3–12 bar logaritmik Bass–High Voice).
2. **Metadata & Cover**: `smtc-worker.ps1` → `stdout` JSON ke `server.js` → `latestMedia` + file `.overlay-cover.rgba` (`96×96` center-cropped) → `/api/overlay-feed` & `/api/overlay-cover`.
3. **Sinkronisasi Lirik**: `server.js` melakukan *fast-path race* ke Unison, LRCLIB, dan KuGou (`~200–600ms`), lalu menyalurkan lirik ke `app.js` dan `lyrics-overlay.exe`.

---

## 3. Optimasi Resource & Stabilitas
- **Auto-Hibernation**: Saat Cobra Studio di-minimize/ditutup (`> 8 detik`) dan spectrum overlay dimatikan, `server.js` otomatis menghentikan `audio-bridge.exe` dan `app.js` menghentikan *render loop* (`~0%` CPU).
- **Galley Caching (`lyrics-overlay.rs`)**: Setiap kata lirik hanya di-*shape* 1 kali menggunakan `Color32::PLACEHOLDER` dan `base_w` slot tetap agar tidak menggeser kata di sebelahnya.
- **Anti-Blink Track Sync**: `/api/overlay-feed` selalu membaca judul/artis langsung dari `latestMedia` SMTC dan langsung me-reset state saat `trackKey` berubah.

---

## 4. Keamanan Jaringan
- **Loopback only**: `cobra-backend.exe`, `server.js`, dan `audio-bridge.exe` hanya mendengarkan di `127.0.0.1`. Listener lama `0.0.0.0:80` (yang membagikan seluruh `laragon/www` ke jaringan) sudah dihapus.
- **File statis terbatas**: hanya aset publik di folder ini. Folder bertitik (`.git`, `.desktop-profile` berisi cookie browser, `.overlay-config.json`), `desktop-rust/`, `bin/`, dan `browser-extension/` tidak pernah disajikan.
- **Origin & Host check**: request dari situs lain (`Origin` asing, `Sec-Fetch-Site: cross-site`) dan Host non-loopback (DNS rebinding) ditolak `403`. CORS hanya memantulkan origin lokal / ekstensi Chrome.
- **Apache Laragon**: `.htaccess` membatasi folder ini ke `Require local` dan memblokir file privat; `media-bridge.php` menolak klien non-lokal.

## 5. Protokol Audio
- `GET /stream` (`127.0.0.1:19848`): satu koneksi persisten berisi frame biner ~60 fps — `"CBA1" | sampleRate u32 | nFreq u16 | nWave u16 | freq[] | wave[]` (little endian). Menggantikan ~60 request JSON per detik dari Studio.
- `GET /low`: 256 byte bin FFT terendah untuk spektrum Game Overlay. Saat hanya overlay yang aktif, bridge cukup menghitung 256 bin dan tidak membuat JSON sama sekali.
- `GET /` (JSON) dan `GET /bass` tetap ada untuk kompatibilitas.
