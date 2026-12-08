<p align="center">
  <img src="docs/screenshot.png" alt="Stable Video Compressor main window" width="1200" />
</p>

<h1 align="center">Stable Video Compressor</h1>

<p align="center">
  A portable Windows video compressor powered by Rust and FFmpeg, with visual quality comparison and precise trimming.
</p>

<p align="center">
  🚀 <strong>Portable VideoCompressor2 / Готовая portable-сборка</strong><br />
  <a href="../../releases"><strong>Open GitHub Releases / Открыть GitHub Releases</strong></a><br />
  Download <code>VideoCompressor2-v1.0.0.7z</code>, extract the archive, and run <code>video-compressor.exe</code>.<br />
  Скачайте <code>VideoCompressor2-v1.0.0.7z</code>, распакуйте архив и запустите <code>video-compressor.exe</code>.
</p>

<h3 align="center">🎬 Video Review / Видеообзор</h3>

<p align="center">
  <a href="https://youtu.be/JqFWdwJb38o">
    <img src="https://img.youtube.com/vi/JqFWdwJb38o/maxresdefault.jpg" alt="Stable Video Compressor video review" width="900" />
  </a><br />
  <a href="https://youtu.be/JqFWdwJb38o"><strong>▶ Watch on YouTube / Смотреть на YouTube</strong></a>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/version-1.6.35-43D3B3?style=flat-square" alt="Version 1.6.35" />
  <img src="https://img.shields.io/badge/platform-Windows-0078D6?style=flat-square" alt="Platform: Windows" />
  <img src="https://img.shields.io/badge/language-Rust-DEA584?style=flat-square" alt="Language: Rust" />
  <img src="https://img.shields.io/badge/GUI-egui-7A5AF8?style=flat-square" alt="GUI: egui" />
  <img src="https://img.shields.io/badge/engine-FFmpeg-007808?style=flat-square" alt="Engine: FFmpeg" />
</p>

<a id="languages"></a>
<p align="center">
  <a href="#english">🇬🇧 English</a> | <a href="#russian">🇷🇺 Русский</a>
</p>

---

<a id="english"></a>
## 🇬🇧 English

**Stable Video Compressor** is a portable Windows desktop application for compressing, trimming, comparing, and batch-processing local video files through a modern dark interface.

### ✨ Features

- **Modern compression engine:** `H.264 (x264)`, `H.265 (x265)`, `SVT-AV1`, `aom-AV1`, `VP9`, `ProRes`, and `DNxHR` through FFmpeg.
- **Containers:** `MP4`, `MKV`, `MOV`, and `WebM`, with safe codec/container combinations.
- **Visual quality comparison:** Compare the original and compressed frame with a draggable split line, zoom, pan, still-image mode, or video preview.
- **Built-in player and trimming:** Preview the source, choose exact in/out points on the timeline, inspect timecodes, and encode only the selected range.
- **Quality presets:** Ready-made Low, Normal, and Master presets plus editable custom presets for compression and editing workflows.
- **Advanced controls:** `CRF`, `CQ`, `VBR`, `CBR`, resolution, FPS, pixel format, GOP, encoder speed, metadata, chapters, and custom FFmpeg arguments.
- **Hardware acceleration:** `NVENC`, `AMF`, and `QSV` for supported codecs and hardware.
- **Audio controls:** `AAC`, `Opus`, `MP3`, stream copy, bitrate, channel selection, multiple tracks, and one- or two-pass loudness normalization.
- **Real size estimate:** A short sample is encoded with the selected settings to estimate the final file size.
- **Batch queue:** Add several files, assign presets, monitor progress, and manage completed tasks.
- **Process control:** Pause, resume, or stop FFmpeg without opening a console window.
- **Portable configuration:** No installer or registry entries; `config.json` is created next to the executable.
- **Bilingual interface:** Russian and English UI.

### 📦 Getting Started

Choose one of these options:

1. **Ready-made portable build (recommended):** Open [GitHub Releases](../../releases), download `VideoCompressor2-v1.0.0.7z`, extract it to a writable folder, and run `video-compressor.exe` from the extracted folder. Keep it together with the bundled `ffmpeg.exe`.
2. **Build from source:** Install Rust 1.100 or newer, clone the repository, and run:

```powershell
cargo build --release
```

Copy a full Windows build of `ffmpeg.exe` next to `target\release\video-compressor.exe`. The FFmpeg build must provide `libx264`, `libx265`, `libsvtav1`, `libaom`, `libvpx`, and `libopus` for all built-in presets.

FFmpeg binaries and the local `config.json` are intentionally excluded from Git. A fresh clone contains the source code, not a ready-to-run portable package.

### ✅ Verification

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

### 🗂 Project Layout

```text
├── src/
│   ├── main.rs          # Windows entry point and application startup
│   ├── app.rs           # egui interface, player, comparison, and queue
│   └── compressor.rs    # FFmpeg commands, probing, presets, and workers
├── assets/
│   └── camera.ico       # Application icon embedded into the EXE
├── docs/
│   └── screenshot.png   # README screenshot
├── build.rs             # Windows resource generation
├── Cargo.toml           # Rust package and dependencies
└── Cargo.lock           # Reproducible dependency versions
```

### ⚙️ How It Works

The Rust interface probes the selected media and builds an FFmpeg command from the chosen preset and advanced settings. Preview and size-estimation jobs use the same encoding recipe as the final operation. FFmpeg runs as a hidden child process while the application parses its progress, supports pause/stop commands, and protects existing files from accidental overwrite.

### ⚖️ Third-Party Components & Responsible Use

FFmpeg and Rust dependencies are distributed under their respective licenses. Compress and convert only media that you own or are legally permitted to process. This repository does not bundle FFmpeg binaries.

[⬆ Back to language selection](#languages)

---

<a id="russian"></a>
## 🇷🇺 Русский

**Stable Video Compressor** — портативное приложение для Windows с современным тёмным интерфейсом, предназначенное для сжатия, подрезки, визуального сравнения и пакетной обработки локальных видеофайлов.

### ✨ Возможности

- **Современный движок сжатия:** `H.264 (x264)`, `H.265 (x265)`, `SVT-AV1`, `aom-AV1`, `VP9`, `ProRes` и `DNxHR` через FFmpeg.
- **Контейнеры:** `MP4`, `MKV`, `MOV` и `WebM` с безопасными сочетаниями кодека, контейнера и звука.
- **Наглядное сравнение качества:** Оригинал и сжатый кадр разделены подвижной линией; доступны масштабирование, перемещение, режим изображения и видеопревью.
- **Встроенный проигрыватель и подрезка:** Просмотр исходника, точный выбор начала и конца на шкале времени, таймкоды и кодирование только выбранного фрагмента.
- **Пресеты качества:** Готовые варианты Low, Normal и Мастер, а также редактируемые пользовательские пресеты для сжатия и монтажа.
- **Расширенные настройки:** `CRF`, `CQ`, `VBR`, `CBR`, разрешение, FPS, формат пикселей, GOP, скорость энкодера, метаданные, главы и собственные ключи FFmpeg.
- **Аппаратное ускорение:** `NVENC`, `AMF` и `QSV` для поддерживаемых кодеков и оборудования.
- **Настройки звука:** `AAC`, `Opus`, `MP3`, копирование потока, битрейт, число каналов, несколько дорожек и нормализация громкости в один или два прохода.
- **Реальная оценка размера:** Приложение кодирует короткую пробу с выбранными настройками и оценивает размер готового файла.
- **Пакетная очередь:** Добавление нескольких файлов, назначение пресетов, контроль прогресса и управление завершёнными задачами.
- **Управление процессом:** FFmpeg можно поставить на паузу, продолжить или остановить; консольное окно при этом не появляется.
- **Портативная конфигурация:** Установщик и записи в реестре не требуются; `config.json` создаётся рядом с EXE.
- **Два языка:** Русский и английский интерфейс.

### 📦 Установка и запуск

Выберите один из вариантов:

1. **Готовая portable-сборка (рекомендуется):** Откройте [GitHub Releases](../../releases), скачайте `VideoCompressor2-v1.0.0.7z`, распакуйте его в доступную для записи папку и запустите `video-compressor.exe` из распакованной папки. Не разделяйте его с комплектным `ffmpeg.exe`.
2. **Сборка из исходников:** Установите Rust 1.100 или новее, клонируйте репозиторий и выполните:

```powershell
cargo build --release
```

Положите полную Windows-сборку `ffmpeg.exe` рядом с `target\release\video-compressor.exe`. Для всех встроенных пресетов FFmpeg должен содержать `libx264`, `libx265`, `libsvtav1`, `libaom`, `libvpx` и `libopus`.

FFmpeg и локальный `config.json` намеренно исключены из Git. Свежий clone содержит исходный код, а не готовую portable-сборку.

### ✅ Проверка

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

### 🗂 Структура проекта

```text
├── src/
│   ├── main.rs          # Точка входа Windows и запуск приложения
│   ├── app.rs           # Интерфейс egui, проигрыватель, сравнение и очередь
│   └── compressor.rs    # Команды FFmpeg, анализ файлов, пресеты и процессы
├── assets/
│   └── camera.ico       # Иконка, встроенная в EXE
├── docs/
│   └── screenshot.png   # Скриншот для README
├── build.rs             # Создание ресурсов Windows
├── Cargo.toml           # Пакет Rust и зависимости
└── Cargo.lock           # Зафиксированные версии зависимостей
```

### ⚙️ Как это работает

Интерфейс на Rust анализирует выбранный файл и формирует команду FFmpeg из пресета и расширенных настроек. Превью и оценка размера используют тот же рецепт кодирования, что и итоговая операция. FFmpeg запускается скрытым дочерним процессом, а приложение считывает прогресс, поддерживает паузу и остановку и защищает существующие файлы от случайной перезаписи.

### ⚖️ Сторонние компоненты и ответственное использование

FFmpeg и зависимости Rust распространяются по собственным лицензиям. Сжимайте и конвертируйте только принадлежащие вам материалы либо файлы, на обработку которых у вас есть законное разрешение. Бинарные файлы FFmpeg в этот репозиторий не включены.

[⬆ Вернуться к выбору языка](#languages)
