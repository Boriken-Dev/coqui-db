# `coqui-sql` — API header

Header-file-style reference for the `coqui-sql` crate: every public item with its signature,
contract and gotchas, so the crate can be used without reading its source. It ships inside the
package and is self-contained. Development documentation lives with the source at
<https://github.com/Boriken-Dev/coqui-sql>.

| Feature | Adds | Default |
| --- | --- | --- |
| `sqlite` | SQLite through `rusqlite` (bundled; needs a C compiler) | no |
| `postgres` | PostgreSQL through `tokio-postgres`, with `rustls` (ring) | no |
| `testing` | `testing::TestSchema`; implies `postgres` | no |
| `guatiao` | guatiao's `ToValue`, `FromValue` and `Schema` derives on `Settings` | no |

MSRV 1.89, edition 2024. A default build depends on `coqui-builder`, `thiserror` and `tracing`.
The crate holds no `unsafe` (`#![forbid(unsafe_code)]`), no `static` and no logger.
