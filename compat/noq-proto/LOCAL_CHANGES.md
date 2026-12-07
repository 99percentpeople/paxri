# QUIC multipath maintenance

The patch applies to `noq-proto 1.4.0`, upstream commit `34f75c49f93de5e2ff943483cabc5b6d0c5df918`. The published crate has SHA-256 `c01a35be3ed37558c8db69554419f24eff8a63599b54f711bbe3863ec727c47d`.

- An authenticated PATH_ABANDON can reach the peer on the surviving route even when the new path's first challenge never arrived. Retire the unused connection IDs, acknowledge the abandonment and replenish the existing path allowance once for that negotiated ID. Subsequent validations can then proceed on the same connection.
- Path statistics expose a 15-second windowed minimum RTT estimate (`PathStats::min_rtt`, computed with a 3-sample Nichols min filter) so path selection compares unloaded latencies without locking onto stale lifetime minimums after a real route regression.
- `congestion::Controller` forwards packet number space (`SpaceKind`) through defaulted `*_in_space` methods so `Bbr3` tracks Initial, Handshake and Data packets in separate per-space queues and timestamps the initial rate sample from actual packet send time.
- `Pacer::delay_at_rate` computes token refills and shortfall delays with exact integer ceiling nanoseconds so high pacing rates (>1 GB/s, e.g. loopback or fast LAN) never round a 1-byte deficit down to `Duration::ZERO` and livelock.
- Validated multipath paths transmit their own `PATH_ACK` frames back on the same path (even when marked `PathStatus::Backup`), while unvalidated, abandoned, or CID-less paths fall back to having their acknowledgements carried on the active data path. This gives each standby path a true bidirectional RTT sample and per-path ACK count instead of a cross-path half-RTT mixed with the selected path.

The regression tests `abandoned_unseen_paths_return_their_allowance`, `windowed_min_rtt_filters_queue_spikes_and_tracks_route_degradation`, `bbr3_transfers_data_with_per_space_packet_tracking`, and `backup_path_sends_own_path_acks_on_same_path` cover these changes. When upgrading noq, remove the Cargo patch once the upstream crate passes these tests and exposes a windowed minimum path RTT.
