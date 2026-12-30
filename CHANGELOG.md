# Changelog

All notable changes to RustMess are documented here. Each GitHub Release publishes
the matching section along with a Linux AppImage (`RustMess-x86_64.AppImage`),
a Windows executable (`rustmess.exe`), and SHA-256 checksums for both.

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
