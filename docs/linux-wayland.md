# Try Hyprland with a Mac

The Linux backend targets an **unlocked Hyprland Wayland session**. It shares keyboard, pointer movement, buttons, scrolling, and plain UTF-8 clipboard text in both directions. It does not use X11, XWayland capture, `/dev/input`, `uinput`, or a root daemon.

This is not generic Wayland support. GNOME, KDE Plasma, Sway, and other compositors are outside this delivery. The agent checks the required protocols and reports unsupported environments explicitly. Physical Linux ↔ Mac pairing has **not** been verified. Native clipboard tests passed in an isolated nested Hyprland 0.57.2 session on Gentoo, including Unicode read/write against `wl-copy`/`wl-paste`, privacy and size rejection, stale-write rejection, and import-loop suppression. See [progress](progress.md) for the complete check record.

## Build and check the session

Use the same revision on both computers. Install the pinned Rust toolchain, a C compiler, `pkg-config`, and the `libxkbcommon` development package on Linux. For example:

```sh
# Debian/Ubuntu
sudo apt install build-essential pkg-config libxkbcommon-dev
# Arch Linux, instead
sudo pacman -S --needed base-devel pkgconf libxkbcommon

cargo build --locked --release --workspace
```

Run from a terminal inside the logged-in Hyprland session, as that desktop user. Keep its `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`, and session environment; do not start through `sudo` or an unrelated SSH session.

```sh
printf 'session=%s desktop=%s\n' "$XDG_SESSION_TYPE" "$XDG_CURRENT_DESKTOP"
hyprctl version
```

The backend needs these compositor globals:

- `zwlr_layer_shell_v1`, `zwp_pointer_constraints_v1`, and `zwp_relative_pointer_manager_v1` for the edge capture surface and compositor-owned pointer lock.
- `zwlr_virtual_pointer_manager_v1` version 2 and `zwp_virtual_keyboard_manager_v1` for native injection.
- `zxdg_output_manager_v1` for logical output geometry.
- `hyprland_lock_notifier_v1` for compositor-reported lock state. Older Hyprland versions without it are rejected.
- `ext_data_control_manager_v1`, or the older `zwlr_data_control_manager_v1`, for clipboard ownership and selection changes. Modern Hyprland can use the `ext` protocol; the `wlr` protocol is not mandatory.

## Pair without replacing the existing Mac pair

Keep the current Mac identity and Windows configuration intact. Create a separate ignored profile directory on each computer:

```sh
mkdir -p local-pairing/linux-mac
```

On Linux, create a new local identity and export its public certificate:

```sh
./target/release/unikvm identity init local-pairing/linux-mac/identity.bin
./target/release/unikvm identity export local-pairing/linux-mac/identity.bin local-pairing/linux-mac/linux.der
```

On a Mac already using `local-pairing/identity.bin`, export that existing identity's public certificate:

```sh
./target/release/unikvm identity export local-pairing/identity.bin local-pairing/linux-mac/mac.der
./target/release/unikvm identity fingerprint local-pairing/identity.bin
```

Exchange only `linux.der` and `mac.der`. Never copy `identity.bin` between computers. Compare each full SHA-256 fingerprint directly with the source computer before trusting it. Verify the received certificate with:

```sh
./target/release/unikvm peer verify local-pairing/linux-mac/mac.der MAC_FINGERPRINT
# On Mac, instead:
./target/release/unikvm peer verify local-pairing/linux-mac/linux.der LINUX_FINGERPRINT
```

Create `local-pairing/linux-mac/linux-agent.toml` on Linux. Replace the placeholders with this pair's LAN addresses and verified fingerprint. This example places the Mac to the left of Linux:

```toml
schema_version = 1
log_level = "info"

[network]
listen = "LINUX_LAN_IP:24800"
identity = "identity.bin"

[[network.peers]]
address = "MAC_LAN_IP:24800"
certificate = "mac.der"
fingerprint = "MAC_FINGERPRINT"

[input]
mode = "bidirectional"
peer_side = "left"
peer_fingerprint = "MAC_FINGERPRINT"
file_drag = false
allow_locked_receive = false

[clipboard]
peer_fingerprint = "MAC_FINGERPRINT"
files = false
```

Create a separate `local-pairing/linux-mac/mac-agent.toml` on Mac. Mirror the network addresses and fingerprint, use `certificate = "linux.der"`, `peer_side = "right"`, and `identity = "../identity.bin"` to retain the existing Mac identity. Set `file_drag = false`, `allow_locked_receive = false`, and clipboard `files = false` in this profile. Do not edit the existing Windows profile. Paths resolve relative to the selected config file.

Allow the configured UDP port through each firewall. First use explicit peer addresses; [mDNS discovery](manual-pairing.md#discover-the-paired-address) can be enabled after manual pairing works. On Mac, retain Accessibility permission and grant Input Monitoring if requested.

Stop the existing Mac agent before starting the alternate profile: the local IPC endpoint permits one agent per user. Start each agent in its desktop terminal:

```sh
# Linux
./target/release/unikvm-agent --config local-pairing/linux-mac/linux-agent.toml
# Mac, instead
./target/release/unikvm-agent --config local-pairing/linux-mac/mac-agent.toml
```

Wait for `authenticated peer connected` and `clipboard sync connected` on both terminals. `unikvm status` alone proves only that the local agent is running.

## Switch and recover

Start with one output on each computer. Release held keys/buttons, then move the Linux pointer through its left edge to use the Mac. Cross the Mac's right edge to return. Repeat with the Mac's trackpad in the other direction. Keyboard focus follows the pointer.

Linux starts capture at its configured edge, not through a global Ctrl+Shift+F9 binding. While Linux is forwarding, Ctrl+Shift+F10 releases the pointer lock and returns input locally. The Mac retains its usual shortcuts; Fn may be needed for F9/F10.

Linux cannot globally observe physical takeover in other Wayland applications while it is receiving remote input. Configure a compositor emergency shortcut before relying on sharing. These CLI commands use the same-user IPC endpoint:

```sh
/path/to/unikvm/target/release/unikvm disconnect
/path/to/unikvm/target/release/unikvm connect
```

`disconnect` stops this agent's peer connections and releases its input sessions; `connect` resumes connections. Add an emergency binding using the absolute binary path. Hyprland 0.57.2's Lua configuration uses:

```lua
hl.bind("CTRL + SHIFT + F10", hl.dsp.exec_cmd("/absolute/path/to/unikvm/target/release/unikvm disconnect"))
```

For older Hyprlang configurations:

```ini
bind = CTRL SHIFT, F10, exec, /absolute/path/to/unikvm/target/release/unikvm disconnect
```

Verify the binding locally before starting the pair. The compositor binding is the recovery path while Linux receives input. If the compositor handles the same Ctrl+Shift+F10 chord while Linux sends, it disconnects the peer too; use `unikvm connect` to resume. Without that compositor interception, the capture-side handler returns locally while keeping the peer connected.

## Boundaries and paired test

- Clipboard support is **plain UTF-8 text up to 64 KiB**. HTML falls back to its plain-text representation. Images, files, native file drag/drop, and Linux clipboard UI are unsupported. New copies made after connection are shared; the clipboard present at startup is not broadcast. Supported privacy markers are skipped, and imported text is marked to avoid feedback loops.
- Keyboard forwarding preserves supported physical key positions, not composed text. The initial Linux keymap/group is used; dynamic layout-group switching, IME composition, media keys, and multitouch gestures are not synchronized. Start with one layout/group 0 and test punctuation and modifiers in both directions.
- The first advertised logical output supplies the fixed left/right layout. There is no monitor picker. Restart after changing output arrangement, scale, transform, or keymap. An observed geometry change disables this backend until restart. Keep the chosen external edge free of other local outputs.
- Locked input reception is unsupported. Hyprland lock notifications suspend input and clipboard availability. This is not a login-screen or lock-screen remote-control feature.

With blank editors open, test keyboard, pointer, click, and scroll in each direction. Copy fresh Unicode text on Linux and paste it on Mac; then reverse it. Test the emergency shortcut, disconnect/reconnect, stopping either agent while a modifier/button is held, and normal local input afterward. Compare native Wayland apps first. Record the actual Hyprland version and whether both physical computers passed; headless compositor checks do not prove this physical pair.

## Native probes

The regular agent never injects test events on startup. Build the separate Linux
probe and check capabilities in the intended desktop session:

```sh
cargo build --locked -p unikvm-platform --example wayland_probe
./target/debug/examples/wayland_probe --check
```

`--capture --left` (or `--right`) waits 20 seconds for that edge, captures for
three seconds, then restores local control. Ctrl+Shift+F10 returns sooner. It
prints category counts only. `--exercise` explicitly injects F24 and small pointer
movement; run it only with a blank disposable desktop target.

For automated native regressions, use a **separate disposable Hyprland compositor**
and set its `XDG_RUNTIME_DIR` and `WAYLAND_DISPLAY` on every command. Clipboard
tests replace that compositor's selection; `wl-copy` and `wl-paste` are test tools,
not application dependencies:

```sh
cargo test --locked -p unikvm-platform clipboard::linux::tests -- --include-ignored --test-threads=1
cargo test --locked -p unikvm-platform input::linux::tests::native_sink_releases_held_keys_and_buttons -- --ignored --exact
```

To drive capture automatically, first run `wayland_probe --exercise` to move away
from the edge, start `wayland_probe --capture`, then run
`wayland_probe --drive-capture` from another process after one second. The driver
keeps a native virtual pointer alive and sends relative motion, buttons, scroll
and keyboard input. Replace the driver with `--drive-escape` to check Ctrl+Shift+F10.
Do not run either driver against your physical desktop during ordinary work.
The ignored locked-session test requires an already rendered session lock on the
disposable compositor; never use it to lock the production desktop remotely.
