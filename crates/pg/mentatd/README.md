# mentatd

An HTTP and WebSocket API for a PostgreSQL database that has pg_mentat
installed.  [The manual](../../../docs/src/mentatd.md) covers configuration,
security, and every operation.

```bash
export DATABASE_URL="postgresql://localhost:5432/mentat"
export MENTATD_API_KEY="..."
cargo run -p mentatd
curl http://127.0.0.1:8080/health
```

## Tests

```bash
cargo test -p mentatd

# Against a database with pg_mentat installed (each test creates its own store):
DATABASE_URL="postgresql://localhost:5432/mentat" \
  cargo test -p mentatd --test live -- --ignored
```
