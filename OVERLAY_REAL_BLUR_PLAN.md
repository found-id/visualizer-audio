# Rencana Implementasi Real Background Blur / Liquid Glass pada Cobra Audio Overlay

## Latar Belakang
Saat ini `lyrics-overlay.rs` menggunakan satu jendela `egui` transparan (`with_transparent(true)`). Efek *Liquid Glass* / *Frosted Blur* yang ada baru berupa *translucent tint* + *specular highlight* di atas permukaan `egui` sendiri, belum memburamkan piksel layar nyata (aplikasi/game) di belakang panel kontrol.

---

## Opsi Implementasi (Tetap di Rust, Tanpa Ganti Framework)

### Opsi 1: 2-Viewport Rust + Native Windows DWM Acrylic *(Rekomendasi — Paling Ringan)*
- **Konsep**: Memisahkan overlay menjadi **2 HWND / Viewport** yang tersinkronisasi posisinya:
  1. **Control Bar Pill (`bar_w × 54px`)**: Menggunakan *native Windows rounded region* (`CreateRoundRectRgn` / `DWMWA_WINDOW_CORNER_PREFERENCE`) + `SetWindowCompositionAttribute` (`ACCENT_ENABLE_ACRYLICBLURBEHIND` dengan `GradientColor` sesuai `bg_color` & `bg_opacity`).
  2. **Lyrics Area**: Viewport transparan murni tanpa blur agar lirik tetap tajam dan bebas kotak blur.
- **Kelebihan**:
  - **100% Real OS Blur** di-handle langsung oleh GPU DWM Windows (60–144Hz mulus).
  - **~0% beban CPU tambahan** (ideal untuk gaming).
  - Tidak perlu capture layar atau shader blur manual.
- **Kekurangan**:
  - Tingkat radius blur tidak bisa diatur bebas (mengikuti standar Acrylic Windows).
  - Saat dragging bar, posisi viewport lirik harus ikut di-update (`OuterPosition`) agar tetap menempel presisi.

### Opsi 2: Live Backdrop Capture + Real Kawase Blur & Refraction Shader
- **Konsep**: Menangkap area kecil tepat di belakang `bar_rect` (`bar_w × 54px`) menggunakan Windows GDI/DXGI dengan `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` agar overlay tidak menangkap dirinya sendiri, lalu memproses **multi-pass Kawase/Box Blur + refraksi tepi kaca (Liquid Glass)** pada tekstur `egui` sebelum digambar di belakang control bar.
- **Kelebihan**:
  - Tetap **1 viewport** (tidak perlu sinkronisasi 2 jendela saat drag).
  - **Intensity blur & efek refraksi Liquid Glass bisa diatur bebas** via slider UI.
- **Kekurangan**:
  - Membutuhkan ~1–3% CPU/GPU untuk capture + blur area kecil (`~460×54px`) secara berkala (misal 30–60 FPS saat aktif, 0% saat idle/hidden).

---

## File Terkait untuk Revisi Berikutnya
- `desktop-rust/src/bin/lyrics-overlay.rs` — Implementasi Win32 DWM Acrylic (Opsi 1) atau Backdrop Capture + Blur (Opsi 2).
- `index.html` & `app.js` — Opsi slider intensitas blur / toggle `Real Backdrop Blur` di tab **Game Overlay**.
- `server.js` — Forward parameter konfigurasi baru ke `/api/overlay-feed`.
