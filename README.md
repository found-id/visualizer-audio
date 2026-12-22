# 🐍 Cobra Audio — High-End Audio Spectrum Visualizer & Game Lyrics Overlay

<p align="center">
  <img src="assets/icon.png" alt="Cobra Audio Logo" width="140" style="border-radius: 24px; box-shadow: 0 14px 40px rgba(0,0,0,0.6);" />
</p>

<p align="center">
  <b>Studio Visualisasi Spektrum Audio Real-Time, Sinkronisasi Lirik Kata-per-Kata & Native Game Lyrics Overlay</b>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Status-Active%20Production-00e676?style=for-the-badge" alt="Status" />
  <img src="https://img.shields.io/badge/Platform-Windows%2010%2F11-0284c7?style=for-the-badge" alt="Platform" />
  <img src="https://img.shields.io/badge/Engine-Rust%20%2B%20Node.js%20%2B%20Canvas-9333ea?style=for-the-badge" alt="Engine" />
  <img src="https://img.shields.io/badge/Overlay-Real%20Backdrop%20Blur-f59e0b?style=for-the-badge" alt="Overlay" />
</p>

---

## ✨ Fitur Utama

- **⚡ Zero-Latency WASAPI Loopback (`audio-bridge.rs`)**: Menangkap audio sistem Windows secara langsung tanpa virtual audio cable, dengan FFT 8192-point presisi tinggi.
- **🎮 Native Game Lyrics Overlay (`lyrics-overlay.rs`)**:
  - **Real Backdrop Blur & Liquid Glass**: Memburamkan layar nyata di belakang panel kontrol & latar teks lirik secara real-time.
  - **3–12 Bar Bass-to-High-Voice Spectrum**: Visual spektrum mini responsif langsung di control bar overlay.
  - **Font Satoshi + CJK Fallback**: Mendukung penuh lirik berbahasa Inggris, Indonesia, Mandarin, Jepang, dan Korea.
  - **Preset Bawaan & CRUD Manajemen Preset**: Simpan, perbarui, rename, dan hapus preset kustom Anda sendiri.
- **⚙️ Pengaturan yang Rapi**: Semua opsi dikelompokkan, bisa dilipat, dan bisa dicari. Kalau terasa berat, turunkan **Studio → Performa → Blur Aplikasi**.
- **🌏 Terjemahan & Romanisasi**: Baris arti (Indonesia/Inggris) atau romanisasi di bawah lirik non-Latin, di Studio dan overlay.
- **🎙️ Better Lyrics Engine (`cobra-backend.rs`)**: Mengambil lirik *word-sync* dan *line-sync* secara paralel dari **Unison**, **LRCLIB**, dan **KuGou**.
- **🪟 Smart Windows SMTC (`smtc-worker.ps1`)**: Mendeteksi Spotify, YouTube Music, Apple Music, dan browser secara otomatis dengan filter **Fokus App Musik** (anti sound effect / audio in-game).
- **🔋 Auto-Hibernation**: Otomatis menghemat CPU/RAM/GPU saat Studio diminimize dan hanya overlay yang berjalan.

---

## 📚 Dokumentasi Lengkap

- 📖 **[Panduan Instalasi & Penggunaan Lengkap (INSTALL_GUIDE.md)](INSTALL_GUIDE.md)** — Langkah setelah `git clone`, cara menjalankan, cara menggunakan overlay, dan troubleshooting.
- 🧠 **[Analisa Sistem & Arsitektur (SYSTEM_ANALYSIS.md)](SYSTEM_ANALYSIS.md)** — Penjelasan arsitektur 4-layer, alur data real-time, dan optimasi performa.
- 🧊 **[Rencana Teknis Real Backdrop Blur (OVERLAY_REAL_BLUR_PLAN.md)](OVERLAY_REAL_BLUR_PLAN.md)** — Catatan arsitektur backdrop blur Windows.

---

## 🚀 Quick Start

```bash
git clone https://github.com/found-id/visualizer-audio.git
cd visualizer-audio
```

Jalankan **`Cobra Audio.exe`** (atau `node server.js` lalu buka `http://127.0.0.1:19847/index.html`).

---

## ⌨️ Shortcut Keyboard

| Tombol | Fungsi |
| :--- | :--- |
| **`G`** | Buka / Tutup **Game Lyrics Overlay** |
| **`Alt + O`** / **`Ctrl + Shift + L`** | Hide / Show Overlay secara **Global** (di atas game) |
| **`Alt + T`** (bisa diganti) | Tembus klik: overlay tidak menangkap mouse sama sekali |
| **`Ctrl + Alt` + drag** | Pindahkan overlay dari bagian mana pun |
| **`L`** | Buka / Tutup Panel Lirik |
| **`S`** | Buka / Tutup Panel Pengaturan Studio |
| **`F`** | Masuk / Keluar Mode Fullscreen |
| **`Space`** | Play / Pause Musik (SMTC Windows) |

---

<p align="center">
  Dibuat oleh <b><a href="https://github.com/found-id">Found ID</a></b> &amp; Tim <b>Cobra Audio</b>
</p>

## Lagu dari Hydrogen dan browser yang tidak melapor ke Windows

Biasanya Cobra membaca lagu dari Windows. Hydrogen (sejak Round 54) sengaja tidak melapor ke Windows supaya earbuds
tidak mem-pause musik.

- **Hydrogen Round 64 ke atas**: tidak perlu apa-apa. Hydrogen mengirim lagunya langsung ke Cobra selama Cobra terbuka
  (Settings → "Show songs in Cobra Audio"). Jendela private tidak pernah ikut.
- **Hydrogen lama atau browser lain yang tidak melapor**: pasang ekstensi di bawah.

1. Di browser, buka halaman ekstensi dan nyalakan mode developer.
2. Pilih **Load unpacked**, lalu pilih folder `browser-extension` di proyek ini.
3. Refresh tab musik yang sudah terbuka.

Pasang di setiap profil browser yang dipakai untuk musik. Didukung: YouTube, YouTube Music, Spotify Web, SoundCloud,
Apple Music, TIDAL, Deezer, Amazon Music, Bandcamp, JOOX. Data hanya dikirim ke Cobra di komputer ini (`127.0.0.1:19847`).
