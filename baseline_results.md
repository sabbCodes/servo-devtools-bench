# Servo DevTools Baseline Memory Report

## 1. Workload Scenarios (Disabled vs. Disconnected vs. Connected)

| Scenario | Mode | `devtools` (`about:memory`) | `jemalloc-heap-allocated` | `resident` (RSS) |
| :--- | :--- | ---: | ---: | ---: |
| `navigation` | `disabled` | 0.00 KiB | 17.80 MiB | 164.33 MiB |
| `navigation` | `disconnected` | 615.70 KiB | 19.90 MiB | 169.44 MiB |
| `navigation` | `connected` | 680.71 KiB | 20.35 MiB | 171.16 MiB |
| `console` | `disabled` | 0.00 KiB | 10.86 MiB | 154.42 MiB |
| `console` | `disconnected` | 149285.43 KiB | 156.16 MiB | 306.04 MiB |
| `console` | `connected` | 149369.19 KiB | 159.43 MiB | 309.44 MiB |
| `network` | `disabled` | 0.00 KiB | 12.82 MiB | 161.91 MiB |
| `network` | `disconnected` | 1632.34 KiB | 15.88 MiB | 167.83 MiB |
| `network` | `connected` | 1639.33 KiB | 15.76 MiB | 169.06 MiB |
| `dom-mutations` | `disabled` | 0.00 KiB | 13.13 MiB | 156.46 MiB |
| `dom-mutations` | `disconnected` | 324.87 KiB | 13.72 MiB | 159.54 MiB |
| `dom-mutations` | `connected` | 651.37 KiB | 15.58 MiB | 160.50 MiB |

## 2. WebView Lifecycle Leak Check

| Checkpoint | `devtools` (`about:memory`) | Delta vs. Baseline |
| :--- | ---: | ---: |
| 1. Baseline (before opening target WebView) | 314.01 KiB | — |
| 2. Target WebView open + client connected | 30737.46 KiB | +30423.46 KiB |
| 3. After client disconnected (WebView still open) | 30737.46 KiB | +30423.46 KiB |
| 4. After target WebView closed | 30737.46 KiB | **+30423.46 KiB (leaked)** |

