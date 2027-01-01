# mentatd HTTP server

`mentatd` puts an HTTP and WebSocket API in front of a PostgreSQL database that has pg_mentat installed.  Its operations are modelled on the Datomic client API (`q`, `pull`, `transact`, `as-of`, `datoms`, ...), and it speaks EDN and Transit.  It isn't wire-compatible with Datomic's own client libraries: call it with any HTTP client.

mentatd keeps no state.  Every request runs in PostgreSQL and sees all committed data, so you can run several copies behind a load balancer.

## Running it

```bash
cargo run --release -p mentatd          # from the repository
nix build .#mentatd                     # or with Nix
```

The Docker Compose file in `docker/` starts PostgreSQL with pg_mentat, mentatd, Prometheus, and Grafana.  Their ports are open to this machine only; `docker/.env.example` shows how to change that.

mentatd needs pg_mentat of its own minor version or a later one.  So update the extension first (`ALTER EXTENSION pg_mentat UPDATE`), then mentatd.  With a pg_mentat that is missing or too old, mentatd starts and logs a warning, and `/health` and every other request give an error that says so until you have updated it.

mentatd reads the file that `MENTATD_CONFIG` names, else `mentatd.toml` in the current directory, else these environment variables:

| Variable | Setting in the file | Default |
|----------|---------------------|---------|
| `DATABASE_URL` | `[database] connection_string` | `postgresql://localhost/mentat` |
| `DATABASE_POOL_SIZE` | `[database] pool_size` | 100 |
| `DATABASE_MAX_LIFETIME` | `[database] max_lifetime_secs` | 1800 |
| `MENTATD_HOST` | `[server] host` | 127.0.0.1 |
| `MENTATD_PORT` | `[server] port` | 8080 |
| `MENTATD_TIMEOUT` | `[server] timeout`, in seconds | 30 |
| `MENTATD_API_KEY` | `[server] api_key` | none |
| `MENTATD_ALLOWED_ORIGINS` | `[server] allowed_origins` | none |
| `RUST_LOG` | `[logging] level` | info |
| `LOG_FORMAT` | `[logging] format`: `compact`, `pretty`, or `json` | compact |

`MENTATD_API_KEY` also applies when there is a file, so the key can stay out of it.

A setting in the file that mentatd doesn't know is an error.  A number in an environment variable that it can't read gives a warning in the log, and the default applies.

```toml
[server]
host = "127.0.0.1"
port = 8080
timeout = 30
allowed_origins = ["https://app.example.com"]

[database]
connection_string = "postgresql://mentat@db.example.com/mentat?sslmode=verify-full"
pool_size = 20

[logging]
level = "info"
format = "json"
```

`timeout` limits how long a request waits for a free connection, and how long each of its statements may run.  mentatd sets it as `statement_timeout`.  0 means no limit.

SIGTERM or SIGINT stops mentatd once the HTTP requests it is working on are done, and after eight seconds at most.  It closes WebSockets at once, also while it works on a message.

## Security

**API key.**  With a key set, every request except `GET /health` and `GET /metrics` needs the header `Authorization: Bearer <key>`, and so does the WebSocket upgrade at `/ws`.  Other requests get `401`.  Without a key, anyone who can reach the port can read and change the data.  mentatd warns about that when it listens on more than the loopback interface.

**Browsers.**  A web page can send requests to any server its visitor can reach.  mentatd refuses requests that carry an `Origin` header with `403`, unless `allowed_origins` lists that origin (or `*`).  Clients that aren't browsers don't send the header.

**TLS to PostgreSQL.**  `sslmode` in the connection string means what it does in libpq.  `require` encrypts but doesn't check the server's certificate; `verify-ca` and `verify-full` check it, against the system's certificates or those in `sslrootcert`.  The default is `prefer`, which goes on without encryption if the server offers none, so somebody who controls the network can read and change everything.  Use `verify-full` across a network.  mentatd doesn't support `allow`, or client certificates (`sslcert` and `sslkey`).

**TLS to clients.**  mentatd serves plain HTTP.  Put a reverse proxy in front of it when requests cross a network:

```nginx
location / {
    proxy_pass http://127.0.0.1:8080;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
}
```

**Database role.**  All requests use the role in the connection string.  Give it access to the stores it should serve and no others; see [multi-tenancy](multi-tenancy.md).

## Requests

`POST` a map to `/`:

```bash
curl http://localhost:8080/ \
  -H 'Content-Type: application/edn' \
  -H 'Authorization: Bearer <key>' \
  -d '{:op :q
       :args {:query [:find ?name :in ?age :where [?e :person/age ?age] [?e :person/name ?name]]
              :args [30]}}'
```

```edn
{:result [["Alice"]]}
```

`:op` picks the operation.  `:request-id`, if present, comes back in the reply.  A namespace on the operation is ignored, so `:datomic.catalog/list-dbs` is `:list-dbs`.  A key that no operation takes is an error.

`/api/query`, `/api/transact`, `/api/pull`, `/api/datoms`, `/api/db-stats`, `/api/list-dbs`, `/api/create-db`, and `/api/delete-db` are other names for `/`.

**Formats.**  `Content-Type` can be `application/edn`, `application/transit+json` (also the default without the header), or `application/transit+msgpack`.  The reply uses the format that `Accept` prefers, else the request's.  Transit instants are milliseconds; EDN instants keep microseconds.

### Databases

A "database" is a mentat [store](multi-tenancy.md) in the PostgreSQL database mentatd connects to.  An operation uses the store that `:db-name` in its `:args` names, else the one its `:connection-id` came from, else the default store.

| Operation | `:args` | Result |
|-----------|---------|--------|
| `:list-dbs` | | the store names |
| `:create-db` | `:db-name` | `true`, or `false` if it exists |
| `:delete-db` | `:db-name` | `true`, or `false` if there is none.  Deletes all its data. |
| `:connect` | `:db-name` | `{:connection-id ... :db-name ... :status "connected"}` |
| `:db` | | `{:db-id ... :basis-t t :t t :next-t ... :db-name ...}` |
| `:basis-t` | | the newest transaction id |
| `:db-stats` | | counts of datoms, transactions, and attributes |

A `:db-id` stands for the store as of that moment.  Pass it to `:q`, `:pull`, or `:pull-many` to make several reads agree with each other.  It doesn't expire.  Other operations refuse it, since they would ignore it.  A transaction that was committing at the very moment of `:db` can still show up in later reads of that `:db-id`; reads that need an exact snapshot belong in one query, or in a PostgreSQL transaction.

### Reading

| Operation | `:args` |
|-----------|---------|
| `:q` | `:query`, `:args` (one value per `:in` binding, without `$`), `:limit`, `:offset`, `:timeout` in milliseconds, `:db-id` |
| `:as-of`, `:since` | as `:q`, and `:t`, a transaction id |
| `:history` | as `:q`; see [time travel](time-travel.md) |
| `:pull` | `:pattern`, `:entity-id`, `:db-id` |
| `:pull-many` | `:pattern`, `:entity-ids`, `:db-id`; `timeout` applies to all of them together |
| `:datoms` | `:index` (`:eavt`, `:aevt`, `:avet`, or `:vaet`), `:components`, `:limit` |
| `:index-range` | `:attrid`, `:start` (included), `:end` (excluded), `:limit` |
| `:tx-range` | `:start` (included), `:end` (excluded) |
| `:entid` | `:ident` |
| `:ident` | `:entid` |

Queries, patterns, and transaction data can be EDN data, or a string that holds EDN.  In a pulled map the keys are keywords; only a name from `:as` that can't be one, such as `"two words"`, is a string.

`:datoms`, `:index-range`, and `:tx-range` build the whole reply in memory, about 500 bytes for each datom.  Use `:limit`, or `:start` and `:end`, on a large store.

`:datoms` and `:index-range` return current datoms as `[e a v tx true]`, in index order.  `:components` are the leading parts of the index, so `{:index :avet :components [:person/age 30]}` finds everyone aged 30.  `:tx-range` returns `{:t tx :data [datom ...]}` for each transaction, retractions included.

### Writing

| Operation | `:args` | Result |
|-----------|---------|--------|
| `:transact` | `:tx-data` | `{:db-before {:basis-t ...} :db-after {:basis-t ...} :tx-data [...] :tempids {...}}` |
| `:with` | `:tx-data` | the same, without saving anything |

mentatd retries a transaction up to three times when it conflicts with another one.

### Errors

A request that mentatd could read gets HTTP status 200, and an error says so in the body:

```edn
{:error {:cognitect.anomalies/category :cognitect.anomalies/incorrect
         :cognitect.anomalies/message ":db.error/unknown-attribute Attribute :person/nmae is not registered in the schema. ..."
         :db/error :db.error/unknown-attribute}}
```

| Category | Meaning |
|----------|---------|
| `incorrect` | the request is wrong; the message says how |
| `not-found` | no such store, ident, or entity |
| `forbidden` | the database role isn't allowed to do this |
| `unavailable` | no database connection, or a conflict that outlasted the retries; try again later |
| `interrupted` | the time limit ran out |
| `fault` | a bug, or damaged data |

After more than 50 failures to reach the database within a minute, mentatd refuses requests until the minute is over (`[circuit_breaker] error_threshold` and `window_secs`).  Requests that the database rejects don't count.

## Streaming

`POST /stream/query` takes a `:q`, `:as-of`, `:since`, or `:history` request and answers with Server-Sent Events: `columns`, then `batch` with up to 1000 rows each, then `done`; or `error`.  The data of each event is EDN.  PostgreSQL computes the whole result before the first batch, so streaming saves memory in the client, not in the server.

## WebSocket

`GET /ws` upgrades to a WebSocket.  Text messages hold requests in Transit+JSON or EDN, and binary messages hold Transit+MessagePack.  mentatd answers them in order with Transit+JSON text.  It greets the client with one message first, and closes a connection that has been silent for five minutes.  There is no server push; for change notifications use [subscriptions](sql-functions.md) in SQL.

## Monitoring

`GET /health` returns 200 when a query gets through to PostgreSQL within two seconds and pg_mentat is there in a version that works, and 503 otherwise.

`GET /metrics` serves Prometheus metrics.  The most useful ones:

| Metric | |
|--------|---|
| `mentatd_requests_total`, `mentatd_errors_total` | requests, and those that failed |
| `mentatd_operation_duration_seconds{operation}` | latency for each operation |
| `mentatd_connection_pool_size`, `_available`, `_waiting` | connections open, idle, and waited for |
| `mentatd_transaction_conflicts_total`, `mentatd_transaction_retry_exhausted_total` | conflicts, and those that outlasted the retries |
