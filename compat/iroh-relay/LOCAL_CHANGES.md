# Native relay dial interface

The sources, build script, BSD notice and normalized manifest come from `iroh-relay 1.4.1`. The upstream crate checksum is `7e5589e7c1475700686603a970275687f760df853bc6525c7eb1347aa31d7230`. The MIT and Apache license files match the vendored iroh release. The manifest omits upstream integration test targets.

On native targets, `ClientBuilder::dial_interface` snapshots an optional resolver and socket binding for each direct relay dial. The existing address-family race, timeouts, TLS verification and authentication run on that connection. Explicit proxy connections use their configured route. The gateway and its latency probes share the same interface selection.
