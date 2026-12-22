# 🧠 Analisa Sistem & Arsitektur Cobra Audio

Dokumen ini merangkum arsitektur teknis, alur data real-time, serta optimasi performa pada sistem **Cobra Audio**.

---

## 1. Arsitektur 4-Layer

| Layer | Komponen | Bahasa / Teknologi | Peran Utama |
| :--- | :--- | :--- | :--- |
| **Audio Engine** | `desktop-rust/src/bin/audio-bridge.rs` | Rust (`cpal`, `rustfft`) | Menangkap audio output Windows via WASAPI Loopback, menghitung FFT 8192-point, dan melayani data spektrum di `http://127.0.0.1:19848`. |
| **Media & Lyrics Bridge** | `cobra-backend.rs` + `smtc-worker.ps1` (cadangan: `server.js`) | Rust + PowerShell WinRT | Membaca Windows SMTC (*title, artist, album, cover art, timeline*), melakukan *music-priority scoring*, mengambil lirik paralel (Unison, LRCLIB, KuGou), dan melayani API di `http://127.0.0.1:19847`. |
| **Desktop Launcher** | `desktop-rust/src/bin/studio-launcher.rs` (`Cobra Audio.exe`) | Rust + Win32 API | Menjalankan `cobra-backend.exe`, membuka jendela aplikasi mandiri bebas address bar, dan menjaga *single-instance focus*. |
| **Game Lyrics Overlay** | `desktop-rust/src/bin/lyrics-overlay.rs` + `src/overlay/*` | Rust (`eframe`/`egui`) + Win32 GDI | Jendela transparan *always-on-top* dengan *Real Backdrop Blur*, 3–12 bar spectrum, font **Satoshi + CJK**, dan animasi kata per kata. |
| **Studio Web UI** | `index.html`, `style.css`, `app.js` | HTML5 Canvas, CSS Liquid Glass, JS | Visualizer spektrum penuh, panel pengaturan, dan manajemen preset (CRUD) berbasis `localStorage`. |

---

## 2. Alur Data Real-Time
1. **Audio Spectrum**: `audio-bridge.exe` → koneksi persisten `/stream` (Studio) dan `/low-stream` (overlay).
2. **Metadata & Cover**: `smtc-worker.ps1` → `stdout` JSON ke `server.js` → `latestMedia` + file `.overlay-cover.rgba` (`96×96` center-cropped) → `/api/overlay-feed` & `/api/overlay-cover`.
3. **Sinkronisasi Lirik**: backend bertanya ke semua penyedia sekaligus dan langsung memakai hasil yang sudah bagus. Overlay mengunduh lirik sekali per lagu (`/api/overlay-lyrics`, dipicu perubahan `lyrics_version`), lalu menganimasikannya dari jam lokal.

---

## 3. Optimasi Resource & Stabilitas
- **Auto-Hibernation**: Saat Cobra Studio di-minimize/ditutup (`> 8 detik`) dan spectrum overlay dimatikan, `server.js` otomatis menghentikan `audio-bridge.exe` dan `app.js` menghentikan *render loop* (`~0%` CPU).
- **Skala lewat mesh**: teks di-*layout* pada satu ukuran dan diskalakan sebagai mesh, jadi animasi tidak membuat ulang glyph di setiap frame. Font CJK (10–20 MB per berkas) dimuat hanya saat lagunya butuh.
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
- `GET /low-stream`: koneksi persisten berisi frame 256 byte (~60 fps) untuk overlay. Saat sistem hening, bridge mengirim nol supaya bar turun, bukan membeku.

## 6. Overlay: aturan penting
- **Thread terpisah**: `ui`, `feed`, `spectrum`, `input` (hotkey, tembus klik, drag; 14 ms), dan `blur`. Jangan memindahkan hotkey atau screen capture ke thread lain yang bisa menunggu jaringan.
- **Gaya window** diatur di `overlay/win.rs`, bukan lewat winit: `WS_EX_NOACTIVATE` membuat overlay tidak pernah mencuri fokus game.
- **Warna semi-transparan** selalu lewat `paint::rgba`. `Color32::from_rgba_unmultiplied` membuat alpha kecil terlalu terang.
- **Blur** menempel ke koordinat layar, bukan window. `overlay/dda.rs` menangkap layar lewat DXGI Desktop Duplication di GPU yang memegang monitor, mengecilkannya dengan mipmap, dan hanya membaca gambar kecilnya (~1 ms). Kalau tidak tersedia (layar diputar, mode berganti), `blur.rs` memakai GDI (7–11 ms, dibatasi ~10% waktu) dan mencoba GPU lagi tiap 5 detik. Kalau satu update GPU makan lebih dari 3 ms (GPU penuh oleh game), `next_due` memperlambat blur sendiri. Setting: `blurFps` (0 = ikuti monitor) dan `blurQuality`. Ukur biayanya dengan `cargo test --release --bin lyrics-overlay -- --ignored --nocapture blur_cost`.
- **Bangunkan UI** dengan `request_repaint_after(1 ns)`, bukan `request_repaint()`, yang selalu menggambar dua frame.
- **Batas FPS**: egui mengurangi satu frame (1/60 dtk) dari `request_repaint_after`. Tanpa koreksi di akhir `update()`, batas FPS tidak berlaku.
- **Sumber lagu**: `publish_media` memilih antara Windows (`smtc-worker.ps1`) dan ekstensi browser (`/api/now-playing`), aturannya di `prefer_ext`. Tombol kontrol dikirim ke sumber yang sama; ekstensi menunggunya lewat `/api/ext-poll` (20 dtk, thread sendiri). `coverVersion` dihitung backend, bukan worker. Cover kosong lebih dari 4 detik dicari di iTunes. Fallback `server.js` tidak mendukung ekstensi. Hydrogen Round 64+ memakai endpoint yang sama tanpa ekstensi (`app: "Hydrogen"`), dan hanya selama event bernama `Local\CobraAudio.19847` milik backend ada (`announce`); jangan ganti nama event itu tanpa mengubah `NowPlaying.cs` di Hydrogen.
- **Satu pilihan lirik**: Studio mengirim lirik yang tampil di sana ke `/api/overlay-lyrics`, jadi overlay tidak pernah memakai versi lain. Tanpa Studio, backend mencari sendiri dan **mengulang pencarian saat durasi lagu baru diketahui** (`ServerLyricsState.duration`); tanpa itu, versi lagu yang salah bisa terpilih dan melenceng belasan detik.
- **Waktu lirik**: baris masuk `LEAD` (0,24 dtk) lebih awal supaya sudah diam saat vokal mulai, tapi tidak sebelum kata terakhir baris sebelumnya selesai (`Line::shows_at`). Kata menyala `WORD_LEAD` lebih awal. Studio dan overlay memakai jam yang sama: koreksi 15% per laporan, lompat kalau selisihnya besar.
- **Config**: backend pemiliknya (`.overlay-config.json`). Studio memuatnya sekali lalu hanya mengirim perubahan pengguna. Setting baru ditambahkan di `OVERLAY_FIELDS` (`app.js`), `OverlayConfig` + feed (`cobra-backend.rs`), dan `parse_feed` (`overlay/net.rs`).
- **Posisi drag** disimpan di `.overlay-pos` dan kembali ke awal saat posisi diganti atau di-reset.
- **Terjemahan / romanisasi**: hanya untuk lirik non-Latin dan hanya saat dinyalakan. Teks lirik dikirim ke Google Translate.
- Backend keluar sendiri setelah 10 menit tanpa Studio maupun overlay.

## 7. Studio: aturan performa dan pengaturan
- **Panel lirik**: setiap baris adalah satu teks biasa; hanya baris aktif yang dipecah per kata. Baris di luar layar dilewati browser (`content-visibility: auto`), dan pergantian baris hanya menyentuh ±2 baris. Jangan kembalikan `filter: blur()` atau `will-change` per baris/kata: 120 baris membuat FPS maksimal turun dari 600+ ke 38. Efek buram memakai `text-shadow` dengan teks transparan, yang digambar sekali.
- **Blur Aplikasi** (`data-app-blur` di `<html>`: `full`, `light`, `off`): disimpan di `cobra_audio_app_blur`, sengaja di luar preset. Mode otomatis turun ke `light` kalau frame terus-menerus lambat (`watchSmoothness`).
- **Pengaturan**: setiap bagian adalah `<details class="group" data-group="...">`. Kontrol baru cukup ditaruh di `.group-body`; pencarian, buka/tutup semua, dan penyimpanan kondisi lipat ikut otomatis. Sakelar utama sebuah bagian memakai class `group-switch` di `<summary>`.
