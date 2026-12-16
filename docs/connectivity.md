# NAT traversal and connectivity

paxri authenticates a device by its public key. An endpoint ticket provides its identity, relay hints, and IP candidates. When the default public infrastructure is enabled, the gateway can also look up the peer’s current address. A relay gives the two endpoints an initial path. iroh checks direct IPv4 and IPv6 UDP paths while the same encrypted connection carries traffic.

When a one-shot gateway needs a new pairing code, it waits up to 20 seconds for its first address candidate. With relays enabled, it gives the home relay up to 8 seconds to connect before using a direct address. Both waits share the 20-second limit. If the four-second latency checks time out, the gateway tries authenticated connections to eligible relays in parallel. Automatic selection includes the built-in relays and relays received from a node directory. A new invitation includes a relay only after the device has authenticated on that connection. With relays disabled, the first direct address is enough. The code’s 60-second lifetime starts when the gateway issues it. A valid saved invitation keeps its original expiry.

## How a peer path is chosen

The gateway sends the first handshake over known IP and relay candidates concurrently. It tries direct addresses first and orders relay attempts by their available local RTT. Address lookup and relay measurements run outside the handshake's critical path. The first working route can carry application traffic immediately.

After admission, capable peers exchange fresh single-leg RTT measurements to shared native relays and TURN hosts. The gateway sums both legs to decide which unopened native relays to probe and which TURN hosts to allocate first. Once QUIC validates a path, ranking uses only each open path's actual 15-second windowed minimum QUIC RTT, with BBRv3 congestion control and bounded outbound relay and TURN queues.

Relays carry a direct-path bias of `max(5 ms, 10%)`, and replacing any healthy path requires an additional `max(5 ms, 10%)` margin. Direct UDP wins ties against a relay at any latency, while a relay must beat direct by both margins (for example, 30 ms or less against a 40 ms direct path, or about 163 ms against 200 ms) so borderline paths stay in a stable deadband instead of oscillating. System UDP and UDP bound to a physical interface follow the same rule.

A switch away from a healthy path requires the same candidate to win three consecutive comparisons, at least a second apart, with fresh observations on both paths. A different winner or a lost advantage restarts confirmation. When a new path opens, the gateway wakes immediately, sends paired PINGs to all open paths so idle paths do not carry a delayed-ACK penalty, waits briefly for ACKs and re-evaluates selection. While confirmation is in progress, it rechecks every 1.2 seconds. Comparing windowed minimum RTTs while BBRv3 periodically drains queues keeps transient queueing on an active path from favoring every idle standby in turn, while still letting a sustained route regression trigger a switch once the window expires. Once QUIC reports the current path lost, the gateway selects a surviving path immediately. A local TURN carrier error also withdraws the exact path immediately on either endpoint. A recovered TURN path competes normally.

While a relay carries traffic, the gateway probes an open direct backup every two seconds so it can return to direct as conditions improve. Peers can validate a shared native relay even when it is neither gateway's home, and the QUIC client retires surplus unselected non-home relay and bypass direct paths while keeping the selected path, local home relay and best standby open so multipath slots remain available for TURN and relay validation. New file transfers use passive, direction-specific admission when a validated auxiliary connection is available.

## TURN candidates

Desktop and Android enable **Settings → Network → Allow TURN relay** by default. When the primary uses a relay, each gateway can request a short-lived login from a configured directory that advertises its selected TURN server. While direct is primary, a fresh two-leg estimate can also trigger TURN setup if it qualifies against direct, improves the best measured relay backup, or supplies the first measured relay backup. The gateway checks new shared native relays against the same targets. Each TURN carrier publishes its first successful RTT immediately and is checked again after ten seconds. A rise of at least 50 ms that also doubles the previous RTT gets the same early check. Stable carriers are checked every five minutes. A carrier that fails retries after one minute even when another carrier is reachable. The peers exchange allocated addresses over their authenticated connection. Either gateway can turn off TURN and restart. `--no-relay` also disables TURN.

The TURN transport accepts batches of up to eight UDP datagrams on desktop and Android. A direct path can use batched sends while TURN is enabled if the socket and the other registered transports support them. On a TURN path, the gateway queues each datagram separately.

Each peer tests the allocated address before adding the path to QUIC. A distributed service can assign different relay IPs to the two peers, and the validated QUIC path RTT includes any forwarding between those allocations. A large file can use a different path when its throughput test qualifies. Existing terminal, pipe and forwarding streams can continue on the same QUIC connection when its path changes. If TURN setup fails, traffic continues on the original path. Disconnecting releases its allocations, and a long-running relayed session can request fresh credentials.

If QUIC loses a TURN path while its allocation is still active, the gateway tries the same address again. It allows 2, 5 and 10 seconds for successive validations before releasing the allocation and negotiating a replacement, subject to the existing offer rate limit. When the OS reports a network or hostname change while the TURN carrier's bound local IP is still present, QUIC probes the active TURN path in place instead of abandoning it back to the native relay. While a TURN path stays open as a backup, the gateway's periodic path checks probe all open paths and re-evaluate selection with the same hysteresis and confirmation rules. Once the peers have negotiated an allocation, the QUIC client validates the path even while direct stays selected.

Use `paxri status PEER` to see the selected path. A TURN-capable peer can show **Direct** or **Relay** while that path is preferred. When a TURN path closes, the gateway logs the QUIC reason, RTT and packet loss. Validation warnings include the QUIC role, probe attempts and the last transport result. The client reports QUIC open errors. The server reports when it is waiting for the peer to open the path. Both ends release path IDs after an unsuccessful validation, including when the first packet never reached the peer. Allocation challenge timeouts include sent and received counts. Set `RUST_LOG=paxri_native::gateway::turn=debug` on the gateway for carrier addresses and individual attempts. Android writes validation warnings to logcat under `paxri`.

## Observe the actual path

A connection health check and control traffic run at higher QUIC stream priority than interactive terminals, which in turn take precedence over forwarded TCP/UDP traffic and bulk file transfers. Android logs shared-connection path changes under `paxri`, with the peer, connection ID, route and RTT.

A silent disconnect can leave a device listed as online until the gateway detects the loss. Unpairing revokes local access immediately in this state. Its background delivery window is two minutes. [Pairing and addressing](native-protocol.md#pairing-and-addressing)

A paired device can still appear online and answer probes with both permissions disabled. If a terminal or port request reports `DENIED`, check [**Settings → Permissions**](usage.md#device-permissions) on the receiving device. The same rules apply on direct and relayed paths.

The remote terminal and forwarding lists allow one retry on the peer’s current live connection. Both attempts share eight seconds, including any wait for a query slot. A failed refresh can finish while the device still appears online.

Select a peer in **Devices**. The **Connection** card shows its status and a **View device logs** link, even when offline. Each active connection shows its route and live charts. Expand **Route details** to inspect addresses, standby routes and recent route selections. Use **View connection logs** for events specific to that connection when available.

**Direct UDP** shows the peer address. **iroh Relay** shows the relay host. **TURN** shows this gateway’s server host, port and transport. Copy any reported address or URL directly from the connection card. **Remote TURN allocation** is the address that the TURN service assigned to the other device. Each gateway can reach that service over a different transport. **Selecting path** means path selection is in progress. **Peer RTT** is the end-to-end QUIC estimate. The CLI command `paxri status PEER` reports a TURN path by its remote allocation address. `--json` includes per-connection details and counts of active streams. Gateways announce themselves silently to paired peers at startup, on network changes, and when returning to the Android app, keeping shared connections available between sessions. When a previously live connection drops, the gateway retries briefly with short backoff (`2s`, `5s`, `15s`) and then stops background polling, waiting passively for the peer to reconnect when it comes back online or for an explicit reconnect or stream request. The desktop receives connection changes from its local gateway. Disconnected terminals keep their last output until you close them. Use `paxri status PEER --check` to explicitly contact a peer for diagnostics.

### Multiple network interfaces

When **Settings → Network → Allow multiple network interfaces** (`network.allow_multi_interface`) is enabled on both devices and the primary path has sustained application load, a device can show a second **Auxiliary data connection** alongside the **Shared connection**. The setting defaults to off; while disabled, gateways attach no auxiliary traffic meters, run no auxiliary monitor, bind no extra interfaces, and never wake cellular data on Android. An initiator needs an identified secondary physical interface. A single-interface peer delegates setup to a multihomed peer, including an Android device that can request cellular alongside Wi-Fi. Two addresses or address families on one interface do not qualify. Auxiliary initiation always requires a known primary or default physical interface and an identified secondary interface, including when **Allow proxy and VPN bypass** is enabled. A single-interface responder retains its system route. A topology summary is exchanged on the existing authenticated admission stream whenever possible secondary availability or the physical binding epoch changes. If both devices report no possible secondary network, the passive auxiliary monitor sleeps rather than repeatedly delegating setup. Adding a physical interface wakes it without reconnecting the primary. Auxiliary scheduling waits for the peer’s topology report. Android may request cellular alongside one known Wi-Fi interface and re-evaluates the interfaces once cellular becomes available; it skips the request when the primary physical interface cannot be identified.

The monitor reads real application bytes and QUIC congestion telemetry over consecutive 500 ms windows. Sustained throughput, a high share of data traffic and directional pressure trigger setup; slow local I/O or remote flow-control backpressure do not by themselves prove a busy network link. Each attempt selects one secondary physical interface and tries direct UDP, TURN and iroh relay carriers on that binding before committing a distinct validated path. Node probes keep separate results for each interface and full server URL, including the port and UDP/TCP/TLS carrier. New attempts prefer reachable nodes on the selected interface, keep unmeasured and recently failed nodes as fallbacks, and do not borrow the primary route's latency ranking.

A recently failed direct candidate is skipped for 60 seconds only on the same binding, peer and exact path address. Candidates with the same reachability rank rotate independently on each interface, so repeated attempts still reach later addresses after failure records expire. Each attempt retains its three-candidate limit. When both reachable and unmeasured candidates exist, alternating attempts put one unmeasured candidate first; other attempts keep reachable paths first while reserving space for an unmeasured candidate within the budget. Both groups rotate once per pair of attempts, so even slow control replies that leave time for only the first candidate cannot indefinitely hide reachable or unmeasured alternatives. A successful direct validation remains a reachability observation even if the peer declines auxiliary negotiation; only a path-validation failure records that address as unreachable.

Successful node observations expire after ten minutes; failed observations expire after one minute. Address or DNS changes replace the binding and discard its observations, while a default-role change alone retains them. Desktop gateways reuse the existing relay and TURN probe rounds for identified secondary interfaces even when primary bypass is disabled; in that mode system routing remains the only primary choice. Android multi-interface-only setup learns from actual on-demand attempts rather than waking cellular for probes. Setup exchanges control frames and reachability challenges without transferring bandwidth-test payloads. A slower independent secondary interface can remain useful; the gateway does not classify or rank its bandwidth before the first application stream.

High-priority probes, terminals, PTY commands and forwarding control always stay on the primary. New file transfers with a known direction use the auxiliary only while that primary direction is pressured and the auxiliary direction is unpressured. TCP/UDP forwarding and `exec --pipe` can carry data in both directions: either primary direction must be pressured and both auxiliary directions must be unpressured. The first actual data stream on an idle auxiliary can enter without waiting for a peer report if primary pressure is already known. While auxiliary streams are active, further admission uses fresh local observations and peer reports, at most one additional stream per 500 ms observation; both sides' feedback must be no older than two seconds. Auxiliary admission does not reuse the primary monitor's approximately 2 Mbps startup floor: a slower busy carrier, a pending application write or peer flow-control blocking also prevents additional streams. Idle zero-traffic observations can clear that pressure. When primary pressure subsides, new streams return to the primary. Existing streams keep their original connection.

The peers keep the auxiliary control stream open after setup and exchange one pressure byte every 500 ms. Each report contains only that peer's locally observed primary and auxiliary TX/RX state, without echoing received reports. The receiver maps the sender's TX pressure to its own RX direction, and vice versa. A download can therefore use direct sender congestion evidence even when local RTT barely rises. These small control reports carry no bandwidth-test data. If the report stream closes, no report arrives for two seconds, or a report write fails, both report directions stop. The auxiliary stops admitting new streams and lets its existing streams finish.

Preparation uses bounded per-stage timeouts with a 16-second cap (20 seconds on Android). Waiting for delegated setup occupies the same state slot, preventing repeated requests while the peer prepares its interface. A timed-out or incomplete control reply ends that attempt; the next attempt uses a fresh connection and rotates eligible secondary interfaces. Failed attempts use classified backoff: simultaneous-dial losers do not incur a failure cooldown, transient failures use short exponential backoff, and missing interfaces or candidates use longer backoff that can clear after a topology change. A normally retired link can try again after 15 seconds. An idle auxiliary retires after about 30 seconds. If the shared connection moves to the secondary interface used for a direct auxiliary path, the routes converge even when they reach different peer addresses. Convergence stops new admission and drains existing streams; no bandwidth-score expiration interrupts a live transfer.

A default-network metadata change preserves an otherwise valid bound interface. If a required interface disappears during TURN or relay setup, the attempt fails instead of silently dialing the default route. Android releases its on-demand cellular request when the auxiliary retires, fails or becomes unavailable. A primary disconnect or unpair closes the auxiliary as well. Disabling native relays with `--no-relay` or an explicit empty relay list also disables auxiliary relay connections. Relay offers are checked against locally known relay nodes and the peer's known endpoint addresses. State transitions appear in **View connection logs** and under the `paxri_native::gateway::bulk` log target.

### Reading connection details

Each connection card in device details lists its active streams, addresses, validated standby routes ordered by **Peer RTT**, recent route selections and **View connection logs**. Missing measurements appear as a dash. Device details refresh **Upload**, **Download**, and **Peer RTT** about once per second while the device is online. Each chart scrolls through the last minute of readings. The first reading appears as a dot halfway up the chart. As readings arrive, the chart connects them with a line and leaves a gap when they are more than five seconds apart. When a point scrolls past the left edge, the visible part of its line continues scrolling until the next point reaches the edge. Rates use the change in the local gateway’s QUIC byte counters over the actual time between samples, including control traffic and retransmissions. Hover over either rate to see the total sent or received on the current connection.

`paxri status PEER` reads a single snapshot from the local gateway. **SENT (B)** and **RECEIVED (B)** are cumulative byte counts for the current connection. In `--json`, use `connections[].traffic.sent_bytes`, `traffic.received_bytes` and `rtt_ms` on the same connection. To calculate a rate, divide the change in a counter by the elapsed seconds between your own queries. Start a new baseline when `traffic.connected_at_ms` changes. A gateway that does not report counters omits `traffic`; the table displays `-`.

To measure application echo time between two nodes, use `paxri probe listen` and `paxri probe connect`. The CLI starts the adjacent `paxri-gateway` in the foreground with the supplied key, configuration and peer. The resident gateway can stay stopped. Pass `--relay-only` when measuring relay performance. Use `--no-relay` to test an IP-only route with a known peer ticket. Set `RUST_LOG=iroh::net_report=debug,iroh::socket::remote_map=debug` for detailed native diagnostics.

X11 and SSH agent forwarding use a stream per socket on the terminal's existing peer connection, including when the path uses a relay. The remote X11 proxy listens on loopback. On Android the embedded gateway accepts X11 connections directly from the built-in shell or Termux. No separate forwarding rule is needed. The **X11 forwarding** terminal setting and `paxri shell -X` use the same route. The **SSH agent forwarding** setting and `paxri shell -A` use the same agent route. A Windows initiating gateway reaches its X server over loopback and its SSH agent through a local named pipe. X11 uses the same block format on direct and relayed paths. [Using a paired device](usage.md#x11-and-ssh-agent-forwarding)

UDP port forwarding works on direct and relayed peer connections. Each sender has its own reliable QUIC stream. Loss on the peer path can delay subsequent datagrams from that sender while QUIC retransmits. A **TCP + UDP** rule binds one TCP socket and one UDP socket on the same address and port. Each TCP connection and UDP sender still gets its own stream. Separate TCP and UDP rules can also share a port number when they use different targets.

Desktop and Android gateways run two async worker threads. This fixed count takes precedence over `TOKIO_WORKER_THREADS`. Each TCP port forward uses an 8 KiB copy buffer in each direction, for both local and remote listeners.

## Public relay and UDP discovery

Open **Settings → Network → Relay nodes** to choose native relays. **TURN servers** accepts `turn:` (UDP or TCP) and `turns:` (TLS) addresses. Focus a field to open the list. Type a name, hostname or URL to filter it. Click a row to toggle it, or use the arrow keys and Enter. Press Enter after typing or pasting a complete URL, or tap **Done** on the Android keyboard. The **Add** row also accepts a new URL. Submitting a URL already in the selection keeps it selected. Changes immediately pin that group. Escape or a click outside closes the list. A saved empty list disables that kind of server. **Reset** returns that group to automatic selection. Directory changes apply immediately. When a transport change needs a restart, the Network page shows a reminder. Open **Settings → Gateway** and choose **Restart**, or use the service manager for a service-managed gateway. **Allow TURN relay** also controls the TURN transport.

In **TURN servers**, each tag and dropdown row shows `host:port` followed by **UDP**, **TCP** or **TLS**. The same host and port can have separate selections for different transports. Type `443 TLS` to find TLS endpoints on port 443, or enter a full TURN URL.

### Network diagnostics

Open **Network status** from the desktop Devices sidebar or the Android navigation drawer for **Nodes** and **Logs**. **Nodes** groups devices by endpoint and lists directory sources. Search for an address, transport, device name or status. Open the filter button and choose **Type** to narrow those results to direct paths, TURN, iroh relays or directories. Choose **Usage** to show all nodes, nodes in use or on standby, or nodes currently in use only. Choose **Device** to show the selected device’s connections and paths. Shared endpoints then show only that device’s connection details. Directory sources and nodes used only for local probes appear under **All devices** and **All nodes**. Active direct paths appear first. Direct rows show **Peer RTT** from the connection, including on standby. If several connections share a direct endpoint, the row uses the lowest measured RTT from an active path when available. TURN and native relay rows show local **Node RTT**. Within each group, rows are ordered by the displayed latency, with unmeasured entries last. For equal readings, endpoints in use appear first, followed by standby and unused endpoints. A low **Node RTT** measures one leg. Candidate discovery uses both legs, and promotion to primary uses the validated end-to-end QUIC RTT. Expand it for system and bypass measurements, peer RTTs and copyable addresses. Directory rows show refresh status and expand to their full URL.

The gateway sends runtime diagnostics and network events to the platform log at the configured log level.

| Platform | Where to read diagnostics |
| --- | --- |
| Linux | Use `journalctl -t paxri-gateway -f` on a systemd host. The gateway sends to the local syslog socket. Foreground runs also write to standard error, which Docker captures with `docker compose logs -f gateway`. |
| macOS | Open Console and filter by the subsystem `org.paxri.gateway`, or run `log stream --info --predicate 'subsystem == "org.paxri.gateway"'`. |
| Windows | Open **Event Viewer → Windows Logs → Application** and filter by source `paxri-gateway`. For a portable installation, the event's **Details** tab contains the message even if the system has no message resource registered for that source. |
| Android | Run `adb logcat -s paxri:I` to follow the embedded gateway. |

The gateway keeps the network events used by **Logs** in one JSON Lines file beside the profile. The default profile uses `log.jsonl`. A custom profile named `work.toml` uses `work.jsonl`. Upgrading the default profile carries over `node.jsonl` or its predecessor `node.network.jsonl`. A custom `log.toml` keeps its history separately in `logs/log.toml.jsonl`. The network view reads the event types it recognizes. Android stores it in the app's private `files/` directory. When an append would exceed 4 MiB, the writer keeps the newest complete records from the last 2 MiB, adds the new event, and atomically replaces the file. System log filters do not affect this history. File writes run in the background. If the writer falls more than 4,096 events behind, it resumes with the oldest event still in memory and reports the gap to the platform log.

**Logs** shows up to 4,096 recent events, newest first. Search by device, peer ID, message, level, event kind, UTC time or connection number. Filter by device or minimum log level. From the device details, choose **View connection logs** to narrow the results to one connection.

### Measuring latency

**Peer RTT** measures the full QUIC path to the device. **Devices** shows each connected peer’s active route and **Peer RTT**, and device details show upload, download and end-to-end latency charts. Direct details include the system or bypass route and local IP when available, and iroh relay details show the full URL. A TURN connection shows the local host, port and carrier used by its allocation. Older gateways report the selected route only. A TURN route with no reported local server shows **Local server unavailable**. Its remote allocation remains available in the connection details.

**Node RTT** measures the local leg to a native relay or TURN carrier. **Gateway connected** means this gateway has an open connection to the relay. **Reachable** means the last probe succeeded. **Unreachable** or **No reply** means the last probe failed. **Awaiting probe** means the first probe is pending. TURN entries identify UDP, TCP or TLS. The gateway takes the minimum of three STUN Binding exchanges over that transport after connection setup. The probes use the same interface policy as allocations and run without a relay login or allocation. The gateway refreshes the samples every five minutes, retries after a minute if all entries fail, and measures again when the network changes. **No reply** keeps the entry available for allocation because some TURN servers do not answer Binding requests.

For a new allocation the gateways give common TURN hosts with the lowest sum a head start. Each can use its own fastest carrier to that host. The remaining attempts use local measurements and retain their configured order within 5 ms of the fastest local sample. Slower and unmeasured entries stay available if earlier attempts fail.

Each gateway measures three authenticated ping/pong exchanges to each reachable candidate and ranks them by minimum RTT. It periodically rechecks the ranking, keeps the current home when latencies are close, and checks sooner on disconnect or network change. A peer that is already online can exchange fresh tickets over its shared connection. An explicit `network.relay_urls` list limits local relay ranking and UDP observers to those nodes. A list containing only private nodes also disables public address lookup. Existing `network.relay_url` configurations select one node.

### UDP address discovery

Public UDP address discovery uses the **same QUIC socket** as gateway traffic. IPv4 and IPv6 observations are grouped separately by the actual IP address of the observer. Even if the lowest-latency data relay cannot answer UDP discovery, other observers can return candidates.

| Gateway log | Interpretation |
| --- | --- |
| `mapping=consistent` | At least two different observer IPs saw the same source IP and port |
| `mapping=varies` | Observers saw different public mappings |
| `mapping=unknown` | Fewer than two independent observations were available for this family |

A consistent mapping still needs a successful peer-to-peer check. UDP filtering, carrier NAT, VPN routing, and the peer’s network determine whether an address is actually reachable.

## Node directories

The gateway fetches its configured directory URLs in parallel. The default source is the [paxri public node directory](https://paxri-node-directory.myzzzyearz-e00.workers.dev/v1/nodes). In automatic mode, native relay candidates combine iroh’s built-in nodes with directory relays. TURN uses the addresses listed by the selected directories. Each gateway applies its own selection when allocating a relay. A manual selection pins each group independently, including across directory refreshes and gateway restarts. Pinning a source list controls which directories the gateway contacts.

Change sources under **Settings → Network → Node directories**. Source changes take effect immediately. **Network status → Nodes** shows fetch errors and the time until refresh for each source. Choose **Refresh directories** there or run `paxri network refresh` to refetch selected sources. With no sources selected the gateway skips directory requests. A direct-only gateway also skips them.

Each source has its own expiry. Successful responses are cached beside the profile. If a refresh fails, the gateway keeps unexpired entries, drops expired entries and retries. Native relay rankings update while the gateway is running. New TURN allocations use the current selection.

A directory serves a JSON document by HTTP GET. Use HTTPS on public networks. `ttl_seconds` is measured from receipt and defaults to one hour. `expires_at` is an optional Unix timestamp in seconds. The earliest deadline applies. An individual URL may also be written as an object with `url` and `expires_at`. Expired entries drop out of the list.

```json
{
  "version": 1,
  "ttl_seconds": 21600,
  "turn_credentials_url": "/v1/turn/credentials",
  "relays": ["https://relay.example.org"],
  "turn": ["turns:turn.example.org:443?transport=tcp"]
}
```

A directory can advertise an optional `turn_credentials_url` on its own HTTPS origin. Relative paths resolve against the directory URL. Loopback directories can use HTTP for development. Clients POST an empty request when they need an allocation. The response contains `expires_at` in Unix seconds and an `iceServers` array. Each entry has a `urls` array, `username` and `credential`. A gateway uses a login only for matching TURN URLs advertised by that directory and selected on the device. A manually selected server can use credentials when a selected directory also lists it. Clients keep credentials in memory for allocation. Directory caches and status contain only public metadata.

The example Worker in `services/node-directory/` exposes `GET /v1/nodes`. Set the Worker secrets `TURN_KEY_ID` and `TURN_KEY_API_TOKEN` to the Cloudflare TURN key ID and its secret, then deploy with `bun run deploy`. The configured Worker also exposes `POST /v1/turn/credentials` to every visitor. Each response contains one-hour TURN credentials and carries `Cache-Control: no-store`. Traffic is charged to the directory operator’s TURN account. Other directories can issue credentials for their own servers using the same response format. Older profiles can keep their legacy issuer settings and files. This version ignores those references. [Cloudflare TURN credentials](https://developers.cloudflare.com/realtime/turn/generate-credentials/)

## System routing and proxy bypass

Paxri uses the system route by default. In **Settings → Network**, enable **Allow proxy and VPN bypass** and restart the gateway to let paxri also try available Wi-Fi, Ethernet and cellular networks. Configure each device independently. The peer can be on another network.

```toml
[network]
allow_proxy_bypass = true
```

The gateway measures three round trips to each configured relay and TURN carrier over the system route and each eligible network. It compares the minimum RTTs for the same node. Initial selection keeps a route within 5 ms of the fastest; once a route is established, replacing it requires another route to be faster by more than `max(20 ms, 25%)` so routine jitter or traffic load does not tear down active TURN allocations. A failed bypass probe leaves the system route available. A faster VPN or proxy can win on one node while another uses bypass. The **Connection routes** list shows **System** and **Bypass** node RTTs. The check mark identifies the selected route for that node. A dash means no successful sample. These numbers measure the local leg to the node. **Peer RTT** shows each connection’s end-to-end measurement.

Native relay and TURN TCP/TLS dials can use an HTTP CONNECT proxy on the system route. On Linux the gateway reads HTTP and HTTPS proxy environment variables and `NO_PROXY`. Windows and macOS also supply system proxy settings. Android uses its platform proxy selector. For a proxied TCP destination, paxri also tries skipping just the HTTP proxy on the current OS route. UDP follows OS routing, including a VPN that carries UDP. Android uses the platform's non-VPN internet networks, per-network DNS and per-socket binding. The VPN must permit bypass for these sockets to work. Desktop gateways bind both carrier and DNS query sockets to the selected physical interface, including DNS retries over TCP. Each interface keeps its own resolver and cache; a failed interface-bound query never retries over an unbound socket. When an interface does not advertise DNS servers, the resolver uses the system nameserver list through that interface. Operating-system routing and firewall policies still apply. Node directory and credential requests continue to use the system route. [Android VPN bypass](https://developer.android.com/develop/connectivity/vpn#bypass-vpn)

For paired sessions the gateway keeps the ordinary QUIC socket and opens additional UDP sockets on eligible interfaces. It advertises IP addresses and validates the resulting paths on the existing authenticated connection. The primary uses the same direct and relay ranking with or without bypass. A NAT-PMP router can grant and renew an external mapping. The gateway withdraws expired addresses as networks change. **Allow UPnP** controls UPnP independently.

Existing profiles with `lan_port_mapping` retain their switch value. Editing the setting saves it as `allow_proxy_bypass`.

A machine with a reachable public UDP address can accept direct traffic itself. To forward encrypted traffic between two *other* peers, run a separate iroh relay with a publicly reachable HTTPS endpoint. Creating a port mapping alone does not make a gateway a relay. The gateway can fail over among its configured relay nodes. Established direct paths can continue during a relay outage.

## Reproduce the Linux network experiments

Use a kernel that permits unprivileged network namespaces. Install iproute2, nftables, util-linux, OpenSSL, Python 3.8+, and an `iroh-relay` 1.4.1 binary. Prepare the workspace with `python3 compat/prepare.py`, then build `paxri` and `paxri-gateway` with `cargo build --locked`. Override `PAXRI_BIN` and `IROH_RELAY_BIN` to select specific binaries.

```sh
scripts/check-nat.sh cone cone
scripts/check-nat.sh symmetric cone
scripts/check-nat.sh cone symmetric
scripts/check-nat.sh symmetric symmetric
scripts/check-nat.sh --dual-stack symmetric symmetric
scripts/check-nat.sh --ipv6-only
scripts/check-nat.sh --gateway
scripts/check-nat.sh --roam
```

To reproduce first pairing over a slow HTTP CONNECT proxy, run `python3 scripts/check-slow-relay-pairing.py`. It uses the binaries in `target/debug`, including `iroh-relay`. Use `--case directory` for a relay learned from the default directory, `--case explicit` for a single configured relay or `--case denied` for failed relay authentication. The fixture runs entirely in a new Linux network namespace and delays CONNECT responses by 6.25 seconds.

Each client gets its own isolated LAN and router. The routers’ external addresses are on a documentation network. A private HTTPS relay with a temporary test CA also provides UDP address discovery. Calibration sends packets from one socket to distinct destination addresses and ports, then checks which third-party senders can reach the mapping.

| Network or event | Observed result |
| --- | --- |
| Cone/cone, symmetric/cone, cone/symmetric IPv4 | Each combination reached a direct path during 20 echoes on one stream |
| Symmetric/symmetric IPv4, disjoint port pools and strict filtering | All 20 echoes used the relay |
| Dual stack with two symmetric IPv4 routers | IPv6 direct traffic succeeded through stateful IPv6 firewalls |
| Peer UDP initially blocked, then allowed | In a 25-echo run the first three used the relay and the remaining 22 used direct UDP |
| A direct path was blocked during transfer | The same stream completed. Its first relay response after the loss took 14.16 seconds in one run |
| TCP forward forced through a private relay | Two gateways transferred a 256 KiB random file and verified its contents |
| UDP forward forced through a private relay | Empty and 60,000-byte datagrams made a round trip through two gateways behind symmetric NATs |
| Physical interface and NAT-PMP router replaced | The same open bidirectional stream went direct through the second router. The ticket dropped the old mapping |

The IPv6-only fixture uses a relay hostname with an AAAA record and a matching certificate. Give self-hosted relays a DNS name and matching TLS certificate. Configure IPv6 forwarding targets using bracket notation such as `[::1]:3000`.

On a Windows x64 machine paired with a Linux ARM64 device, a listener pinned to Ethernet accepted traffic on that IPv4 address. A wildcard IPv4 listener accepted loopback, Ethernet, and virtual-interface traffic. A separate IPv6 listener accepted IPv6, and both families could bind the same numeric port. The Windows inbound firewall affected new inbound TCP connections. SSH over an explicitly forwarded SSH service and paxri’s own native PTY are separate uses of the transport.

## Measure performance on your network

Report cold connection time, time to direct, selected path, application throughput, RTT, and interruptions. Measure both directions. QUIC flow control and loss recovery preserve stream ordering, and a slow or lossy network can still increase latency. A 100 Mbit/s path with an 80 ms RTT has about 1 MB of data in flight at full throughput. [QUIC flow control](https://www.rfc-editor.org/rfc/rfc9000.html#section-4) · [Loss recovery](https://www.rfc-editor.org/rfc/rfc9002.html)

For repeatable comparisons, start with a LAN baseline, then repeat from different ISPs, mobile networks, and with direct UDP blocked. Test concurrent file and interactive streams, half-close, and recovery from both a single-path loss and a complete disconnect. The namespace results describe these fixtures. Estimating a real-world direct-connection rate requires independent connections on representative networks.
