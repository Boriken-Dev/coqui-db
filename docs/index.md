# coqui-sql

A **synchronous Rust API over SQLite and PostgreSQL**: statements written once with `$n`
parameters, transactions with a fixed isolation, and a schema that brings its database up to
date. The [Rust API reference](https://boriken-dev.github.io/coqui-sql/rust/index.html) lists every
item.

## Installation

```bash
cargo add coqui-sql --features sqlite,postgres
```
