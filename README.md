# servo-devtools-bench

Standalone repeatable memory benchmark suite for [servo/servo#42454](https://github.com/servo/servo/issues/42454) (*Minimal devtools always-on mode*).

Embeds headless `Servo` directly (modeled after `components/servo/tests`) and uses `Servo::create_memory_report` to programmatically capture `about:memory` metrics (`devtools`, `jemalloc-heap-allocated`, and `resident` RSS). Each `(scenario, mode)` pair runs in a fresh child OS process to avoid cross-run heap contamination.

## Scenarios

1. **Workload Matrix** — Each run across **3 modes** (`disabled`, `disconnected`, `connected` via a simulated Firefox Remote Debugging Protocol TCP client):
   - `navigation`: Sequential navigation across 15 pages with DOM nodes, styles, and inline scripts.
   - `console`: 500 `console.log` calls with strings and JS object payloads.
   - `network`: 80 `fetch()` POST requests returning custom headers and 16 KiB JSON bodies.
   - `dom-mutations`: 1,000 `AttributeModified` mutations + 200 appended elements on an inspected DOM subtree.
2. **WebView Lifecycle Leak Check (`leak`)**:
   - Measures `devtools` memory before opening a target `WebView`, while connected under load, after disconnecting the DevTools client, and after closing (dropping) the `WebView`.

## Prerequisites & Usage

Place this repository next to a local `servo` checkout (`../servo`):

```text
parent-dir/
├── servo/
└── servo-devtools-bench/
```

*(Note: Measuring `connected` mode requires the `DevtoolsConnection` `MallocSizeOf` deadlock fix in `components/devtools/protocol.rs`.)*

Run the full benchmark suite (writes `baseline_results.md`):

```bash
cargo run --release
```

Run a single scenario quickly:

```bash
cargo run --release -- --only console
cargo run --release -- --only network
cargo run --release -- --only navigation
cargo run --release -- --only dom-mutations
cargo run --release -- --only leak
```

See [`baseline_results.md`](./baseline_results.md) for the initial baseline report.
