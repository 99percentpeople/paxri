# Interface-bound DNS

The patch applies to `iroh-dns 1.4.1` (verified crate SHA-256 `7481d0792dde1035a2b06ec06ed3cf6d01fcb1a494e6931b489e32073382048d`).

Forward the optional DNS socket-binding hook to n0-dns-resolver. Paxri uses the same physical-interface binding for DNS and carrier sockets; normal system resolution and Android network-specific DNS remain unchanged.
