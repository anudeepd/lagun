# Benchmarks

Hardware: Apple Mac mini, Apple M6, 12 cores, macOS 27.2.1. Database: local
MariaDB 13.0.2. Load generator: `oha` 1.17 on the same host. The Python baseline
is the pre-rewrite server running under its own virtualenv, with the same
MariaDB and an equivalent SQLite store. It is historical comparison data; this
branch builds and runs only the Rust server. Each server was warmed with 20 requests before a
run.

Raw output is in `docs/bench/`. The commands were:

```bash
oha -z 10s -c 50 --output-format json http://127.0.0.1:8080/healthz
oha -z 10s -c 50 --output-format json http://127.0.0.1:8080/api/v1/sessions
oha -z 10s -c 32 --output-format json -m POST \
  -H 'content-type: application/json' -d '{"sql":"SELECT 1"}' \
  http://127.0.0.1:8080/api/v1/sessions/$SID/query
```

## Results

| Workload | Rust | Python |
| --- | ---: | ---: |
| `/healthz` requests/s | 215,483 | 4,417 |
| `/healthz` p50 / p99 | 0.23 ms / 0.40 ms | 10.85 ms / 22.35 ms |
| `GET /sessions` requests/s | 66,307 | 2,270 |
| `GET /sessions` p50 / p99 | 0.75 ms / 0.93 ms | 21.33 ms / 36.39 ms |
| `SELECT 1` requests/s | 51,338 | 1,538 |
| `SELECT 1` p50 / p99 | 0.61 ms / 0.85 ms | 19.85 ms / 33.93 ms |
| 200,000-row INSERT export | 0.08 s | 0.50 s |
| Idle resident memory | 14.6 MB | 68 MB |
| Resident memory under 64-way query load | 51 MB | 110 MB |
| Startup to first successful `/healthz` | 13, 20, 29 ms | 181, 186, 186 ms |

The export file was 22 MB and ended with
`-- Lagun export complete: 200000 rows`. The request throughput and latency results are the
median of three 8-second runs per server. The export result is the median of
three runs per server. Startup is three runs per server. Memory was sampled
three seconds into a five-second load run on a fresh server.

## Limiter analysis

**Health.** `/healthz` returns a fixed JSON object and touches no database. The
216k result is the HTTP stack and loopback ceiling, not application work. The
Rust p50 of 0.224 ms is the cost of accept, route, JSON, and write.

**Metadata.** `GET /sessions` reads SQLite through an eight-connection pool.
It reaches 68k requests/s, 3.2 times below the health ceiling, so the SQLite
pool bounds this path. The Python server opens a new SQLite connection per
call and runs on one event loop; its 21 ms p50 is connection setup plus the
GIL, not SQL work.

**Query.** `SELECT 1` reaches 49k requests/s with a ten-connection pool per
session. The local MariaDB is the limiter. The Rust server skips the Python
path's `SELECT CONNECTION_ID()` and its `USE` round trip when the connection
already has the session default database. Raising `LAGUN_DB_POOL_MAX_SIZE` and
MariaDB's `max_connections` raises this ceiling until the database CPU is
saturated.

**Export.** The 200k-row export formats every value as a MySQL literal and
streams 256 KiB chunks with backpressure. 22 MB in 80 ms is 275 MB/s. The
limiter is MariaDB's row read and the formatter, not the HTTP client.

## What else the numbers could measure

- `oha` counts every HTTP 200 as a success. The query case could have measured
  200 responses that carried an `error` field. It did not: the integration test
  asserts the returned row, and the benchmark used the same request body.
- The metadata case reads one saved session. A large inventory would move the
  limiter to JSON serialization and SQLite rows, not the HTTP stack.
- The health case has no database or disk work. It is a ceiling, not a typical
  request.
- Python's run-to-run spread is larger than Rust's. The metadata rps standard
  deviation was 743 on a 2,296 mean (32%). Rust was 1,880 on 68,194 (2.8%) in the first run; the three-run median is
66,307.
  Raw spreads are in the JSON files.
- All servers, the database, and the load generator share one host. The numbers
  measure latency and CPU cost, not a multi-machine network.

## Scaling

These are single-node numbers. A million concurrent users is a fleet problem.
The server has no global request lock, no GIL, and bounded queues. A load
balancer with user affinity lets each node keep its users' SQLite rows, pools,
and presence map. Fleet-wide admin and audit need a shared metadata store,
which this branch does not include.
