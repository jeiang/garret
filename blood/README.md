# Garret in Blood

The Pusher and the Puller in [Blood](https://github.com/anomalyco/blood) 0.0.20,
ported from `crates/garret-server` to compare speed, size, memory use and
testability. They read the same config files, SQLite database and bucket as the
Rust servers, so either one can be swapped on its own. The `garret` CLI,
`garret-admin` and `garret-bench` are the Rust ones.

## Build and test

Inside `nix develop`:

```sh
cd blood
blood test
blood build pusher.main -o ../target/blood/garret-pusher
blood build puller.main -o ../target/blood/garret-puller
```

The end-to-end gate and the benchmark run any binaries `GARRET_BIN` names. From
the repository root, put the Rust clients beside the servers first:

```sh
cargo build -p garret-client -p garret-admin -p garret-bench
cp target/debug/{garret,garret-admin,garret-bench} target/blood/
GARRET_BIN=$PWD/target/blood just e2e
```

## Results

Measured on a Ryzen 7 7800X3D, with the clients and versitygw on the same machine
and the bucket in memory. Rust is the flake's `garret` package, and both ran from
the same config files. Figures are medians of five `garret-bench` runs, three on
one core, from phases in which other processes used under 2% of the machine.

| | Rust, 8 cores | Blood, 8 cores | Rust, 1 core | Blood, 1 core |
| --- | --- | --- | --- | --- |
| Push, NAR MiB/s | 5240 | 5470 | 1340 | 1343 |
| Push latency, median / p99, ms | 7 / 86 | 6 / 91 | 42 / 216 | 23 / 247 |
| Pusher CPU per GiB pushed, ms | 1549 | 1558 | 1465 | 1477 |
| One 2 GiB NAR, MiB/s | 1053 | 1101 | 879 | 779 |
| Pulls per second | 113,800 | 145,100 | 39,700 | 123,300 |
| narinfo latency, median / p99, ms | 0.13 / 0.44 | 0.08 / 0.14 | 0.48 / 1.24 | 0.14 / 0.29 |
| Puller CPU per request, µs | 26.8 | 7.6 | 22.3 | 5.6 |
| Pusher memory, peak / 8 s after load, MiB | 258 / 194 | 198 / 26 | 192 / 168 | 169 / 25 |
| Puller memory, peak, MiB | 26 | 11 | 23 | 7 |

On eight cores the client limits the pulls: Blood's Puller was using about one
core. With `MALLOC_ARENA_MAX=2`, which the NixOS module sets, both Pushers peak
near 180 MiB and settle at 147 (Rust) and 22 MiB (Blood).

| | Rust | Blood |
| --- | --- | --- |
| Pusher / Puller binary, MB | 33.2 / 30.1 (22.9 / 20.6 stripped) | 4.2 / 3.8 |
| Release build, cold / after an edit, s | 83 / 12 | 11 / 7 |
| Tests, cold / after an edit, s | 71 / 16 | 5.5 / 2.8 |
| Pusher threads, 32 uploads allowed | 11 | 62 |
| Idle Pusher memory, total / private, MiB | 17.6 / 2.2 | 11.8 / 6.4 |
| Idle wakeups per second, Pusher / Puller | 0 / 1 | 7 to 12 / 8 |

Rust is better at the slowest pushes, at a single big NAR on one core, and at
sitting idle: fewer threads, fewer wakeups and less private memory.

### How much of this needs Blood

Part of the gain is the design, which Rust could share. Scratch builds of the Rust
servers show how much.

**Pulls.** The shipped Puller hands every database read to a blocking thread
behind one shared connection. Reading on the worker thread instead, through a
connection of its own, takes about 20 lines. With an optimized build it closes two
thirds of the gap in CPU per request. The price, which the port pays too: a read
that waits for a lock holds up everything else on its thread.

| narinfo only | 1 core, req/s | p99, ms | CPU, µs | 4 cores, req/s | p99, ms |
| --- | --- | --- | --- | --- | --- |
| Rust | 37,200 | 6.3 | 24.1 | 105,000 | 2.2 |
| Rust, optimized build | 40,500 | 6.1 | 22.1 | 111,000 | 2.4 |
| Rust, optimized build, reads in place | 64,900 | 0.6 | 12.8 | 258,000 | 0.5 |
| Blood | 99,500 | 0.6 | 7.6 | 392,000 | 1.7 |

**Size.** The optimized build has link-time optimization, one codegen unit,
aborting panics and no symbols. Its binaries are 17.5 and 15.9 MB.

**Memory after load.** With the malloc thresholds the port sets (128 KiB for
`MALLOC_MMAP_THRESHOLD_` and `MALLOC_TRIM_THRESHOLD_`) the Rust Pusher settles at
30 MiB too, but pushes 17% slower with 22% more CPU. The port does not pay that
because it reuses its upload buffers.

## Differences from the Rust servers

- **HTTP is stricter.** Heads over 64 KiB, HTTP/1.1 without exactly one `Host`,
  bare line feeds, and `Content-Length` beside `Transfer-Encoding` are refused.
- **No telemetry export.** `[telemetry]` is read and ignored with a warning, and
  `RUST_LOG` takes one level, not a filter per target.
- **No presign cache.** A URL costs one hash and one HMAC, so
  `presign_budget_ms` is accepted and unused.
- **The pull read budget covers waiting for a lock**, after which reads pause for
  one budget. It does not interrupt a query that is merely slow.
- **Every upload holds a thread.** Blood's runtime allows 256, or 16 per core
  above 16 cores, and at most a quarter of the host's process limits. That caps
  `max_concurrent_uploads` at 218 on 8 cores, and the Pusher warns when it lowers
  the setting. At most sixteen parts are sent and two admin requests answered at
  once.
- **`garret_build_info`** reports version `blood` and revision `unknown`.

## Testing

S3, the clock, metrics, logging and the file system are services that a test
replaces, so GC, the Orphan Sweep, fsck, the admin commands and the upload
endpoint run in-process against a bucket in memory (`src/s3_fake_tests.blood`).
A claim on a store path and the memory of an upload are linear values: code that
loses one does not compile. Blood 0.0.20 has one hole there: a linear temporary
that is only read inside `fork { … }` is lost without an error.

One test runs the real claims code through 2000 orders of a push and an
eviction. It needs Blood's interpreter, which cannot call C, so nothing that
touches SQLite can be tested that way.

`blood test` also takes `--release` and, on Linux, `--tsan`, `--asan` and
`--ubsan`. Those modes skip the test above, and two reports are false alarms from
Blood's runtime:

- **`--tsan`** does not understand the fence that frees a channel. Run it with
  `TSAN_OPTIONS=suppressions=<file>`, the file holding `race:chan_unref`.
- **`--asan`** calls the per-thread slots of the runtime a leak. Run it with
  `ASAN_OPTIONS=detect_leaks=0`.
