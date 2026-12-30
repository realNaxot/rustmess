<img src="docs/assets/hero.webp" width="100%" alt="RustMess, messenger for windows, written in rust and drawn on the gpu">

RustMess is a small Messenger client for windows and linux. the interface is native and drawn with [GPUI](https://www.gpui.rs), the library behind the Zed editor, so there is no electron and no web page behind the window. it talks straight to Facebook, without any server in between.

<p align="center"><img src="docs/assets/encrypted.webp" width="59%" alt="an encrypted chat waiting for the Messenger PIN"><img src="docs/assets/light.webp" width="41%" alt="native: a 20 MB exe, 80 MB of memory, about 1% of one core when idle"></p>

the numbers come from a release build with a small invented inbox and one chat open. photos add to the memory.

### what it does

- **all your chats** in one list, with search, unread dots, read receipts (`Seen` / `Seen by …`), and pictures. new messages arrive over one open connection, without polling.
- **reactions with open-source emojis.** Messenger-style floating quick-react pill (`❤️ 😂 😮 😢 😠 👍` + `+`) plus a full searchable, 9-category picker with **1,900 embedded [Twemoji](https://github.com/jdecked/twemoji) SVGs** (CC-BY 4.0, see [assets/emojis/LICENSE](assets/emojis/LICENSE)). hover any reaction pill to see who reacted; works for both reactions and the message composer.
- **dark mode.** follows your system appearance automatically, with a light/dark toggle in the sidebar header saved to `~/.rustmess/theme`.
- **photos, videos, files, and voice messages.** attach multiple files, record voice messages with a live waveform (OGG/Opus via `ffmpeg` when available, WAV fallback), and click any encrypted photo, video, voice message, or file to decrypt and open it locally. works in both normal and encrypted one-to-one chats.
- **encrypted chats** open after you enter your Messenger PIN. history, photos, reactions, edits and replies are decrypted on your computer.
- **writing** in normal chats, and text in encrypted one-to-one chats.
- **your session stays with you.** you sign in on Facebook's own page, RustMess never sees your password or PIN, and everything it keeps stays on your computer, behind Windows Credential Manager or your Linux Secret Service keyring (GNOME Keyring, KDE `ksecretd`, etc.).

### what it doesn't do yet

- encrypted groups
- sending read receipts in encrypted chats (incoming E2EE `<receipt type="read">` receipts are shown)

### before you use it

this is not an official app and it has nothing to do with Meta. Facebook doesn't allow clients like this one, so it can ask you to verify your account or block it. to write in encrypted chats RustMess has to join your account as a new device, and the people you write to may see a notice about it. it only does that after you click "Turn on writing". if Facebook asks for a security check, RustMess disconnects and waits for you.

### download

grab the latest build from [releases](https://github.com/realNaxot/rustmess/releases). every release includes SHA-256 checksums and release notes from [CHANGELOG.md](CHANGELOG.md).

**linux (`RustMess-x86_64.AppImage`):**

```bash
chmod +x RustMess-x86_64.AppImage
./RustMess-x86_64.AppImage
```

the AppImage expects your host to provide GTK 3, WebKitGTK 4.1 (`libwebkit2gtk-4.1`), a Vulkan driver, and a running Secret Service keyring (`org.freedesktop.secrets`, e.g. GNOME Keyring or KDE `ksecretd`) so WebKit helper processes and GPU drivers work cleanly across distros.

**windows (`rustmess.exe`):**

needs 64-bit windows 10 or 11 with [WebView2](https://developer.microsoft.com/microsoft-edge/webview2/), which most computers already have, only for the sign-in and PIN windows. the file isn't signed, so windows may warn you the first time.

### build it yourself

on **windows**, you need [rust](https://rustup.rs), the visual studio c++ build tools and cmake.

```powershell
cargo run --release
```

on **linux** (wayland or x11), you need rust, cmake, clang, alsa (`alsa-lib-devel` / `libasound2-dev`), gtk3, webkit2gtk 4.1, dbus, xkbcommon, xcb, wayland, fontconfig, freetype and a vulkan driver, plus a running Secret Service daemon (`org.freedesktop.secrets`). optional: `ffmpeg` for OGG/Opus voice message encoding (falls back to WAV).

with [distrobox](https://distrobox.it), you can recreate the ready-made container from [distrobox.ini](distrobox.ini):

```bash
distrobox assemble create
distrobox enter rustmess -- cargo run --release
```

on ubuntu/debian, install:

```bash
sudo apt install libgtk-3-dev libwebkit2gtk-4.1-dev libsoup-3.0-dev libdbus-1-dev libasound2-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libwayland-dev \
  libfontconfig1-dev libfreetype6-dev cmake clang libclang-dev pkg-config
```

`cargo test` runs without a Facebook account and never connects to it.

the protocol is written down in [docs/protocol.md](docs/protocol.md).

### releases

1. update [CHANGELOG.md](CHANGELOG.md) with a `## vX.Y.Z` section.
2. bump `version` in `Cargo.toml` and run `cargo test` to sync `Cargo.lock`.
3. commit, tag, and push:

```bash
git tag v0.1.1
git push origin main v0.1.1
```

GitHub Actions tests and builds both platforms, packages the Linux AppImage via [packaging/build-appimage.sh](packaging/build-appimage.sh), verifies SHA-256 checksums, and publishes the release using the matching `CHANGELOG.md` section.

to build the AppImage locally after `cargo build --release`:

```bash
./packaging/build-appimage.sh
```

### credits

the original Windows project ([matimh/rustmess](https://github.com/matimh/rustmess)) was created 50% by its author and 50% with Claude. this Linux fork and its added features were built 100% with Antigravity.

### contact

you can reach me at [naxot.pl](https://naxot.pl). for the original upstream project, see [matimh/rustmess](https://github.com/matimh/rustmess).
