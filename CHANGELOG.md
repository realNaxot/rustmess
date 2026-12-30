# Changelog

All notable changes to RustMess are documented here. Each GitHub Release publishes
the matching section along with a Linux AppImage (`RustMess-x86_64.AppImage`),
a Windows executable (`rustmess.exe`), and SHA-256 checksums for both.

## v0.3.1

### Fixed
- **E2EE video sending:** added the required `streaming_sidecar` (64 KiB + 16-byte overlapping HMAC-SHA256 chunks) to `VideoTransport`, probed real video dimensions/duration via `ffprobe`, extracted & uploaded a first-frame JPEG `DownloadableThumbnail` via `ffmpeg` (with a valid JPEG fallback), and set `gifPlayback = 0` / `isHd = 0`.
- **E2EE `rupload` URL & error handling:** kept the upload `token` un-percent-encoded in the `/wa-msgr/mms/<type>/<token>` path segment and checked HTTP status codes before parsing JSON.
- **Regular-chat Mercury upload:** added `av=<user>` query param and `X-FB-LSD` header, checked HTTP status codes, and added a one-shot token refresh retry via `messenger::load_page`.
- **Send error visibility:** logged send/upload errors to stderr and always surfaced `Event::SendFailed` errors in the UI even when no matching local draft exists.
- **Distrobox & warnings:** added `ffmpeg-free` to `distrobox.ini` and cleared the 3 remaining `dead_code` warnings (`EmojiEntry::path`, `ENCRYPTED`, `encrypted_url`).

## v0.3.0

### Added
- **Full open-source Twemoji catalog (1,900 emojis):** packed all standard Unicode emojis with matching Twemoji SVGs (CC-BY 4.0) into compact gzip bundles (`assets/emojis/catalog.tsv.gz` + `assets/emojis/twemoji.bin.gz`, ~1.18 MB total) with `scripts/pack-emojis.py`.
- **Messenger-style reaction & emoji picker UX:** compact floating quick-react pill (`❤️ 😂 😮 😢 😠 👍` + `+`), searchable 9-category virtualized emoji picker usable for both reactions and the composer, and hover tooltips showing who reacted on each reaction pill.
- **Photos, videos, files, and voice messages:** native multi-file attachment picker with pending preview strip, live `cpal` voice recorder with waveform visualization (OGG/Opus via `ffmpeg` when installed, WAV fallback), Mercury uploads (`send_type: 3`) for regular chats, and `media_conn` + `wa-msgr/mms` encrypted uploads with `ImageTransport`, `VideoTransport`, `AudioTransport`, and `DocumentTransport` for E2EE chats.
- **Decrypt-and-open E2EE attachments:** clicking received encrypted photos, videos, voice messages, or files downloads, decrypts with the right HKDF info string, and opens them locally in your system viewer.

### Security & Changed
- Sanitized release build paths with `--remap-path-prefix` in CI and local AppImage builds so build-machine paths are not embedded in binaries (old unsanitized `v0.2.0` release removed).
- Added `alsa-lib-devel` / `libasound2-dev` to `distrobox.ini` and Linux CI.
- Updated `README.md` credits and added contact link (`naxot.pl`).

## v0.2.0

### Added
- **Dark mode:** follows the system appearance by default (live-updating via `observe_window_appearance`) and adds a light/dark toggle button in the sidebar header persisted at `~/.rustmess/theme`.
- **Open-source Twemoji reactions:** embeds 24 Twemoji SVGs (CC-BY 4.0, attributed in `assets/emojis/LICENSE`), renders grouped clickable reaction pills under messages, and adds both a react button and right-click `React` menu item with an inline emoji picker.
- **Sending reactions:** supports adding, toggling, and removing reactions in regular Lightspeed chats (task label `29`) and end-to-end encrypted chats (`ConsumerApplication` `ReactionMessage` with `type="reaction"` and `decrypt-fail="hide"`).
- **Read receipts ("Seen" status):** tracks per-participant read and delivery watermarks from `addParticipantIdToGroupThread`, `updateReadReceipt`, `updateDeliveryReceipt`, and live E2EE `<receipt type="read">` stanzas; displays outgoing delivery/read ticks (`Sending…`, `Sent`, `Delivered`, `Seen`) and `Seen` / `Seen by …` captions.

## v0.1.1

### Added
- **Linux support (Wayland & X11):** embeds the login and PIN WebView using GTK/WebKitGTK 4.1 (`WebViewBuilderExtUnix::build_gtk` inside `tao`'s `default_vbox`), leaving non-Linux builds unchanged.
- **Linux AppImage releases:** added `packaging/build-appimage.sh`, `.desktop` entry, and PNG/SVG app icons so every tagged release ships `RustMess-x86_64.AppImage` + `.sha256`.
- **Linux Secret Service keyring:** stores session cookies, backup keys, and the device encryption key via `org.freedesktop.secrets` (GNOME Keyring, KDE `ksecretd`, etc.).
- **Reproducible Distrobox setup:** added `distrobox.ini` with Fedora toolbox and NVIDIA passthrough configuration.
- **Linux CI & releases:** added `test-linux` and `build-linux` jobs on `ubuntu-latest` and moved `+crt-static` into Windows-only jobs so glibc Linux builds link cleanly.

### Changed
- Restricted Unix file permissions on `~/.rustmess` (`0o700`) and `.device` files (`0o600`).
- Generalized the credential-save error message to be cross-platform (`Could not save credentials`).
- Removed the narrow `paths:` filter on `main` pushes so commits to `src/` always run CI tests.

## v0.1.0

### Added
- Initial native Windows Messenger client built with GPUI and `wacore-*`.
- Lightspeed WebSocket inbox, search, unread indicators, and message sending for regular chats.
- Labyrinth encrypted backup history decryption (photos, reactions, edits, replies) unlocked via Messenger PIN.
- Sending text messages in encrypted one-to-one chats after registering a device.
- Incognito WebView sign-in and PIN windows with Windows Credential Manager storage.
