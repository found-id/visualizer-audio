# 🚀 Panduan Instalasi & Penggunaan Cobra Audio

Panduan lengkap langkah demi langkah setelah melakukan `git clone` hingga aplikasi dan **Game Lyrics Overlay** berjalan optimal di Windows 10 / 11.

---

## 1. Persyaratan Sistem
- **OS**: Windows 10 / Windows 11 (64-bit)
- **Node.js**: v16 atau lebih baru ([nodejs.org](https://nodejs.org/)) — *wajib untuk server bridge, SMTC, dan pencarian lirik*
- **Browser Runtime**: Microsoft Edge, Brave, atau Google Chrome (terinstal di Windows)
- **Rust Toolchain** *(Opsional)*: Hanya diperlukan jika Anda ingin memodifikasi dan mengompilasi ulang file `.rs` di `desktop-rust/`

---

## 2. Langkah Instalasi Setelah Clone

1. **Clone repositori**:
   ```bash
   git clone https://github.com/found-id/visualizer-audio.git
   cd visualizer-audio
   ```
2. **Verifikasi Node.js**:
   Pastikan `node -v` berjalan di terminal/PowerShell Anda. Tidak perlu `npm install` karena backend `server.js` menggunakan modul bawaan Node.js (*zero external npm dependencies*).
3. **Jalankan Aplikasi**:
   - **Cara Utama (Desktop App)**: Klik dua kali **`Cobra Audio.exe`** di folder root.
   - **Cara Alternatif (Mode Development)**:
     ```bash
     node server.js
     ```
     Lalu buka `http://127.0.0.1:19847/index.html` di browser.

*(Jika Anda mengubah kode Rust di `desktop-rust/src/bin/`, kompilasi ulang dengan `cargo build --release --manifest-path desktop-rust\Cargo.toml`.)*

---

## 3. Cara Menggunakan Game Lyrics Overlay

1. **Membuka Overlay**: Tekan tombol **`G`** di keyboard atau klik **`Overlay (G)`** di HUD bawah / panel Lirik.
2. **Memindahkan Posisi**: Klik & seret (*drag*) bagian kiri/tengah control bar overlay.
3. **Sembunyikan / Tampilkan Global (Saat Main Game)**: Tekan **`Alt + O`** atau **`Ctrl + Shift + L`** kapan saja tanpa keluar dari game.
4. **Mengatur Tampilan & Preset Overlay**:
   - Buka panel Lirik (**`L`**) → klik ikon **`⚙`** → pilih tab **Game Overlay**.
   - **Preset Bawaan & Template**: Tersedia **Liquid Glass**, **Frosted Blur**, **Solid Dark**, **Solid Light**, **Transparan**, **Minimal**, serta template awal di **Preset Overlay Saya** yang bisa disimpan (`Simpan`), diperbarui (`↻`), diganti nama (`✎`), dan dihapus (`✕`).
   - **Real Backdrop Blur & BG Blur Lirik**: Aktifkan **Background Blur** untuk memburamkan layar di belakang bar, atau **BG Blur Lirik** untuk background adaptif di belakang teks lirik.
   - **Spectrum Audio (3–12 Bar)**: Menampilkan spektrum frekuensi Bass hingga High Voice secara real-time di sebelah tombol kontrol.
   - **Fokus Sumber Media** *(di tab Lirik App)*: Kunci deteksi lagu ke aplikasi musik tertentu (`Spotify`, `Brave`, dll.) agar tidak terganggu sound effect atau audio in-game.

---

## 4. Troubleshooting Singkat
- **Overlay tidak muncul saat di-screenshot / direkam OBS**: Ini normal ketika **Background Blur** aktif (Windows API `WDA_EXCLUDEFROMCAPTURE` menyembunyikan overlay agar tidak mem-blur dirinya sendiri). Matikan **Background Blur** atau gunakan preset **Solid Dark** / **Solid Light** jika ingin mengambil screenshot.
- **Lagu tidak terdeteksi**: Pastikan aplikasi musik Anda mendukung Windows SMTC (Spotify, YouTube Music di browser, Apple Music, VLC) dan cek dropdown **Fokus Sumber Media** di tab **Lirik App**.
