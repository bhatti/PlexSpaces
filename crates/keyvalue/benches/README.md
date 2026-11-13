# KeyValue benchmarks

Criterion benchmarks for `SqlKVStore` on SQLite `:memory:` (in-process, so they measure the
store's own overhead, not disk or network).

```bash
cargo bench -p plexspaces-keyvalue --features sql-backend
cargo bench -p plexspaces-keyvalue --features sql-backend -- single_get   # one group
```

Groups (`benches/keyvalue_benchmarks.rs`): `single_put`, `single_get`, `single_delete`,
`single_exists`, `bulk_put`, `bulk_get`, `concurrent_reads`, `mixed_workload`, `prefix_scan`,
`put_with_ttl`. Results depend on the machine; compare runs on the same host with Criterion's
saved baselines (`--save-baseline` / `--baseline`).

See the [crate README](../README.md) for backend semantics.
