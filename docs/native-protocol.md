# Native protocol and configuration

paxri gateways share an authenticated connection using the iroh QUIC ALPN `paxri/session/1`. Each application operation opens an independent reliable, ordered, bidirectional stream.

## Node configuration

Each computer owns one version 1 TOML file. For a working pair of device configurations, start with [home.toml](../examples/home.toml) and [laptop.toml](../examples/laptop.toml). Replace the example Ed25519 public keys with your devices’ keys or pair interactively. `paxri config check FILE` validates a file locally.

Network settings belong in `[network]` and `[network.turn]`. Existing profiles using `[native]` and `[native.turn]` remain readable. Saving a network setting renames the table and keeps its other values and comments. Use one table name per profile. Older builds that share the file still require `[native]`.

| Key | Meaning |
| --- | --- |
| `version` | Integer `1` |
| `device_name` | Display name, defaulting to the computer name |
| `peers.<alias>.pairing_id` | Approval request ID for pairings established by two gateways with unpair support |
| `gateway.ipc_transport` | Resident Unix IPC transport, `socket` (default) or `fifo`. Takes effect on the next start |
| `gateway.startup` | `manual`, `gui`, `temporary`, `login`, or `system`. Use the GUI or CLI to also update OS registration |
| `gateway.session_keep_alive` | How long hosted terminal sessions survive after their device disconnects: `5m` (default), `30m`, `1h`, `6h`, `24h`, or `forever`. Changes apply to running sessions |
| `gateway.background_service` | Keep the embedded mobile gateway running in a background foreground service when switching apps or closing the window (default `true`) |
| `gateway.screen_off_keep_alive` | Hold CPU and low-latency Wi-Fi locks while the embedded mobile gateway runs so screen-off does not drop connections (default `true`) |
| `gateway.limits.max_peers` | Maximum paired devices allowed when adding new pairings (default `64`, range `1`–`256`) |
| `gateway.limits.max_terminal_sessions` | Maximum concurrent hosted terminal and command sessions (default `16`, range `1`–`128`; takes effect on gateway restart) |
| `gateway.limits.max_forwards` | Maximum forwarding rules stored in this node’s configuration when creating new rules (default `64`, range `1`–`256`) |
| `gateway.limits.max_forwards_per_peer` | Maximum forwarding rules a paired peer can create via type 7 rule management, capped by `max_forwards` (default `32`, range `1`–`256`) |
| `gateway.limits.max_reverse_listeners` | Maximum active peer-requested TCP and UDP listeners accepted on type 4 streams (default `64`, range `1`–`256`; takes effect on gateway restart) |
| `gateway.limits.max_concurrent_streams` | Maximum concurrent application streams per direction (default `256`, range `1`–`1024`; takes effect on gateway restart) |
| `gui.controls.shortcuts.copy` | Custom copy shortcut, for example `"Ctrl+K"` |
| `gui.controls.remote_clipboard`, `clickable_links`, `terminal_bell` | Allow OSC 52 clipboard writes, open terminal links, and play the terminal bell. All default to `true` |
| `gui.controls.x11_forwarding`, `gui.controls.ssh_agent_forwarding` | Enable display or SSH agent forwarding when opening a desktop terminal on a capable peer. Both default to `false`. The CLI enables forwarding per invocation with `-X` and `-A`. |
| `gui.appearance` | `system` (default), `light`, or `dark` |
| `gui.tab_placement` | Position of the workspace tab bar in all windows, `top` (default) or `left` |
| `gui.terminal.scheme` | `follow-app` (default), `light`, `dark`, or `midnight` |
| `gui.terminal.zoom` | Initial terminal scale from 0.5 to 2.0 (default 1.0). Android saves pinch and keyboard zoom here |
| `gui.terminal.cursor_shape`, `blink_cursor` | `underline` (default), `bar`, or `block`. Blinking defaults to false |
| `network.directory_urls` | Directory source URLs. Omit to use the paxri Worker. An empty array disables fetching. |
| `network.relay_urls` | Up to 64 distinct HTTP(S) relay URLs without embedded credentials or fragments. Omit to use official and discovered nodes. An empty array disables native relays. Use HTTPS for public deployments. |
| `network.relay_url` | Existing single-relay setting. Use one of these two keys per profile. |
| `network.upnp` | Allow UPnP discovery and UDP mappings on the default router (desktop default `true`, Android default `false`). PCP and NAT-PMP remain enabled |
| `network.allow_proxy_bypass` | Compare the system route and available non-VPN routes by RTT. Defaults to false. Reads the older `lan_port_mapping` key |
| `network.turn.urls` | Optional pinned TURN URIs. An empty array disables TURN. Omit to follow the selected directories. |
| `network.turn.enabled` | Allow TURN candidates from either paired gateway (default `true`). `--no-relay` disables them. |
| `peers.<alias>.endpoint_id`, `ticket` | 64 hex digits identifying the device and an optional user-supplied bootstrap ticket |
| `forwards.<id>.name` | Optional display label (duplicates allowed; omitted when unnamed) |
| `forwards.<id>.listen`, `direction` | Listen address and `local` (default) or `remote` |
| `forwards.<id>.peer` | Paired device that owns the other end |
| `forwards.<id>.protocol` | `tcp` (default), `udp` or `both` |
| `forwards.<id>.target` | Destination host and port, or a loopback port |

The gateway stores learned addresses, device details and last connection changes in `peer_state`, local UDP port hints in `local_transport`, and queued notifications in `pending_unpairs`. These tables live in the SQLite database `state.db` beside the profile. Profiles in the same directory have separate rows keyed by their TOML filenames. Each cached peer must match a configured endpoint and its pairing generation. Only the TOML configuration grants access.

Desktop and Android use the same database format. On first open, an existing profile moves its observations and pending notices out of TOML and discards any legacy TOML invitation token. Previous JSON state files are removed after their data is committed to SQLite. Recovery checks the grants before importing an interrupted edit. Explicit bootstrap tickets remain in the profile.

A listener can bind to loopback, a particular interface, `0.0.0.0` or `[::]`. Port zero asks the OS for an available port. A bare port in the GUI or CLI uses IPv4 loopback. Each receiving (listening) host enforces unique non-zero listen ports per protocol, while the same source/target port can be forwarded to any number of receiving devices (or distinct listen ports) in either direction.

Both endpoints can manage a forwarding rule. The creating gateway stores each rule under a unique key in `[forwards.<id>]` (auto-generated as 8 hex digits when created from the GUI or Android) with an optional, non-unique `name` display label. Use `paxri forward list` to see the rule ID, display name, storage owner, protocol, direction from this device, actual bound port, target and state.

The configuration reader rejects the retired `[services]` and `[port_access]` tables, the peer fields `ssh`, `allow_terminal` and `ports`, and `gui.controls.copy_selection_on_ctrl_c`. Remove these entries before starting the gateway. Forwarding rules use `target` for the destination address. Terminal copy bindings belong in `[gui.controls.shortcuts]`.

The local `paxri status --json` response includes `relays.configured` for the saved selection and `relays.nodes` for the running gateway. Each node reports its URL, connection flag, last probe time in Unix milliseconds, and minimum RTT in milliseconds. A completed probe with a null RTT failed. Older gateways omit `relays`. Each physical peer connection can include `path_candidates`, the snapshot of its open QUIC paths. Each entry has `kind`, `address`, `selected` and end-to-end `rtt_ms`. Direct paths can include `direct_route` (system or bypass) and `local_ip`. TURN paths can include the local carrier URI in `turn_url`. The existing connection-level `path`, `address` and `rtt_ms` still describe the selected path. Older gateways omit the candidate list.

## Pairing and addressing

Pairing uses the separate ALPN `paxri/pair/1`. The code `paxri1.<endpoint ticket>.<token>` contains only the issuer’s addressing ticket and a random 128-bit invitation, without disclosing the receiver’s device information before approval. Requests use a tagged JSON envelope (`"type": "join"` or `"type": "unpair"`) of up to 16 KiB followed by FIN. Each new join carries a fresh random request ID and the initiator’s `contact` (`name`, `ticket`, `platform`, and `capabilities`). The receiver verifies the ticket’s key against the authenticated peer before asking the local user to approve.

The issuer accepts new requests with an invitation for 60 seconds. After expiry, the next local status read issues a fresh random token. The desktop pairing dialog polls this status and uses `pairing.code_expires_at_ms` to show the time left. Local status includes this Unix timestamp in milliseconds only while an invitation is available. The issuer checks expiry on every new join, including while its UI is closed. The issuer saves the original ticket, a random nonce and the absolute expiration in the profile’s SQLite row. The device key derives the wire token from all three fields. On restart the same profile and key restore the exact invitation for its remaining lifetime. Issuers reuse their UDP port hints so saved LAN tickets can still reach them. Rotation and manual refresh replace the row before publishing a new code. Reads of a live invitation leave the row untouched. Pending approval prompts live in memory. The requesting device needs only the invitation and can use its own clock settings.

The issuer saves the pairing before answering with `Accepted(contact)`. Rejected or pending requests do not disclose the receiver’s device information. The requester verifies the responder’s key before persisting it. Existing keys retain their aliases. Name collisions get a numeric suffix. Automatic code rotation keeps pending approvals and their cached replies for the original authenticated device and request ID. Manually refreshing the code dismisses pending approvals and clears cached replies. Android uses `device_name` for pairing when set, falling back to the system device name, the model and then `Android`. The Android client advertises `shell: false` and `exec: false`. Gateways report shell hosting and command execution for their own account.

The requester retries a failed exchange once with the same request ID, within a single two-minute deadline. The issuer gives a pending approval two minutes from receipt. A duplicate shares the pending approval's deadline. The issuer keeps its decision for two minutes so a retry can recover the reply. If the approval wait expires during a settings write, the issuer closes the exchange and the requester withdraws the uncertain grant.

If a submitted request is canceled, times out, or loses its final reply, the requester withdraws it with an unpair notice for that generation. Failure to save an accepted pairing also triggers a withdrawal. A queued withdrawal has the same two-minute delivery window as an ordinary unpair notice. If the requester already has a pairing or an outstanding notice for that peer, it attempts the withdrawal directly and keeps the existing record. The issuer checks pending approvals and committed pairings under the same configuration write lock.

On an established connection, each peer can open a unidirectional stream to announce updated addressing tickets. Version byte `1` precedes the sequence of UTF-8 tickets, each with a big-endian `u16` length of at most 8192 bytes. The receiver verifies the device ID before updating its cache.

Unpairing revokes the grant in `node.toml` and queues its notification in `state.db` as one recoverable transaction. The gateway closes the shared session, releases the affected listeners and returns local success. Desktop and Android send `{"type":"unpair","pairing_id":"…"}` in the background on the independent pairing protocol. The recipient can revoke only the authenticated caller and acknowledges after its settings are saved. Already-absent peers acknowledge idempotently. The recipient checks the pairing generation in the same serialized update that removes the identity. A delayed notice for an earlier generation leaves a newer pairing intact.

The sender attempts delivery immediately, waits 45 seconds after a failed attempt and allows each exchange up to eight seconds. The absolute two-minute deadline also bounds time spent waiting for a delivery slot or reply. Each saved notice requires `expires_at_ms`. Restarting either gateway leaves the sender’s original deadline intact. If upgrading a profile with a notice that predates deadlines, remove that notice’s table from the old `node.toml` before starting the gateway. Acknowledgement, superseding local approval or expiry clears the corresponding notice. Expiry completes local cleanup even if the peer never reconnects. A peer that first returns after expiry can still display its old pairing entry, and the sender continues to deny it access.

A gateway announces its availability to paired peers by establishing the shared session when it starts, learns a new pairing or address, or regains local network or relay connectivity. Each side observes admission and closure on the same connection. Losing a live connection triggers an immediate dial followed by up to three retries, with delays of two, five and fifteen seconds. The gateway then waits for the peer or a new network event. Announcements use at most four concurrent dials and open no terminal or application stream.

## Shared connection and stream types

Listing forwarding rules and managed terminals uses the existing type 7 and type 9 requests on both attempts. An interrupted read can retry once on a fresh stream to the same identity. The receiver handles each list independently. Forwarding changes are dispatched once. If the reply is lost, refresh the list to check what the remote gateway applied. A connection health check uses the type 1 `DEVICE_INFO` request supported by desktop and Android.

The peer with the lexicographically smaller public key serializes connection selection. On the first bidirectional control stream it sends a presence byte, a 16-byte identifier if there is an existing connection, and a fresh 16-byte candidate identifier. The other peer replies `1` if both still hold the same connection, or installs the candidate and replies `0`. Simultaneous dials converge. After the acknowledgement, both endpoints send their current platform and capabilities on the selected admission stream and push a replacement snapshot whenever they change. Android snapshots also carry the current device name. The desktop GUI uses the advertised name for the Android device and its forwarding rules. The gateway retains the last reported name for offline display. Each snapshot is UTF-8 JSON with a big-endian `u16` length and a 4096-byte limit. Reconnection exchanges fresh snapshots. Older peers finish the admission stream after the acknowledgement and continue using the same application streams. Each subsequent bidirectional stream opens with a type byte.

| Byte | Operation |
| --- | --- |
| 1 | Explicit TCP or UDP target, or device information |
| 2 | Reserved (retired interactive PTY) |
| 3 | Execute a program or shell command in a PTY |
| 4 | Request a TCP or UDP listener on the peer |
| 5 | Connection accepted by a reverse TCP listener or an active shell forwarding endpoint |
| 6 | File transfer |
| 7 | List or manage this pairing’s forwarding rules |
| 8 | Execute a program or shell command with binary pipes |
| 9 | Create, attach to, list or end gateway-managed terminal sessions |
| 10 | UDP association accepted by a reverse listener |
| 241 | Directory-authenticated TURN candidate negotiation and lease |
| 242 | Delegated auxiliary preparation hint from a single-interface peer |

### Relay measurements

Peers advertising `capabilities.relay_rtts` can include a top-level `relay_rtts` object in subsequent admission snapshots. A fingerprint is the first 32 lowercase hexadecimal digits of BLAKE3 over the UTF-8 input. A native relay key is the fingerprint of its canonical URL, with the trailing DNS root dot normalized. A TURN key concatenates the normalized hostname fingerprint and the canonical carrier URL fingerprint. The URL includes the carrier and port. Each value is an array containing RTT and remaining validity in milliseconds. The maximum lifetime is 600,000 ms. A report replaces the previous report for this admission and an empty object withdraws all samples. Senders include up to 32 of their fastest fresh entries. The receiver matches fingerprints only against locally known nodes. The first snapshot and messages to peers without this capability omit the report.

### TURN candidates

A gateway advertises `turn_paths` and `turn_local` on the admitted connection. The smaller endpoint ID opens a type 241 bidirectional stream when both peers support local credentials. An older peer advertising `turn_issuer` initiates for compatibility. Messages are length-prefixed JSON with a big-endian `u16` length of up to 4096 bytes. The first message retains empty `username` and `credential` fields. Each updated endpoint obtains its own expiring login from the directory and exchanges its allocated address with its peer. Each candidate has a random 16-byte `nonce` and a relayed IPv4 socket `address`. Each device applies its own automatic or pinned endpoint selection. For each TURN host, the gateway estimates a new allocation using its local carrier RTT and the best fresh peer carrier RTT for that host. It tries the fastest estimates first, followed by locally ranked fallbacks. The optional IPC field `turn.probes` maps canonical TURN URLs to `checked_at_ms` and `rtt_ms`. An entry without a check time is awaiting its first probe. A completed check without an RTT received no usable response. Once QUIC validates the TURN path, path selection ranks it directly on its windowed minimum QUIC RTT alongside direct and native relay paths.

The peers prove bidirectional UDP reachability to the advertised address. A challenge starts with the six ASCII bytes `PTURN1`, a zero byte, and 16 random bytes. The response replaces the zero with one. Each peer then sends a ready byte of 1 on the control stream. The QUIC client probes the additional path and iroh selects among validated paths. The custom transport ID is `0x706178726954`. Its 22-byte address contains the nonce, IPv4 octets and big-endian port. The gateway keeps the route private to the live session. Pairing tickets, address updates and saved peer information carry no TURN allocation or login.

The control stream stays open for the allocation lifetime. Closing it, losing the primary admission or failing the TURN liveness check retires the path. QUIC can reopen a lost path using the existing allocation and nonce. If validation keeps failing, the gateways retire that allocation. The initiating peer can negotiate fresh credentials. Older peers continue using IP and native relays.

### Auxiliary data connection

A live primary admission advertises `bulk_paths` in the device information exchange when `network.allow_multi_interface` is enabled. When the setting is off, gateways do not attach primary stream meters, do not run the background load monitor, and do not register the `paxri/bulk/1` ALPN. Auxiliary initiation requires a known primary or default physical interface and an identified secondary interface, even when `network.allow_proxy_bypass` is enabled. Bypass permission alone is not evidence of another physical route. A single-interface responder keeps its system route while the initiator uses its secondary interface. Android may wake cellular alongside one known Wi-Fi interface, then re-evaluates both physical interfaces before setup. An unknown primary physical interface prevents that local request, but does not prevent delegating setup to the remote peer.

When the passive load and link-bottleneck monitor triggers and both peers support `bulk_paths`, a single-interface peer sends a type 242 length-prefixed JSON delegation request on the primary connection. An initiator must have an identified secondary physical interface; two single-interface devices cannot create an auxiliary connection merely because their interface has multiple IP addresses. A multihomed responder (or an Android peer that can bring up cellular alongside Wi-Fi) prepares its secondary interface on demand and initiates `paxri/bulk/1` as the QUIC client. Single-interface peers decline delegation in one round trip and retry after the classified cooldown; a newly available eligible interface can clear that cooldown earlier. Each primary admission runs at most one delegated request, auxiliary setup or active link under a unified state machine. A delegation reserves that slot until the peer takes it over, the primary closes or the bounded setup deadline expires; repeated monitor triggers cannot send parallel requests. Attempt IDs own cancellation and failure backoff, so a rejected duplicate or an old task finishing cannot alter a newer attempt. On simultaneous outgoing attempts, the lexicographically smaller endpoint ID keeps its outgoing attempt and the larger endpoint ID cancels its local preparation without incurring a failure cooldown while preserving any active Android cellular lease across the handoff.

On `paxri/bulk/1`, the first bidirectional stream exchanges length-prefixed JSON control frames (up to 4096 bytes) bound to the 16-byte primary admission token. After pairing, token, capability and arbitration checks pass, the responder prepares its secondary interface on demand and reports its available interfaces, TURN support and relay URLs. The initiator negotiates candidates in order: cross-interface direct UDP, cross-interface auxiliary TURN (reusing custom transport `0x706178726954` with a per-interface allocation), and cross-interface auxiliary iroh relay (custom transport `0x706178726952`, using an ephemeral Ed25519 identity and a `PRLY1` challenge so the gateway's primary relay registration is never displaced). The initiator uses an identified secondary physical interface. Multiple addresses or address families on its primary interface do not qualify. A responder with one interface may retain its system route while the initiator uses its secondary interface. Both ends validate the selected path and its association with the negotiated carrier. TURN records its actual local interface separately from an explicitly selected secondary interface, so a single-interface responder is not mistaken for a converged route. An explicitly bound TURN or relay dial captures its interface once and keeps the original network watch for cancellation. An unavailable binding fails the attempt instead of falling back to the system route. Auxiliary relays honor native relay disable settings; offered relay URLs must also be known through local relay configuration or the authenticated peer's endpoint address.

Before negotiating candidates, both ends pin the auxiliary control connection to its initial path so it stays outside the primary connection's path selection. A candidate may fall back only before sending its offer or after receiving a complete rejection. A timeout, incomplete frame, unexpected reply or failure after carrier activation ends the entire auxiliary attempt; the same control stream is never reused after an uncertain exchange. Local carrier preparation and peer replies have separate bounded stage budgets within the overall setup deadline. Retries rotate the chosen secondary interface.

After path validation, the peers exchange a commit decision and acknowledgement. The same bidirectional control stream then stays open for passive load reports. Each peer writes one byte every 500 ms. Each set bit reports pressure observed locally on that connection and direction:

| Bit | Locally observed pressure |
| --- | --- |
| 0 | Primary TX |
| 1 | Primary RX |
| 2 | Auxiliary TX |
| 3 | Auxiliary RX |

A report remains fresh for two seconds after receipt. Remote TX maps to local RX, and remote RX maps to local TX. Peers report only their own observations, never pressure inherited from a peer report, so reports cannot sustain each other after the load ends. Sender TX evidence lets the receiving gateway recognize a pressured download even when local RTT inflation is small. The protocol carries control frames, reachability challenges and these pressure reports, with no throughput sample payloads, direction scores or bandwidth ranking. It remains `paxri/bulk/1` during development; both peers must run the current handshake and report format.

Each new auxiliary application stream starts with its ordinary `StreamKind` byte and receives byte `1` before the application protocol begins. Only non-high-priority data streams (types `1`, `5`, `6`, `8`, and `10`) are accepted; high-priority control and terminal streams stay on the primary connection. Known upload or download streams require pressure in the matching primary direction. Unknown or bidirectional streams require pressure in either primary direction and no auxiliary pressure in either direction. The first actual data stream on an idle auxiliary can enter without a bandwidth estimate or an initial peer report, provided primary pressure is known. While auxiliary streams are active, further admission is limited to one new stream per observed 500 ms window, requires both local observations and peer reports no older than two seconds, and requires no pressure in the relevant auxiliary direction after mapping peer TX/RX. Unknown or bidirectional streams require both auxiliary directions to be unpressured. Observations use actual application byte counters and QUIC congestion telemetry.

The gateway stops admitting streams when primary pressure subsides or the auxiliary route converges onto the primary. EOF on the load-report stream, a two-second report receive gap or a failed report write stops both report directions and starts draining. A timed-out report stream cannot resume admission with buffered historical flags. Existing streams stay on their original connection and can finish while the link drains. An idle auxiliary retires after 30 seconds. There is no measurement-expiry retirement; losing the primary admission or revoking the pairing closes its auxiliary link.

### Local connection diagnostics

The local IPC status field `network_log` advertises `watch_network_log`. After the success reply, the gateway sends length-prefixed JSON arrays with the same framing as management replies. The first array replays the bounded in-memory journal and can be empty. Later arrays carry newer events in sequence order. Each event includes its sequence number, UTC timestamp in milliseconds, level, kind, message and an optional connection key (peer endpoint ID, local QUIC connection ID and opening time). Directory records are local to the gateway. Sequence numbers restart with the gateway. Closing the stream ends the subscription.

## Port forwarding

On a type 1 stream the initiator sends a big-endian `u32` byte length and 1–4096 bytes of UTF-8 JSON. For example, `{"type":"OPEN_TCP","target":"127.0.0.1:3000"}` connects to port 3000 on the receiving gateway’s loopback interface (falling back to `[::1]:3000` if `127.0.0.1:3000` refuses the connection). The receiver checks pairing, validates the target and connects using its operating-system account. It responds with `{"type":"OK"}` or an error code such as `DENIED`, `TARGET_REFUSED`, `TARGET_TIMEOUT`, `TARGET_UNREACHABLE`, or `INVALID_REQUEST`. After `OK`, the stream carries raw TCP bytes. EOF finishes only that sending direction.

For UDP, type 1 uses `{"type":"OPEN_UDP","target":"127.0.0.1:53"}`. An `OK` reply confirms the UDP socket is ready. Each direction then sends a big-endian `u16` payload length and exactly one datagram. A zero length delivers an empty datagram. Stream EOF ends the association. Each source address and port has its own association. Idle associations expire after 60 seconds. A full per-source queue or exhausted stream quota drops incoming datagrams. UDP peers advertise `capabilities.udp_forwarding` before the initiator opens a UDP target or requests a UDP listener.

Type 7 uses length-prefixed JSON (up to 1 MiB). A request contains an `op` of `list`, `create`, `edit`, `set_enabled`, or `remove`. The receiver derives the caller from the authenticated session and only returns or changes its own rules for that identity. Create supplies an optional `name` display label, listen address, target and direction from the caller’s perspective, and the gateway assigns a unique rule `id`. The optional `protocol` field selects `tcp`, `udp` or `both`. Omitting it creates a TCP rule or preserves the existing protocol on edit. Remote creation is bounded by both `gateway.limits.max_forwards_per_peer` (per authenticated identity) and `gateway.limits.max_forwards` (global). Edit, `set_enabled`, and `remove` address the rule by `id`, and edit may update or clear its optional `name` without restarting an unchanged listener. The reply contains the receiver’s rules for the caller or an error. Gateways advertise `capabilities.forward_rules: true`. Gateways that accept new rules from a peer also advertise `capabilities.create_forward_rules: true`. Android stores its rules on the selected gateway and supports listening or forwarding to a TCP or UDP target while its app is running. It advertises `forward_rules: false` because it does not store a rule directory. With older gateways it can still list, edit, pause, resume and remove their existing rules. Clients skip peers that explicitly advertise `false`. For peers that omit this capability, clients skip Android and web endpoints and continue querying other connected peers.

A combined rule has `"protocol":"both"` and one rule ID. Updated rule owners advertise `capabilities.dual_forwarding`. A local listener uses the existing TCP and UDP target requests, so its target peer only needs UDP forwarding support. A reverse listener uses one type 4 request with `"protocol":"both"` and requires the listening peer to advertise dual forwarding. The receiver reserves two listener slots and binds both sockets to the same address and port before replying. A bind failure releases both reservations. Port zero selects one common ephemeral port. Forwarding streams use their existing per-protocol types and share the listener ID. Local IPC clients send `dual_forwarding: true` in the request envelope to receive combined rules. Older clients and peers can still list their single-protocol rules.

A type 4 request carries length-prefixed JSON with a `listen` address and a random 16-byte `id`. After checking the authenticated pairing, the host replies with `bound` or `error` and keeps the control stream open. TCP requests omit `protocol` and each accepted connection starts a type 5 stream with the raw 16-byte ID. A UDP request includes `"protocol":"udp"`. Each new UDP source opens a type 10 stream with the listener ID, followed by the same length-prefixed datagrams as type 1. The initiator checks the peer and active ID before connecting its local target. Closing the control stream releases the port. Unpairing also releases the listener. Existing TCP streams can finish. UDP associations end with the listener. Persisted rules retry after a disconnect.

## Native PTY

For type 3 the initiator sends rows and columns as two big-endian `u16` values, each between 1 and 1024. Type 3 also carries a big-endian `u16` length and 1–32768 bytes of UTF-8 JSON. `{"kind":"program","program":"vim","args":["notes.txt"]}` preserves argument boundaries. `{"kind":"shell","script":"uptime"}` invokes the gateway account’s shell.

The host checks pairing, account privileges, and the configured session quota (default 16, set by `gateway.limits.max_terminal_sessions`). Its one-byte status is ready (0), denied (1), unavailable (2), busy (3), or privileged account (4). After ready, frames use a type byte and big-endian fields:

| Type | Direction | Payload |
| --- | --- | --- |
| 1 | Either | `u16` byte count (1–32768) and raw PTY data |
| 2 | Client to host | `u16` rows and `u16` columns |
| 3 | Host to client | `u32` child exit code after the final output |

UTF-8 characters and escape sequences may span frames. The CLI uses the host terminal. The GUI emulator handles cursor position, alternate screen, SGR colors, application mouse reporting, bracketed paste, focus events, terminal queries, and palette or cursor changes. OSC 0/2 can update a tab title until the user renames it. Type 3 releases its PTY when the stream closes.

## Gateway-managed terminals

A host advertises `managed_terminals` when it can host persistent shells. Type 9 starts with a big-endian u16 length and a JSON request (up to 4 KiB). The request is `"List"`, `{"Create":[key,size]}`, `{"Attach":[key,size]}`, or `{"End":key}`. A key includes a display number and a random 64-bit nonce. The host scopes each lookup to the authenticated initiating endpoint. The response uses the same framing and contains `{"Ok":[keys...]}` or `{"Err":"reason"}`. Only List returns keys.

A resident gateway accepts one management request per local connection. Unix clients identify the transport from the type of the selected IPC path. A socket accepts ordinary connections. A FIFO directory contains a group-writable rendezvous FIFO named `paxri-connect-v1`. The client submits 32 lowercase hex digits from a random 128-bit value and a newline in one write. The gateway creates `<value>.in` for requests and `<value>.out` for replies. The client opens both FIFOs and writes byte `0x01`. The gateway removes both names and replies with `0x01` before exchanging the usual management frames. Group operators can traverse the directory and submit tickets. Only its owner can enumerate tickets or read the rendezvous FIFO. Disconnecting closes that client's stream. The optional status fields `ipc_transport` and `configured_ipc_transport` report the active transport and the saved resident preference, respectively.

For `--fifo PATH` on Unix, the launcher creates a mode-0700 directory with two mode-0600 FIFOs. It opens `from-gateway` for reading and `to-gateway` for writing before starting the child. On Windows the launcher accepts a single connection on a randomly named, access-controlled local pipe. In both cases the gateway writes `PAXFIFO1`, then a framed startup acknowledgement. The launcher removes the FIFO names after the greeting. Each Yamux stream on this connection carries one request. Presence subscriptions, management requests and terminal or file streams can run concurrently on those pipes. Both transports use the same versioned management messages and binary stream formats. The `pairing_invitation` request waits for a reachable address when issuing a new code. The `join_pairing_and_wait` request returns the saved alias after approval. Closing the parent pipes withdraws a pending join and releases the gateway. Socket clients can use `watch_desktop` for compatibility. Clients send `temporary_startup: true` to receive the temporary startup value.

The local `connect` request can include a boolean `delivery_ack`. The gateway echoes the selected value in the opening success payload, for example `{"delivery_ack":true}`. With `true`, the client reads a final management reply after both binary FIN frames. Success means the peer transport acknowledged the outgoing bytes. A one-shot CLI waits for this reply before releasing its gateway. With `false`, both FIN frames complete the exchange. These options work on all IPC channels.

Clients that omit `delivery_ack` receive the original `null` success payload and the original trailer behavior for their endpoint. Older gateways also return `null`. Updated clients expect a trailer from those gateways only on their private connection and fail before sending data if a required confirmation is unavailable.

The local IPC gateway preserves a peer’s definitive terminal rejection in the optional `terminal_rejected` reply field. A desktop viewer ends a rejected attachment and retries transient stream failures. It also recognizes the missing-session reply from older local gateways.

After Create or Attach succeeds, a big-endian u32 byte count precedes up to 256 KiB of previous output. Create starts with zero history. An attaching emulator displays history and discards any terminal replies generated by replay. Normal data, resize and exit frames follow. An attached initiator can send an exit frame with code zero to explicitly end its shell. A new attachment takes over input and output. The PTY keeps running after the attachment closes, and detached sessions share the host’s 16-session quota. Process exit, an End request from the initiating device, or five continuous minutes without an authenticated connection to that device releases the session. Reconnecting cancels the deadline. Revoking the pairing or stopping the hosting gateway also releases the session.

### Terminal forwarding

Unix shell hosts advertise `capabilities.terminal_forwarding`. A missing or false value leaves the ordinary type 9 operations available. An initiating CLI explicitly requests each service. Its gateway checks the capability before sending `{"CreateForwarded":[key,size,forwards]}` or `{"AttachForwarded":[key,size,forwards]}`. Responses, history and PTY frames use the same format as Create and Attach.

Before restoring a terminal with forwarding enabled in its settings, the desktop queries `{"Forwarding":key}` on type 9 when the host advertises `capabilities.terminal_forwarding_info`. The host returns the original `agent` and `x11` booleans for a shell owned by that peer. The desktop requests only the features enabled both in settings and at shell creation. A host without this query supports ordinary reattachment.

The `agent` value in `forwards` is a random 16-byte route ID. The `x11` value contains a separate `route` ID, a substitute 16-byte MIT-MAGIC-COOKIE-1 `cookie`, and a `screen` number. Omitted optional services are disabled. Each accepted socket opens a type 5 stream on the attachment's authenticated connection with its service's ID. The initiating gateway checks the peer and the live route. X11 connections must also present the substitute cookie before the gateway connects to the user's display. The initiating desktop obtains a restricted cookie with X SECURITY. The real cookie and the agent socket path stay on that device. A Windows initiating gateway accepts loopback TCP displays and local agent named pipes. The default Windows agent pipe is `\\.\pipe\openssh-ssh-agent`. The advertised terminal forwarding capability describes the peer’s ability to host the Unix shell endpoints.

The shell host reserves a loopback X11 display and an owner-only directory for the session's Xauthority file or Unix agent socket. The shell inherits `DISPLAY`, `XAUTHORITY` and/or `SSH_AUTH_SOCK` for the services requested at creation. Reattachment can authorize a subset of those services and rotates the X11 cookie. A detached shell retains its endpoints and rejects new connections. Each attachment releases its routes and active forwarded streams on disconnect or replacement. Ending the shell removes its endpoints. Agent connections support identity listing, signing and the OpenSSH session-bind extension. The gateway rejects agent management requests.

## Piped commands

Type 8 takes the same length-prefixed invocation as type 3 and omits the terminal size. Admission checks, the shared session quota and the one-byte launch reply match those of a native terminal. An unsupported stream type fails the request before execution.

After ready, the client sends a big-endian `u16` length followed by up to 32768 bytes of stdin. A zero length closes the child's stdin. The client keeps the transport open to receive results. The host prefixes each output chunk with 1 for stdout or 2 for stderr, then a big-endian `u16` length (1–32768) and the original bytes. After both pipes drain, the host sends 3 and the big-endian `u32` exit code. A Unix signal exit uses 128 plus the signal number.

## File transfer

Type 6 streams require a paired identity and run as the gateway account. A big-endian `u32` precedes each frame. Its high bit selects binary data or JSON control, and the low 31 bits give a length of 1–65536. A `get` or `put` request carries a path and the `recursive`, `preserve`, and `no_clobber` flags. `put` can require an existing directory. The recipient replies with `ready` or `error`.

Senders bracket directory entries with `directory` and `end_directory`. A `file` header declares name and size, followed by data frames and `end_file`. A receiver checks the size, stages the file alongside its destination, commits it atomically, and acknowledges with `done`. No-clobber mode can reply `skipped` if a file exists or another writer creates it first. A final `done` confirms the root entry. Preserved metadata includes timestamps and ordinary Unix permissions where supported. Received child names are validated, links and special files are rejected, and recursive depth is limited to 128.

## Diagnostic echo

`paxri/probe/1` uses its own authenticated bidirectional stream. The caller sends a big-endian `u16` count, then successive `u16` sequence numbers starting at 1. The listener checks the configured peer and echoes each sequence. The probe exercises path selection and measures application-level RTT. [Network experiments](connectivity.md)
