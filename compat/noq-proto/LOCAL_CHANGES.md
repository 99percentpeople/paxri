# QUIC multipath maintenance

The patch applies to `noq-proto 1.4.0`, upstream commit `34f75c49f93de5e2ff943483cabc5b6d0c5df918`. The published crate has SHA-256 `c01a35be3ed37558c8db69554419f24eff8a63599b54f711bbe3863ec727c47d`.

- An authenticated PATH_ABANDON can reach the peer on the surviving route even when the new path's first challenge never arrived. Retire the unused connection IDs, acknowledge the abandonment and replenish the existing path allowance once for that negotiated ID. Subsequent validations can then proceed on the same connection.
- Path statistics expose the existing minimum RTT estimate so the selector can compare an idle candidate against the active path’s unloaded latency.

The regression test `abandoned_unseen_paths_return_their_allowance` abandons twelve unreachable paths, then opens a reachable one on the same connection. When upgrading noq, remove the Cargo patch once the upstream crate passes this test and exposes the minimum path RTT.
