# Interface-bound DNS

The patch applies to `n0-dns-resolver 0.1.0` (verified crate SHA-256 `535c99c9a786bee714155d2ee4fc2477405c2c43536e1bc6a51de09a0d1448f7`).

Expose one optional socket-binding hook on the resolver builder, applied before every UDP, TCP and DoT query, including retransmits and UDP-to-TCP fallback. Connection pools and resets retain the same binding. DoH rejects a bound query rather than silently using an unrelated interface. Unbound resolvers keep their existing behavior.
