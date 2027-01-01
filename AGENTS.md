# freefall

Unofficial Linux and Android client for Skydive.

## Repository structure

- `src/main.rs` and `src/options.rs` define the CLI. `src/protocol.rs` owns Codex authentication, signaling, wire messages and traces. `src/session.rs` handles both peers and dispatches commands. `src/usage.rs` fetches and parses the Skydive allowance for the control bar.
- `src/native.rs` manages the local WebRTC process. `src/browser.rs` serves the embedded `src/ui.html` controls and the Chrome peer over loopback.
- `src/bin/freefall-rtc/` implements H.264, Opus and the negotiated channel. `src/bin/freefall-wayland.rs` provides persistent input devices scoped to the selected compositor.
- `src/backend/` owns capture and input. `src/renderer.rs` keeps Cairo and Pango on a rendering thread. `src/ink.rs` draws on the sandbox or the transparent Wayland layer in `src/overlay.rs`.
- `src/mirror.rs` paints ink over iPhone frames and shows them in a child-process window (`--mirror-window`).
- `docs/protocol.md` records observed service behavior. The Rust acceptance drivers under `examples/` (`headless`, `ui_lifecycle`, `voice` and `replay`) exercise the compiled binaries on private Wayland, Chrome and audio sessions. `examples/replay.rs` is restricted to private headless Sway.
- `flake.nix`, `justfile` and `.envrc` provide the Nix development shell, package and test recipes.
- `android/wear/` is the Wear OS app and its complication. It streams microphone audio to the phone app, which runs the session (`app/.../watch/`). `android/watch-link/` holds the messages they share. Both apps need the same application ID and signing certificate. Releases attach it as `freefall-wear.apk`, and it stays out of the F-Droid repo because of the shared ID.
- `android/` contains the standalone on-device Kotlin/Compose Android client (`io.github.colonelpanic8.freefall`) using Android WebRTC, Shizuku `UserService` / Portal screen control, ChatGPT device-code login, and a two-window click-through ink + draggable HUD overlay. Run `just android-check` (via `nix develop .#android`) for formatting, fatal Android lint, JVM unit tests, and debug APK assembly.

For Android installation, assistant setup, device checks and recovery, follow [android/SETUP.md](android/SETUP.md). Confirm the device identity and the owner’s choices for locked use and notification sharing separately.

## Invariants

- Keep OAuth data, raw traces, recordings, virtual environments and proprietary app archives out of Git.
- Pair `transport.dcid = 0` with an ordered, pre-negotiated SCTP channel with ID 0 and an empty label. Retain the early-message regression test on dependency updates.
- Give every client event an `event_id` and `type`. Execute each ready command once. Result timestamps are integer monotonic microseconds.
- Keep `computer.text` for typing and `computer.ink` for drawing. On Hyprland, described Super shortcuts are shared by default unless disabled via `--no-hyprland-bindings`, `--bar`, or `session.json`.
- Keep unit tests offline and credential-free. The private compositor tests must never use the host input daemon or microphone.

## Running checks

```sh
direnv exec . just check
```

Use `just test-headless` for Wayland, `just test-ui` for the control page and `just test-audio` for audio loopback. `just test-live` and UI tests with `--live` start metered sessions.

For releases, update `CHANGELOG.md`, run `python3 scripts/fdroid/changelogs.py` and commit the generated Fastlane notes. Run `python3 scripts/fdroid/changelogs.py --check` before pushing the version bump to `main`, which starts publication.
