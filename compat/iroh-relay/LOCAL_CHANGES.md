# Native relay dial interface

The patch applies to `iroh-relay 1.4.1`. The upstream crate checksum is `7e5589e7c1475700686603a970275687f760df853bc6525c7eb1347aa31d7230`.

On native targets, `ClientBuilder::dial_interface` snapshots an optional resolver and socket binding for each direct relay dial. The existing address-family race, timeouts, TLS verification and authentication run on that connection. A destination-specific `InterfaceWatch` allows each relay to follow its own selected route. The opt-in system route checks platform HTTP proxy rules and exclusions on each dial. A bound bypass route uses its own resolver and socket. `connect_carrier` reuses the same CONNECT and TLS dialer for TCP-based TURN probes and allocations. Connected TCP streams on Linux and Android also set `TCP_NOTSENT_LOWAT` (32 KiB) via `socket2` to limit unsent kernel buffer queueing on slow relays and TURN TCP/TLS carriers. Android supplies its platform ProxySelector.
