# Architecture

paxri runs one gateway per device. The gateway owns its private key, listens on configured addresses, and keeps peer connections alive independently of the CLI and GUI. Both clients send requests to the same local management endpoint. Quitting the desktop leaves forwarding rules active.

```text
CLI or GPUI → local IPC → gateway A ⇄ authenticated peer session ⇄ gateway B
                                                                    ├─ native PTY
                                                                    ├─ file transfer
                                                                    └─ local TCP service
```

## Workspace

| Package | Responsibility |
| --- | --- |
| `apps/paxri-gateway` | Pairing approvals, listeners, access checks, child processes, persistent settings, and IPC |
| `apps/paxri-cli` | The `paxri` binary, command definitions shared with the GUI, gateway management, and terminal I/O |
| `crates/paxri-ui` | Shared GPUI controls, device and session views, terminal emulator, ANSI painting, cursor and key encoding |
| `mobile/android` | Android GPUI host, pairing and transport, touch navigation and system keyboard |
| `apps/paxri-gui` | GPUI application, device management, dockable terminal sessions, and shared CLI dispatch |
| `crates/paxri-core` | Transport-independent session and stream types, forwarding, half-close, and reverse listeners |
| `crates/paxri-native` | iroh identities, peer discovery, relay selection, direct paths, and connection reuse |
| `crates/paxri-control` | Local IPC framing and gateway status |
| `crates/paxri-config` | TOML, aliases and short IDs, GUI preferences, and startup settings |
| `crates/paxri-terminal`, `crates/paxri-files` | PTY and file-transfer framing and implementation |

The native adapter multiplexes reliable ordered streams over a shared iroh connection. A future transport such as WebRTC can implement the same session and stream interfaces, including independent write-side EOF. A browser client and automatic relay promotion are future work. [Protocol](native-protocol.md)

## P2P request deadlines and retries

Treat every P2P request as fallible, including calls on an established direct or relay connection. A peer can disappear while its presence still reads online. It can also commit a change and disconnect before the reply arrives. In that case the caller knows it lost the reply and has no proof of the remote outcome.

Desktop and Android use `paxri_core::request::read_only` for the remote terminal and forwarding directories. Each query shares an eight-second deadline across queueing, both attempts and backoff. Each stream attempt gets up to three seconds. A timeout or transient transport error permits one retry after a randomized 200–400 ms delay. Each attempt resolves the same paired device ID to its current live session and opens a fresh stream. Rejections, invalid replies and revoked pairings finish the request immediately. Dropping the request cancels queued work and any retry. The gateway releases its network slots during backoff and limits directory attempts to eight per gateway and two per peer.

The desktop IPC client allows five additional seconds to reach its local gateway and receive the result. Closing an outstanding directory IPC call cancels the gateway query. Android calls the same protocol functions in process. The CLI shell uses the same terminal list before creating its session. All three clients give terminal history transfers five seconds per progress interval. Concurrent health checks share a single three-second device information request on the exact connection. Both desktop and Android serve that request. A valid error reply also confirms a round trip. Pair approval and unpair notifications have separate two-minute policies. File setup allows thirty seconds for the ready reply.

### Extending the shared request policy

Each protocol declares the operation's replay policy and supplies its codec. The native adapter resolves the peer and opens the stream. CLI, IPC handlers and UI observe the result once. Presence recovery may reconnect a peer independently. Reconnection alone does not authorize replay of an application request.

Start one monotonic deadline when the gateway accepts a request. Queueing, dialing, opening the stream, writing, reading the reply and waiting between attempts all consume it. Cap each attempt by the smaller of its own limit and the remaining time. Bound attempts and concurrency per peer and globally. Use capped backoff with jitter for interactive retries. Only durable background notices persist an absolute local deadline across process restarts. On resume or restart, check it before dialing.

Each attempt records whether any request bytes may have reached the peer. A transient failure before any bytes could be sent can be retried within budget. After a possible write, the operation's replay policy decides. Permission denials, invalid requests, unsupported protocol versions and local cancellation end ordinary attempts immediately. A caller can receive local completion, a confirmed reply, a definite failure before dispatch, a remote rejection, or an unknown remote outcome. Cancellation after dispatch can also have an unknown outcome. Pair approval already defines an explicit withdrawal for that case.

The pairing issuer expires unanswered approvals against its own monotonic clock. Retries of a pending request share its original deadline. A future wire extension can carry the sender's remaining duration so the receiver can also cap work by that budget. The client ignores stale replies after cancellation or replacement. Log the operation, request ID, attempt, elapsed time, last phase and terminal outcome so a silent peer and a lost reply can be distinguished where the protocol provides evidence.

| Operation | Completion and replay policy |
| --- | --- |
| Read a peer’s terminal list or forwarding rules | Both directories use the shared executor. A slow or silent peer finishes within the query budget, including under contention. Session list request IDs guard against stale UI updates. |
| Request pair approval | Existing behavior. Preserve the request ID across the one retry and share the 120-second approval deadline. Cancellation withdraws this specific generation. |
| Remove a pairing | Local commit completes the user action. A single background worker per identity owns notification attempts. Each attempt has at most eight seconds, with a 45-second retry delay and at most four concurrent deliveries. Delete the notice when its original 120-second window ends. |
| Create a remote forward or managed terminal | A lost reply can follow a successful create. All forwarding changes are sent once. A missing or unreadable reply reports an unknown outcome and an instruction to refresh the rules. A remote rejection returns the peer’s reason. For a terminal, reconcile the existing session key through List and Attach. |
| Start a command, send terminal input or transfer file bytes | After a possible write, return an unknown outcome or surface the interruption. Bound setup and monitor transfer progress or session liveness separately. A long-lived shell can legitimately stay idle. Resume only at a position the protocol can verify. |

For replayable mutations, negotiate support before sending a new wire envelope. The client reuses one request ID for every attempt. The receiver scopes it to the authenticated peer, pairing generation and operation, verifies that the payload matches, and coalesces concurrent duplicates. Save the receipt with the durable mutation, return the saved result for a duplicate and retain it for at least the retry window. Operations with external side effects need a stable resource key and a way to reconcile state after a crash before they can opt in. Older peers keep their current wire format and single-dispatch semantics for ambiguous mutations.

The next migrations are receipt support for remote forwarding mutations and common timing rules for stream setup and liveness. Exercise each migration with a silent disconnect, a lost reply after remote commit and cancellation during backoff. Durable operations also need restart, expiry, duplicate delivery and re-pairing tests.

## Gateway lifecycle

Linux and macOS use Unix domain sockets. Windows uses a local named pipe. `--ipc` or `PAXRI_IPC` selects an explicit endpoint. Access to the local management endpoint grants control over this node. Desktop and Android serialize profile edits with the same file lock. User settings, peer grants and forwarding rules live in `node.toml`. Learned addresses, peer history and queued withdrawals live in `state.db`, a SQLite database shared by the profiles in that directory. Each row belongs to a profile filename. A change to one peer updates its own rows. An edit affecting both stores first records the changed rows and expected grants in SQLite, then atomically replaces the TOML file. Recovery compares every affected identity and pairing generation against the current grants before publishing the staged rows. The private key is a separate file held by the gateway.

- **Per user.** A desktop can start its sibling gateway, attach to a running gateway, or manage startup policy. The login mode starts it when the user signs in. The CLI can do this on headless systems.
- **Linux.** A systemd installation uses a service account and a group-controlled socket. Docker runs its own non-root gateway. [Installation](installation.md)
- **macOS.** User startup uses a LaunchAgent. A system LaunchDaemon can run as a designated user. The packaged template expects a dedicated account and a writable data and socket directory. [LaunchDaemon template](../packaging/macos/org.paxri.gateway.plist)
- **Windows.** Boot or login startup uses Task Scheduler with an ordinary user identity. Administrators can also register `paxri-gateway.exe --windows-service --config FILE --key FILE` as the `paxriGateway` service and grant its service account access to those files. Keep the desktop in the interactive login session.

## Forwarding and session lifetime

A local forward accepts a local TCP socket and asks the peer to connect to the target TCP address. A remote forward asks the peer to bind a listener, then each accepted connection gets its own stream back to the initiating gateway. Both directions support multiple clients. A rule can bind to a single interface or a wildcard address.

`paxri connect PEER HOST:PORT` opens a TCP stream directly without a local TCP port. After the local IPC handshake, a four-byte big-endian length wraps chunks of up to 32 KiB on IPC. A zero-length frame signals write-side EOF. The native network stream carries raw TCP bytes after its opening handshake. A failure on one logical stream does not terminate the other streams on that peer session.

Managed shell attachments can also own X11 and SSH agent reverse routes. The initiating CLI or desktop supplies its local SSH agent endpoint and display credentials through local IPC. On Windows, a private VcXsrv started for an attachment belongs to the initiating process’s job object. The gateway registers each route for the authenticated peer until that attachment closes. The shell host keeps its endpoint paths across detach and assigns accepted sockets only to the current viewer. [Terminal forwarding](native-protocol.md#terminal-forwarding)

## Desktop workspace

The desktop runs one GUI per graphical session. Before creating a window, a graphical launch claims a local IPC endpoint or asks its owner to activate the last used window. On Linux the endpoint is scoped to the display, on macOS to the user, and on Windows to the login session. The running GUI keeps its gateway, configuration and open tabs. A closed or crashed GUI releases ownership so the next launch can start a new workspace. GUI subcommands run directly in the calling process.

The Devices workspace combines a searchable paired-device sidebar, pairing requests, and connection details. Its Sessions view lists open terminal views and the initiating device’s shells on connected peer gateways. Desktop and Android merge local views and gateway entries into one filtered list. The header count, rows, launch targets and refresh notices use the same result. Each peer list request has an ID. Only the current request can update the list or prune saved titles. Its Port forwarding table lists locally stored rules and rules involving this device on connected peers. Either endpoint can manage a rule. The creating gateway stores and applies changes, including pause and resume, and checks the requesting device against the rule’s peer identity. The GUI subscribes to peer connection changes on the local management socket. New terminal sessions require an online shell host. A disconnected terminal keeps its output until its tab is closed. The gateway checks advertised shell and command-execution support for CLI requests. Desktop peers that predate capability exchange retain their existing shell entry points. All windows share one management controller. Pairing, rule creation and editing, and removal confirmation open in borderless native child windows owned by the initiating workspace. Each dialog uses a fixed size for its form, a draggable title with a close button, and a fixed action bar below its scrollable content. Pairing is modeless so the workspace stays usable while waiting for a peer. Forwarding rule forms and removal confirmations are modal. Their owner shows a dimmed backdrop and accepts input again when the dialog closes. The title-bar close button and the footer dismiss button perform the same action.

Each native window has a dock with horizontal or vertical tabs. Devices and Settings share the same resizable navigation column. It sits beside the page with top tabs and below the tab list with left tabs. Dragging the divider adjusts the width down to a minimum of 176 logical pixels. The divider preserves the chosen width when switching pages in the same window. Tabs can be reordered, detached, joined to another window, or renamed inline. The top tab strip keeps a 4-pixel inset on each side and the same gap between tabs, scroll arrows, and the **+** button. Its top and bottom insets are measured inside the visible window frame and title bar separator. A terminal tab keeps its emulator state across moves. Closing the tab detaches from the PTY. The peer gateway keeps the shell available in Sessions. The terminal uses the configured cursor shape during typing, selection, and IME composition. It honors remote cursor movement, visibility, blinking, and title changes, uses the configured ANSI palette, and supports mouse selection, scrollback, IME composition, and keyboard input.

In a desktop terminal, right-click to copy a local selection and clear it. With no local selection, a program that captures the mouse receives the right-click and can copy its own selection. In an ordinary shell, right-click pastes. Hold Shift while dragging or right-clicking to use local selection and paste inside a mouse-aware program. The default paste shortcut is Ctrl+Shift+V on Windows and Linux, or Cmd+V on macOS. With the default bindings, Ctrl+V on Windows goes to the remote terminal.

Terminal programs can copy text to the desktop or Android clipboard using OSC 52. The client applies clipboard writes from the active terminal’s live output. Clipboard reads and clipboard writes in replayed session history are ignored.

Desktop and Android build `crates/paxri-ui` against the same workspace-pinned GPUI core (`gpui-pre`). Desktop uses native window and rendering backends. Android keeps its `gpui-mobile` activity and input backend. The shared UI crate owns the palettes, buttons, device rows and headings, session list, VT state and terminal canvas. The desktop app adds its dock, settings, form controls and window focus handling in `apps/paxri-gui/src/components`. On Android, an embedded `MobileGateway` runtime owns the Tokio runtime, transport `Client`, and background network refreshes independently of the UI activity, talking to the OS foreground service (`ConnectionService`) through a platform-neutral `GatewayHost` trait so future mobile hosts (such as iOS) can plug in behind the same boundary. Returning to a device keeps each session’s PTY and emulator alive until the user closes it, the pairing is revoked, or the gateway stops.

IME adapters resolve the native event order, then use the shared GPUI input handler to update preedit, commit text, or cancel. Cancel discards the temporary text. A form field also restores the text and selection it had before composition. Only committed text reaches the terminal PTY. Windows alone can fall back to the remaining printable ASCII on a confirmed switch to direct input. X11 ends preedit on `PreeditDone`, while Wayland applies its pending commit and preedit together on `done`. macOS continues to use AppKit's text-input callbacks. Android fields use the same composition operations; the terminal keeps its native keyboard session and keybar modifiers and shares the terminal preedit model with desktop.

The embedded gateway reads the same `node.toml` schema as the desktop gateway. Android resolves peer aliases to endpoint IDs in memory for sessions and transport. Edits retain the on-disk aliases and use the shared configuration file lock. The activity and background service use the same loader to initialize the terminal keybar and Android’s UPnP default.

The settings editor groups related TOML tables by task. Gateway shows the current status, start and stop controls, restart, and the `gateway.startup` and `gateway.session_keep_alive` preferences. The same page includes diagnostics and the device ID. Network maps to `[native]`. Interface contains Appearance for `[gui]` and Terminal for `[gui.terminal]` under separate headings. Terminal controls groups hardware keyboard shortcuts in `[gui.controls.shortcuts]` with the clipboard, link and bell switches in `[gui.controls]`. Desktop adds X11 forwarding and SSH agent forwarding to the same Features group. New desktop terminals read these preferences. CLI terminals opt in with command-line flags. Restored terminals use the subset available in the original shell. Desktop and Android share the binding editor and key matcher. This device contains root keys such as `device_name`. Configuration rows show their full TOML paths. Ctrl+F (Command+F on macOS) searches names, paths, descriptions, and aliases across groups.

In **Settings → Interface → Terminal**, a live preview uses the same text grid as an open session. The font picker lists monospaced families installed on the computer running the GUI. In `[gui.terminal]`, `font_family = ""` uses the platform default, `line_height` sets the row height (16–32 logical pixels, default 18), and `letter_spacing` adds to the font’s natural cell width (−1 to 4 logical pixels, default 0). Open terminals recalculate their grid and send the new row and column counts to the remote PTY.

The shared section mapping lives in `crates/paxri-ui/src/settings/catalog.rs`. To add a preference, declare a `SettingSpec` with its local key, English title, description, and search aliases. Pass it and its control to `SettingsGroup::setting`. The editor derives the displayed path, navigation, and search results from these declarations. Use `Ui::setting_choice` for typed options, `Ui::setting_toggle` for booleans, or `TextSetting` for a string with an editable draft and Save/Cancel actions. The page binds changes to the existing gateway or GUI command.

## Windows development sync

From a Linux checkout, `python3 scripts/sync-windows.py --host WINDOWS_SSH_HOST --watch --dev` synchronizes source to `~/paxri` on a Windows machine over SSH. Both hosts need Python and a working Rust toolchain. The updater builds both checkouts, installs successful builds, and restarts running development binaries. Gateway restart closes its active streams. The Windows desktop restarts in the signed-in user’s session. Set `PAXRI_DEV_BUILD_HOST=windows` to sync and build on Windows only.

The watcher reuses Cargo’s dev build cache in `target` and updates the executables in `target/debug`. To also run the watched GUI from an existing Windows portable folder, put that folder’s absolute path on one line in `target/dev-watch/gui-directory.txt` in the **Windows checkout** (UTF-8). On the next development update, the watcher copies the incrementally built GUI there and restarts it if it is running. The portable CLI and gateway keep their installed builds. Remove the file to stop updating the extra GUI copy.

To run the development watcher as a user service, use a checkout at `~/paxri`, put `PAXRI_DEV_WINDOWS_HOST=your-host` in `~/.config/paxri/dev-watch.env`, then link and enable [paxri-dev-watch.service](../packaging/linux/paxri-dev-watch.service). The watcher matches running Linux application units named `paxri-gateway.service` and `paxri-gui.service`.
