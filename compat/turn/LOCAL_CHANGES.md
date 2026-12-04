# TURN client maintenance

The patch applies to `turn 0.17.3`, upstream commit `a3c3f4dff44f2c935be3535ae94330770cd50dbd`. The published crate has SHA-256 `2d99e003b4c5118d91b258844f1e0f96e32677bd6523205d4b3c0a4dbf684485`.

- Permission creation and periodic permission and allocation refresh end on success. A stale nonce permits a bounded retry. Other allocation errors reach the refresh handler.
- The client drops individual inbound packets it cannot process, including late ChannelData for a retired binding. Socket read errors and explicit shutdown still stop the reader.
- A fatal carrier read error logs the socket cause and closes the live allocation's receive channel so even a receive-only route can fall back immediately.
