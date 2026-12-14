# HANDOFF — Rust Engine Tahap 2: serah terima sandbox → PC lokal

Tanggal: 2026-12-12 · Cabang: `main` · Status: **Tahap 2 selesai di sandbox, siap di-build dan di-push dari PC.**

Ringkasan satu paragraf: engine Rust (`rust-engine/`) sudah menyala sebagai *mirror* deck A di balik
switch eksperimental "Rust audio engine". Media3 masih memegang MediaSession, notifikasi, dan output
yang terdengar — tidak ada perubahan suara. Build Gradle penuh **belum pernah sukses di sandbox**
(RAM cuma 4,1 GB, lihat §2), jadi kompilasi APK harus dilakukan di PC dengan RAM ≥ 8 GB.

## 1. File Tahap 2 yang sudah dibuat / diubah

### File baru

| File | Isi |
| --- | --- |
| `rust-engine/` | Crate `mochy_engine` v0.1.0: decoder (symphonia: flac/mp3/aac/alac/isomp4), resampler (rubato), mixer dual-deck crossmix (ringbuf), DSP/EQ biquad (port RBJ dari `BiquadFilter.kt`, bit-identik), fetcher HTTP (ureq + rustls/`ring`), cache LRU, output AAudio via `dlopen`. Detail lengkap: `rust-engine/README.md`. |
| `app/src/main/kotlin/com/mochyy/mochymusic/rust/mochy_engine.kt` | Binding Kotlin hasil generate **UniFFI 0.33** (JNA direct mapping). **Jangan edit manual** — regenerate dengan `./gradlew :app:rustEngineSync` atau `rust-engine/build-android.sh`. |
| `app/src/main/kotlin/com/mochyy/mochymusic/playback/rust/RustAudioBridge.kt` | Jembatan service → engine: mengikuti `playerFlow` (deck A bertukar saat crossfade), menunggu stream selesai di-resolve playback (timeout 15 detik), memetakan ke `AudioSource.File/Url` (DASH/HLS/DRM dilewati, tetap di Media3), lalu open / play / pause / seek / stop deck A. Log ada di logcat dengan tag `RustEngine`. |
| `app/src/main/jniLibs/arm64-v8a/libmochy_engine.so` | Pustaka release arm64-v8a (±4,9 MB, NDK r27, stripped), di-commit seperti file sumber supaya build Gradle biasa **tidak butuh toolchain Rust**. |

### File yang diubah

- `app/src/main/kotlin/com/mochyy/mochymusic/playback/MusicService.kt` — field `rustAudioBridge`,
  fungsi `setupRustEngineMirror()` dipanggil saat inisialisasi service (mengamati `RustEngineKey`,
  default **ON** selama pengujian di HP — kembalikan ke `false` sebelum PR migrasi final), dan
  `release()` di `onDestroy()`.
- `app/build.gradle.kts` — task `rustEngineBuild` / `rustEngineBindings` / `rustEngineSync`
  (grup "rust engine") + dependensi `net.java.dev.jna:jna:5.16.0@aar`.
- `app/src/main/kotlin/com/mochyy/mochymusic/constants/PreferenceKeys.kt` — `RustEngineKey`.
- `app/src/main/kotlin/com/mochyy/mochymusic/ui/screens/settings/ExperimentalSettingsScreen.kt` +
  `app/src/main/res/values/settings_extra_strings.xml` — switch eksperimental di Settings → Experimental.
- `.gitignore` — pengecualian agar `libmochy_engine.so` tetap ter-commit.

## 2. Catatan heap & build (PENTING)

- `gradle.properties` dipertahankan di nilai optimal: `org.gradle.jvmargs=-Xmx6144M` dan
  `-Dkotlin.daemon.jvm.options="-Xmx6144M"` = **6 GB** (6144M ≡ 6g). Jangan diturunkan — nilai ini
  dibutuhkan untuk mengompilasi modul Kotlin yang besar.
- **Sandbox ini RAM-nya 4,1 GB → Gradle/Kotlin daemon pasti OOM. Jangan jalankan `./gradlew`
  apa pun lagi di sandbox.** Semua kompilasi APK dilakukan di PC RAM ≥ 8 GB.
- Di PC, build biasa cukup: `./gradlew assembleRelease` — semua artefak Rust sudah prebuilt
  (`.so` + binding ikut ter-commit), tidak perlu Rust.
- Kalau engine Rust-nya diubah: `./gradlew :app:rustEngineSync` (butuh `rustup target add
  aarch64-linux-android`, `cargo install cargo-ndk`, NDK 27.0.12077973) atau langsung
  `rust-engine/build-android.sh`.
- Cek cepat crate tanpa NDK: `cd rust-engine && cargo check && cargo test` (ada unit test paritas
  biquad vs `BiquadFilter.kt`).
- Engine hanya untuk `arm64-v8a`. Di ABI / device lain bridge mati dengan anggun (log
  "rust engine unavailable", playback tetap normal via Media3).

## 3. Rencana Tahap 3 — Crossmix & Pre-Buffer

Primitifnya **sudah ada di sisi Rust**: `crossmix_to(from, to, duration_ms)`, `preload_next(url,
headers)` + callback `onPreloadReady`, `set_deck_gain`, `deck_buffered_frames`, mixer dual-deck,
cache LRU. Kerjaan Tahap 3 terutama di sisi Kotlin:

1. Mirror deck B = lagu berikutnya di antrean: panggil `preload_next()` saat antrean maju, lalu
   `open(Deck.B, ...)` ketika `onPreloadReady` tiba.
2. Sambungkan logika transisi yang ada (`CrossmixTransitionAudioProcessor` /
   `CrossmixClockSink`) ke pemicu `crossmix_to(Deck.A, Deck.B, durasi)`; progress crossmix untuk
   UI via `onCrossmixProgress`.
3. Setelah crossmix stabil, ambil alih output yang terdengar dengan `start_output()` (AAudio,
   API 26+; Android 7 / minSdk 24 otomatis fallback ke sink Media3).
4. Decoder Opus: symphonia 0.6 belum punya Opus upstream — tambahkan binding libopus terpisah,
   atau sementara biarkan Opus lewat jalur Media3/ffmpeg yang sudah ada.
5. Pantau metrik engine saat uji: `output_xruns()`, `underruns()`, `frames_mixed()`,
   `cache_stats()`.

## 4. Rencana Tahap 4 — DSP / EQ

Primitif sudah ada: `set_eq(Vec<EqBand>)`, `set_preamp(gain_db)`, `set_bass_boost(gain_db,
freq_hz)`, `set_dsp_bypass(bypass)`.

1. Petakan setting EQ aplikasi (equalizer custom, bass boost, preamp — persistensinya saat ini
   ditangani `CustomEqualizerAudioProcessor` di jalur JVM) ke panggilan engine di atas.
2. Kurva koefisien sudah bit-identik dengan `BiquadFilter.kt` (unit test paritas di crate), jadi
   grafik respons Compose dan preset AutoEq tetap berlaku — tinggal verifikasi uji dengar di device.
3. Sediakan saklar A/B (`set_dsp_bypass`) supaya jalur DSP JVM vs Rust bisa dibandingkan
   langsung saat tuning.

## 5. Git — cara melanjutkan di PC

Commit Tahap 2 sudah dibuat di sandbox di atas `9c90c46d` ("bruh"):

```
feat(rust): complete stage 2 kotlin bridge and service integration
```

Push langsung dari sandbox **tidak bisa** dilakukan (tidak ada kredensial git — token/SSH — di
lingkungan sandbox; koneksi jaringan ke GitHub sendiri normal). Karena itu disertakan dua file
serah terima:

- `Mochy-Music-stage2.zip` — snapshot penuh isi repo pada commit tersebut (tanpa `.git`, tanpa
  artefak build).
- `mochy-stage2.bundle` — git bundle berisi commit Tahap 2 (pesan commit dan penulis tetap utuh).

Cara termudah memakai bundle (riwayat dan pesan commit terjaga):

```bash
git clone https://github.com/realidkroo/Mochy-Music.git
cd Mochy-Music
git fetch origin && git checkout main && git reset --hard 9c90c46d   # samakan dulu dengan origin
git pull /path/ke/mochy-stage2.bundle main
git push
```

Atau pakai zip: unzip `Mochy-Music-stage2.zip` di atas clone bersih, lalu
`git add -A && git commit -m "feat(rust): complete stage 2 kotlin bridge and service integration" && git push`.

Setelah push berhasil dan build di PC hijau, file HANDOFF.md ini boleh dihapus dari repo.
