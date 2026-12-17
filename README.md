# xzpack

CLI tool berbasis **Rust** untuk estimasi rasio kompresi `.xz`, kompresi multi-thread **anti-lag** (single atau **multiple folder**), ekstraksi aman, dan verifikasi integritas arsip `.xz` / `.tar.xz`.

## Kenapa Cepat Tapi Tidak Bikin Lag?
- **Prioritas CPU `BelowNormal` (Windows API):** Memakai CPU idle untuk kecepatan maksimal, tapi langsung mengalah secara instan saat kamu buka browser, nonton YouTube, atau klik aplikasi lain.
- **Smart Thread Headroom (`N - 2`) + RAM-Safe Auto-Cap:** Di CPU 20-thread otomatis memakai hingga **18 thread**, sekaligus menyesuaikan otomatis dengan sisa RAM fisik (agar level 7–9 tidak bikin Windows *swap* / lag) dan ukuran input (tidak spawn thread berlebih untuk file kecil).
- **2 MB Buffered I/O + Tuned LZMA2 Block Size:** Meminimalkan *disk stall* & menjaga penggunaan RAM tetap stabil.
- **Estimasi Otomatis Akurat & Paralel:** Budget sampling menyesuaikan ukuran folder secara otomatis (100% full scan untuk ≤ 16 MB, hingga 64 MB untuk > 10 GB), memakai **size-weighted systematic sampling** tanpa bias, mengukur langsung di level target (`0–9`), menghitung overhead header tar, dan berjalan paralel dengan prioritas `BelowNormal`.
- **Atomic Output & Aman:** Menulis ke file sementara terlebih dahulu lalu rename atomik setelah selesai, mencegah self-archiving, memverifikasi checksum akhir XZ saat ekstraksi, dan melindungi terhadap *Tar-Slip* / symlink escape.
- *(Gunakan `--max-priority` atau `-t 20` jika ingin memaksa 100% semua thread di prioritas Normal.)*

## Penggunaan (dari terminal mana saja)

### 1. Estimasi (1 atau banyak folder sekaligus)
```powershell
xzpack est "D:\Yodha\Trading"
# Banyak folder otomatis digabung jadi 1 tampilan ringkasan terpadu
xzpack est "D:\Yodha\Trading" "D:\Yodha\Template Website" "D:\Yodha\All CTF Things"
# Tambah --detail (-d) jika ingin melihat box detail terpisah per folder
xzpack est "D:\Yodha\Trading" "D:\Yodha\Template Website" --detail
```

### 2. Kompres 1 Folder / File
```powershell
xzpack c "D:\Yodha\Template Website"
xzpack c "D:\Yodha\Trading" -l 9 -y -o "D:\Yodha\Archives & Backups\Trading.tar.xz"
# Tambah -f / --force untuk menimpa file output yang sudah ada
```

### 3. Kompres BANYAK Folder Sekaligus (Multiple Folder)
**Mode Batch** *(otomatis jadi 1 arsip `.tar.xz` per folder)*:
```powershell
# Simpan arsip di sebelah masing-masing folder
xzpack c "D:\Folder1" "D:\Folder2" "D:\Folder3"

# Simpan semua arsip ke 1 folder tujuan + lewati otomatis yang hemat < 15%
xzpack c "D:\Folder1" "D:\Folder2" "D:\Folder3" -o "D:\Yodha\Archives & Backups" --skip-unworthy -y
```

**Mode Bundle** *(gabung banyak folder jadi **1 file `.tar.xz` tunggal**)*:
```powershell
xzpack c "D:\Folder1" "D:\Folder2" --bundle -o "D:\Yodha\Archives & Backups\Gabungan.tar.xz"
```

### 4. Ekstrak (1 atau banyak arsip sekaligus)
```powershell
xzpack x "Folder1.tar.xz" "Folder2.tar.xz" -o "D:\Tujuan"
# Tambah -f / --force untuk menimpa file yang sudah ada
```

### 5. Verifikasi Integritas Arsip
```powershell
xzpack verify "Folder1.tar.xz" "file.txt.xz"
# Alias singkat: xzpack t "Folder1.tar.xz"
```

## Build, Test & Install Ulang
```powershell
cd "D:\Yodha\Self Project\xzpack"
cargo test
cargo install --path .
```
