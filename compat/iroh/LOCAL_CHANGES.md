# Native networking extensions

The patch applies to `iroh 1.4.1` (upstream commit `d6c6963b9602d1b8dd2ba53b6519e7eb19cc7940`). The published crate has SHA-256 `e3689cab508af9bcef7816c1201b403595ec6aa20e7d15e1f9683bb4be4a5b17`.

The gateway uses these extensions to the native endpoint.

- `NetReportConfig::qad_servers` supplies an independent set of QUIC address discovery servers. The network report probes them from its existing QUIC endpoint and compares observations from distinct destination IPs per address family. The data relay map still determines which servers are eligible to be the home relay.
- `Endpoint::try_home_relays` lets the gateway start ordinary authenticated relay connections when latency measurements cannot select a home. The relay actor tries a bounded number from its current map, promotes an authenticated connection in place and stops unused attempts. Connections used by peer traffic stay active.
- Removing the current home relay from the relay map withdraws its advertised address and demotes the relay connection. In-flight network reports check the current map before selecting or retaining a home relay.
- `PortmapperConfig::Custom` passes the selected mapping protocols to the portmapper client.
- `Endpoint::watch_network_interfaces` shares the endpoint's OS network notifications. `Endpoint::set_ipv4_source` selects a physical source for new IPv4 paths on the wildcard UDP socket and refreshes address discovery. QUIC can retain its endpoint, existing authenticated connections and explicit path source addresses.
- `Builder::relay_interface` shares the current native interface with active relay actors. Each actor subscribes to its own relay URL so a route change redials just the affected relay.
- `Endpoint::prefer_connection_path` selects a validated transport address for one auxiliary connection. Other connections keep the default selector. Its candidates exclude pinned connections.
- `Endpoint::probe_connection_path` opens an authenticated session's additional candidate for QUIC validation. Repeating the probe on an open path sends a ping without running path selection before the ACK returns. The detailed probe API also returns whether the peer must open the path, a QUIC rejection or the pending validation future.
- `Endpoint::select_paths` re-evaluates a peer's open paths with the configured selector after fresh probe ACKs arrive. `Endpoint::close_connection_path` closes an unselected non-pinned path on one connection from the QUIC client side so surplus non-home relays can be retired without disturbing pinned auxiliary connections.
- `PathSelector::sort_initial_paths` orders the concurrent handshake sends. `PathSelectionData::connection_id` lets the gateway use measurements scoped to an admitted connection.
- `Endpoint::connect_path_relay` opens a non-home relay actor for a path probe. `Endpoint::add_remote_hints` supplies refreshed candidates during an existing dial.
- Android address lookup and network-report HTTP clients consult the same platform proxy selector as relay dials.
- `Endpoint::withdraw_remote_path` retires expired allocations on the peer's connections and clears any file connection preference for that address, re-running path selection if the withdrawn address was selected. Either QUIC role can withdraw the exact failed carrier as soon as its local transport detects the failure.
- Closing one connection to a peer while another connection remains open immediately re-runs `select_path()` so replacement connections are never stranded on a stale `selected_path` from the closed connection.
- `iroh::endpoint::Bbr3Config` is re-exported so gateways can configure BBRv3 congestion control via `QuicTransportConfigBuilder`.
- Outbound relay transport send queues (`relay_datagram_send_channel` = 32, per-relay `send_datagram_tx` = 16, `SEND_DATAGRAM_BATCH_SIZE` = 8) are tightened so QUIC observes carrier backpressure before deep userspace queues inflate RTT.
- `CustomSender::is_path_recoverable` lets custom transports (TURN and interface-bound direct UDP) report whether an active custom path can probe liveness in place across an OS network-change notification instead of unconditionally abandoning the path with `UnusableAfterNetworkChange`.

The application tests these APIs in `crates/paxri-native/src/relay.rs`, `crates/paxri-native/src/gateway/turn/tests.rs`, `scripts/check-nat.sh --roam` and `scripts/check-bulk-paths.py`. Compare these extensions against the published crate when updating iroh.

Closed-path events carry the QUIC abandonment reason for transport diagnostics. A connection-wide shutdown closes its paths with no separate abandonment reason.
