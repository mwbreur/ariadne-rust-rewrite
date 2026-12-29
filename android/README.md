# Ariadne for Android

One-tap Android wrapper around the real Rust `ariadne` engine (`libariadne.so`).
It starts `ariadne --serve 127.0.0.1:18491` locally inside the app with a random per-launch bearer token and opens the touch-friendly Mission Control UI in a full-screen `WebView`.

## Install & Start (Normal / Easy Way)

1. Download **`ariadne-vX.Y.Z-android-arm64.apk`** from the [GitHub Releases](https://github.com/mwbreur/ariadne-rust-rewrite/releases/latest) page on your phone.
2. Tap the downloaded APK and allow installing from your browser/files app.
3. Open **Ariadne** from your app drawer — it starts automatically.
   - Tap a preset (**OpenRouter**, **Limbo / LAN**, **Ollama**, or **OpenAI**) in the **Providers** card, paste your API key (if needed), and tap **Save & Use**.

## Termux Alternative (Full TUI)

If you prefer the terminal UI inside Termux:

1. Download `ariadne-vX.Y.Z-android-arm64` from the latest release.
2. Run:
   ```sh
   chmod +x ariadne-v*-android-arm64
   ./ariadne-v*-android-arm64
   ```
   Clipboard integration automatically uses `termux-clipboard-get` / `termux-clipboard-set` if `Termux:API` is installed.
