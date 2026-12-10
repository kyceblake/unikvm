# Security

Windows-owned mouse return drags require an opted-in input/file peer and an `EDGE/2` session. The return's fresh nonce binds metadata to that peer and connection. Native helper activation occurs only after the Mac ends its injected drag and Windows restores local pointer ownership. Only an activated local-return helper can record native release; normal forwarded drags retain their separate release gate. Timeout, Escape, a changed button/key state, or a mismatched coordination frame cancels setup. No file bytes are requested until native drop and receiver approval.

The agent exposes health and clipboard status over native local IPC. It also serves pending offer details and accepts approval decisions through the same authenticated connection. Decisions are bound to a random local identifier for the current offer.

- Windows names its pipe using the logon SID, sets an explicit DACL for that SID, and rejects remote clients. The CLI opens the pipe at identification-only impersonation level and checks that the pipe owner matches its user SID before sending a request. First-instance creation prevents concurrent agents on the same endpoint. Other accounts guessing and precreating a pipe name can cause denial of service. The owner check rejects a forged response from such an account. [Microsoft named pipe security](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights)
- Linux and macOS use a socket in a user-owned mode-0700 directory. Both endpoints compare effective user IDs using native peer credentials. A lock serializes binding, stale socket removal, and shutdown cleanup. The fallback under `/tmp` can be precreated by another local user, resulting in a startup failure. The ownership check fails closed. [Tokio peer credential implementation](https://docs.rs/tokio/latest/src/tokio/net/unix/ucred.rs.html)
- The agent bounds each exchange by time and frame size. A stalled local client can delay other local requests for up to one exchange deadline per connection. Processes with the same user or logon rights and OS administrators are inside the local trust boundary.

The tray and approval helpers run separately from the agent over the same user-scoped IPC. The agent exposes only its configured paired devices to the tray. Connect, Disconnect, and Exit affect the local agent. Cancel requires the ID of a transfer that is still active, and the approval helper receives only a display label and size for its offer. The helpers are launched from an executable beside the agent.

## Manual peer trust

The opt-in QUIC endpoint uses TLS 1.3 and requires client certificates. Each configured SHA-256 fingerprint must match the imported public certificate. Rustls validates outgoing connections against the intended peer and incoming connections against the configured trust set. The application requires an exact match of the presented leaf before exchanging readiness frames. TLS resumption is disabled so a reconnect presents certificates again. In manual-only mode, an incoming connection must use the configured source IP for that peer. Discovery mode permits a trusted peer's source IP to change and continues to require address validation and certificate authentication. One incoming session slot per peer and a separate limit of eight concurrent incoming handshakes keep connection handling bounded.

mDNS publishes the certificate fingerprint and listening endpoint on the selected LAN interface. Advertisements supply address hints for fingerprints in the local config. A spoofed hint can cause failed connection attempts, with retries governed by the transport's backoff. A successful session still requires proof of possession of the pinned private key.

Installation identities use self-signed Ed25519 certificates. The device ID is the first 128 bits of the certificate digest. Trust uses the entire SHA-256 fingerprint. Windows protects the private identity file using current-user DPAPI. macOS and Linux use an owned file with mode 0600 or stricter. macOS Keychain and Linux Secret Service integration are future work. Use a directory that only the account owner can modify.

## LAN requirements for later phases

Input control is disabled unless the local config explicitly selects a mode and a pinned peer fingerprint in `[input]`. Each receiver checks local focus and desktop access before granting an input session on the selected authenticated connection. Physical activity on the receiver revokes the grant. Each native backend filters its own synthetic events to prevent feedback. Fixed frames, a bounded capture queue, and a renewable lease limit the input session. Logs record session lifecycle and errors without recording input events.

`input.allow_locked_receive` is a separate opt-in. On macOS, it permits reception on this user's already logged-in, active console session while normally locked; it does not permit sending protected local input or receiving into unrelated Secure Input fields. Missing or malformed session identity, console, or login state denies reception. Local keyboard takeover cannot be guaranteed while the OS withholds protected events; the unlocked sender's emergency shortcut and the existing lease remain active. Windows locked reception remains unsupported without a separate authenticated privileged injector. The standalone Windows capability probe never injects input or receives network data.

Clipboard sync requires reciprocal `[clipboard]` opt-in for each pinned peer. Clipboard protocol v6 checks each peer’s readiness and explicit file settings. An eligible file copy sends filenames and sizes to these peers. The sender requires a paste request and an approval tied to the same offer ID on the same authenticated connection before it streams file bytes. The same-user approval helper receives a separate local identifier. Inline copies of up to 5 MB transfer automatically and larger inline copies require approval. Payloads are limited to 50 MB per copy. Each session starts from the current clipboard sequence without sending existing content. The agent skips supported privacy markers and protected desktop sessions. Unmarked sensitive content can still be shared. Incoming offers must have the selected peer's origin and a newer revision. The receiver checks the native clipboard sequence before showing the file prompt and publishing the completed data. Imported entries are marked to suppress retransmission. Raster data is checked against pixel dimensions and decoded size. HTML is passed to the native clipboard as data.

Treat mDNS, IP addresses, hostnames, and advertised IDs as untrusted hints. Pairing requires explicit approval and verification of both peer identities using a reviewed certificate fingerprint workflow or vetted PAKE. Bind a persistent random device ID to the verified certificate identity. Reconnect only against pinned trust and support revocation. Give input, clipboard, and file receipt separate permissions.

Use reliable streams for key and button state and bound every message, stream, and queue. Leases and disconnect paths must restore local control and release held synthetic state. Logs may contain operational state and counts. Keep key data, clipboard contents, and secrets out of logs.

Opt-in performance diagnostics add aggregate timings by input category and elapsed time and byte counts for completed file streams. They record no key identities, pointer coordinates, filenames, paths, or clipboard contents. Diagnostics use the existing authenticated input stream and add no remote configuration or access.

UniKVM streams accepted payloads on a separate QUIC stream and verifies their byte count and BLAKE3 digest. Received files go in randomly named staging directories inside the user’s local profile on Windows or the private IPC directory on macOS. It validates each remote basename, creates each staged file without replacing an existing file, and exposes only completed batches to the native clipboard. The operating system or receiving app handles placement and naming when the user pastes.

The Windows native drop preview takes an existing, single-file offer from the same pinned clipboard connection. Its same-user IPC exposes metadata and a local offer ID. Explorer requests the contents after release. The agent resolves the request against the active offer, uses the normal receiver approval, and returns a staging path only after verifying the payload. The helper reports completion against the same ID. The native drop leaves the receiving clipboard intact. Drop metadata, paths, and contents stay out of logs.

`input.file_drag` enables edge handoff between Finder and Explorer for the same pinned peer that has input and clipboard file sharing. The source helper supplies a recent local file path over same-user IPC. The source agent requires an unlocked desktop, a held primary button, and the configured screen edge. The receiving agent reserves the input session, binds the metadata-only drag offer to a nonce on that exact authenticated connection, and waits for the native helper to arm before granting control. The drag offer stays unavailable to ordinary Paste. A forwarded primary-button release enables the native drop target to request the offer and display the normal receiver approval. Ending the input session before release cancels the reservation.

On macOS, AppKit supplies the local destination URL through its file promise. The helper requests the verified staging path after the native drop and publishes a complete copy in the coordinated destination without replacing an existing file. The remote offer carries only the source filename and size for the promise. The receiving clipboard stays intact.

The Windows sender uses the same authorization and grant sequence. The Explorer edge helper reads only the local file reference from OLE and declines the local drop. A physical button or key transition invalidates a pending handoff. Once the pinned receiver grants control, the Windows monitor uses tagged Escape events to end the original Explorer drag and captures the eventual button release.

### Hyprland session boundary

The Linux backend requires compositor lock-notify and stops native capture,
input reception and clipboard access when locked, disconnected or after an
output-layout change. It runs as the desktop user, uses Wayland virtual input and
an edge layer surface, and never opens `/dev/input` or `/dev/uinput`. Linux locked
reception, file transfers and file drags are rejected explicitly. Text is bounded
to 64 KiB; supported privacy MIME markers and imported-selection markers prevent
ordinary sensitive-offer sharing and clipboard echoes.

Wayland does not provide global physical-input observation to an ordinary client.
While Linux receives input, a compositor binding to `unikvm disconnect` is the
emergency local takeover path. During edge capture Ctrl+Shift+F10, lease expiry,
queue overflow, compositor failure and shutdown release capture. Configure and
test that compositor binding before using the pair. See [Hyprland setup](linux-wayland.md).
