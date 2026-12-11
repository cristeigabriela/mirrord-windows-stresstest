# mirrord Windows stress test

**A stress suite for [mirrord](https://github.com/metalbear-co/mirrord) on Windows.** It runs small self-checking programs under `mirrord exec`, through every injection method, and checks each one against an explicit expected outcome. When a scenario that passed on one build fails on the next, the change between those builds broke it.

It covers file system, network, DNS, incoming traffic, environment, hostname, child processes (deep trees, bursts of short-lived ones, piped stdio from Python, Node, .NET and PowerShell), concurrency, and long-running processes.

---

## Contents

**Necessary**

- **[Run it](#run-it)**: prerequisites, no cluster, your current cluster, a local kind cluster
- **[Read the results](#read-the-results)**: statuses, `summary.json`, the case folder
- **[Compare two builds](#compare-two-builds)**: the sanity check before merging
- **[What it covers](#what-it-covers)**

**Optional**

- **[Cluster rules](#cluster-rules)**: namespace, labels, limits, cleanup
- **[CI](#ci)**: the daily run, and why it's shaped the way it is
- **[Add a scenario](#add-a-scenario)**: scenario files, placeholders, the probe protocol
- **[Glossary](#glossary)**

---

## Run it

### Prerequisites

| Need | Why | Get it |
|---|---|---|
| Windows 10 or 11, x64 | mirrord's Windows layer | |
| [uv](https://docs.astral.sh/uv/) | Runs the harness (Python 3.13, `pywin32`) | `winget install astral-sh.uv` |
| Rust (stable, MSVC) | Builds the probes | [rustup](https://rustup.rs/) |
| Node.js | The `node-tree` scenario (skipped without it) | `winget install OpenJS.NodeJS` |
| `kubectl` | Only for the cluster mode | |

The .NET probe builds with the `csc.exe` every Windows install has, so no .NET SDK is needed. No admin rights are needed.

### No cluster (trace-only)

```powershell
.\run.ps1 -Mirrord C:\path\to\mirrord.exe
.\run.ps1 -Version latest            # download the latest release, SHA-256 checked
```

This runs every scenario that doesn't need a pod, in **trace-only mode**: the layer injects and installs every hook, but never connects to a cluster. The first run builds the probes into `.\bin`.

### Your current cluster

```powershell
.\run.ps1 -Version latest -Cluster current
.\run.ps1 -Mirrord .\my-build\mirrord.exe -Context <kube context>
```

- **`-Cluster current`** uses whatever `kubectl config current-context` points at. It doesn't change your kubeconfig.
- **`-Context <name>`** picks one context by name.
- **The run prints the context and namespace first,** so it's obvious where it points.
- **An expired login fails at once,** with a hint to log in again (for GKE, `gcloud auth login`).

With a cluster, the suite runs both modes: trace-only, then **cluster mode**, where a real target pod answers every hook. See [Cluster rules](#cluster-rules) for what it creates.

### A local kind cluster

```powershell
.\k8s\kind-up.ps1                    # kind inside WSL2; creates the kube context kind-mwst
.\run.ps1 -Version latest -Cluster kind
.\k8s\kind-down.ps1
```

This needs WSL2, and downloads about 500 MB the first time. It's the same script the CI's cluster tier runs. The cluster gets its own kubeconfig (`k8s\.kind\kubeconfig`), so yours stays untouched.

### The real-app tier

```powershell
.\run.ps1 -Version latest -Cluster current -Tier app
```

**An opt-in tier that runs a real .NET 10 web API under mirrord** against Redis, Postgres and a Firestore emulator in the cluster. A driver script starts the app, calls every endpoint, and checks each answer. It covers the cache, orders, documents, a mixed load burst, a token file at a Linux path, and a stolen request.

- **Needs** the .NET 10 SDK to build (`build.ps1 -App`, run for you) and runtime to run, plus a cluster.
- **Deploys** `k8s\app-fixture.yaml` next to the core fixture, with the same labels, limits and deadlines. Its pods ask for about 350 MiB in all, and are limited to about 700 MiB.
- **The documents pod downloads** a pinned, hash-checked Firestore emulator jar (72 MB) from `dl.google.com`, so the cluster needs that egress.
- **Not in the default run or CI's daily run.** It adds about 12 minutes and a 72 MB download, so CI runs it only on request (Run workflow, `app_tier`).

### Useful options

| Option | What it does |
|---|---|
| `-Only child-tree,net-local` | Runs only these scenarios (`uv run stresstest list` shows them all) |
| `-Skip node-tree` | Leaves scenarios out |
| `-Methods apc` | Only these injection methods (default: `load-library`, `apc`, `iat`) |
| `-Logs unset,trace` | Also runs with `MIRRORD_LOG=mirrord=trace` and `RUST_BACKTRACE=1`, the harder case |
| `-Mode trace-only` | Only one mode (`trace-only`, `cluster`, `both`) |
| `-Repeat 5` | Runs each case 5 times, to look for flakiness |
| `-Label my-fix` | Names the run in reports and in its folder name |
| `-RequireAll` | A missing tool (Node, csc) fails the run instead of skipping scenarios |
| `-KeepCluster` | Leaves the fixture in place for debugging; `.\cleanup.ps1` removes it |
| `-Tier app` | Runs the real-app tier instead (see above); `-Tier all` runs both |

> [!NOTE]
> **Nothing takes focus.** Every process tree starts on an inactive desktop, inside a job object that ends the whole tree when the case ends. A crash never shows a dialog: Windows' error boxes are off, and `CI=true` keeps mirrord's own crash dialog closed.

[↑ Contents](#contents)

---

## Read the results

Each case prints one line while it runs:

```
status   scenario                   case                             time  problems
pass     child-tree                 trace-only-apc-unset             4.1s
FAIL x   short-burst                trace-only-iat-unset            31.0s  took 31.0 s, bound 30 s
known ~  python-pipes               trace-only-apc-trace            95.2s  probe: FAIL pipes: Popen took 30021 ms
```

A **case** is one scenario in one mode, with one injection method and one log level. Its id reads `scenario/mode-method-log`, for example `child-tree/trace-only-apc-unset`.

| Status | Meaning | Fails the run? |
|---|---|---|
| `pass` | Every expectation held | no |
| `FAIL x` | At least one expectation broke. The problems column says which | **yes** |
| `known ~` | It failed, and the scenario lists this failure as a known issue | no |
| `FIXED?` | A known issue no longer reproduces. Check it, then remove the `known_issue` entry | no |
| `skip` | A tool it needs is missing | no (yes with `-RequireAll`) |

Each scenario also runs once **without mirrord** (`no-mirrord`) when it can. If that fails too, the problem is the machine, not mirrord.

### What every case checks

- **Exit code** equals the expected one.
- **Output** matches the scenario's patterns. Every probe ends with an `ok <probe> ...` line, and prints `FAIL <probe>: ...` when one of its own checks breaks.
- **Time:** it finishes within the scenario's bound, and a stalled case is ended at its timeout. In cluster mode, a scenario that also runs trace-only gets 90 s more for both, for its agent pod to start.
- **No panics or fast-fails** (`panicked at`, `0xC0000409`) on stderr or in any layer log.
- **No crash reports** in the case folder, unless the scenario expects a crash.
- **No leftover processes:** the whole tree exits within 20 s of the root.
- **The layer wrote a log**, so it really loaded.

### Where everything is

Each run gets a folder, `runs\<time>-<label>\` by default:

| Path | What |
|---|---|
| `summary.json` | Every case: status, problems, exit code, time, process count, leftovers, metrics |
| `summary.md` | The same as a Markdown table |
| `cases\<scenario>\<case>\` | `command.txt`, `mirrord.json`, `stdout.txt`, `stderr.txt`, the layer logs (`mirrord-layer_*`), crash reports |
| `kubectl.log` | Every kubectl call the cluster mode made |
| `cases\<scenario>\<case>\agent-failure.txt` | Only when mirrord's agent pod failed to start: its pods' end state, last log lines and events |

Probes also print **metrics**, lines like `metric spawn_ms_p95=12`. They land in `summary.json` and feed the comparison.

> [!NOTE]
> The run folder holds your local paths and your cluster's names. Don't publish it whole.

[↑ Contents](#contents)

---

## Compare two builds

**Before merging a set of changes, run the suite on the latest release and on a build with all of them, then compare.**

```powershell
.\run.ps1 -Version latest -Cluster current -Label release
.\run.ps1 -Mirrord D:\builds\combined\mirrord.exe -Cluster current -Label combined
.\compare.ps1 runs\<time>-release\summary.json runs\<time>-combined\summary.json
```

`compare.ps1` lists every difference and exits 1 on a regression:

| Change | Meaning |
|---|---|
| `REGRESSION` | Passed before, fails now |
| `slower` | Both pass, but it takes 1.5x as long and over 1 s more |
| `metric up` | A timing metric (`*_ms`, `*_us`) grew 1.5x and by over 50 |
| `still failing` | Failed in both |
| `known issue fixed?` | A known failure now passes |
| `fixed` | Failed before, passes now |
| `faster`, `new case`, `missing case` | For information |

[↑ Contents](#contents)

---

## What it covers

`uv run stresstest list` prints every scenario with its description. By path:

| Path | Scenarios |
|---|---|
| Injection and startup | `smoke-cmd`, `child-tree`, `suspended-child`, every other scenario under all three methods |
| Child processes | `child-tree`, `short-burst`, `stress-mix`, `exit-codes`, `crash-propagates`, `nonzero-exit-reports`, `spawner-envblock`, `spawner-bigenv`, `outgoing-from-child`, `continuity`, `surrogate`, `surrogate-remote`, `spawnloop`, `spawnloop-connect`, `suspendpid`, `mirrord-wrapper` |
| Piped stdio and runtimes | `python-pipes`, `python-pipes-strict`, `python-pool`, `node-tree`, `dotnet-spawn`, `powershell-children`, `powershell-start-job` |
| File system | `fs-local`, `fs-remote-read`, `fs-remote-list`, `fs-remote-write`, `fs-not-found-rule`, `fs-local-mode`, `fspaths-remote`, `fspaths-absent`, `fspaths-other-drive` |
| Network and DNS | `net-local`, `dns-loop`, `dns-loop-remote`, `outgoing-by-name`, `outgoing-by-ip`, `outgoing-from-child`, `nbconnect`, `iocp`, `hotpaths`, `http-burst` |
| TLS | `tls-get`, `tls-get-api` |
| Incoming | `incoming-steal`, `incoming-mirror` |
| Environment and hostname | `env-inherit`, `env-remote`, `hostname-remote`, `spawner-envblock` |
| Concurrency | `stress-mix`, `thread-churn`, `net-local`, `fs-local`, `fs-remote-read` |
| Long-running | `long-run`, `spawnloop-connect` |
| Benchmarks (numbers only, never pass or fail) | `envscale`, `hookbench` |
| Real app (`-Tier app`) | `app-shop`, `app-shop-steal`, `app-shop-file-exists` |
| Error codes and crashes | `last-error`, `exit-codes`, `crash-propagates`, `nonzero-exit-reports` |

> [!NOTE]
> **Remote file writes aren't supported on Windows yet.** `fs-remote-write` asserts today's behavior: the write falls back to the local disk, the pod stays untouched, and the layer logs `write mode not supported presently. falling back to original!`. When remote writes land, it fails on purpose, and its comment says what to switch.

The `fs-remote-*`, `fs-not-found-rule`, `fs-local-mode`, `outgoing-*`, `incoming-*`, `dns-loop-remote`, `env-remote` and `hostname-remote` scenarios need a pod, so they run only in cluster mode. `dns-loop` runs only trace-only. The rest run in both modes. `uv run stresstest list` shows each one's modes.

### Known issues

Some scenarios fail on mirrord releases today. Each one carries a `known_issue` entry, so it reports as `known ~` and doesn't fail the run:

| Scenario | Known issue |
|---|---|
| `python-pipes-strict` | The layer writes an "initializing file logger" line to every injected child's stderr |
| `powershell-start-job` | That line reaches the job's child PowerShell, which reports it as a failure |
| `python-pipes`, `node-tree`, `dotnet-spawn`, `powershell-children` (with `-Logs trace`) | With `MIRRORD_LOG` set, the layer writes its log into every piped child's stderr, and each such child stalls about 30 s in `CreateProcess` |
| `nonzero-exit-reports` (apc, iat) | Children that exit normally with a non-zero code are reported as "terminated unexpectedly", one crash report each |
| `fs-remote-list` | Listing a folder that exists only on the pod fails with "The system cannot find the path specified" |
| `http-burst` | About 0.2% of parallel GETs through mirrord get no answer within 20 s; the same GETs through `kubectl port-forward` all answer |
| `nbconnect` | `ignore_localhost` doesn't cover `::ffff:127.0.0.1` on a dual-stack socket: that connect goes to the pod |
| `app-shop-file-exists` | .NET `File.Exists` on a file that exists only on the pod returns false, though reading the same file works |
| `fs-local-mode`, `fs-not-found-rule` (apc, iat) | An app that exits before its layer connects leaves the internal proxy (`mirrord.exe intproxy`) running about 60 s, until "waiting for the first layer connection timed out" |
| `python-pool` | `Pool.terminate()` ends its workers, and mirrord files a crash report for each one |
| `crash-propagates` (apc, iat) | A real crash in a child writes no crash report under these two methods |

When a fix lands, the case reports `FIXED?`. Then remove the entry, so the scenario guards the fix.

[↑ Contents](#contents)

---

## Cluster rules

The cluster mode creates a small fixture for each run, and removes it when the run ends.

- **One namespace: `gabriela-debug`, on every cluster.** The run creates it if it's missing, and never touches another namespace.
- **Everything is labeled** `mwst-run=<run id>` and `app.kubernetes.io/managed-by=mwst`, mirrord's agent included (through `agent.labels`).
- **Every pod has requests, limits and `activeDeadlineSeconds`,** so the cluster ends it even if the run dies first. The target and client pods are limited to `100m` CPU and `64Mi` memory; the agent states mirrord's own defaults.
- **Cleanup runs in a `finally`,** on success, failure and Ctrl+C. It deletes everything with the run's label, waits, and prints `cluster: nothing left` or what's still there.
- **mirrord runs with `operator: false`,** so it starts its own agent.

The fixture is in `k8s\fixture.yaml`:

| Object | What it's for |
|---|---|
| `mwst-<run>-target` (pod) | The target. Runs a TCP echo (7001), a UDP echo (7002) and an HTTP server (18080), sets `MWST_REMOTE_ENV`, and holds files under `/mwst/<run>/` |
| `mwst-<run>` (service) | A DNS name for the target, for the remote DNS scenarios |
| `mwst-<run>-client` (pod) | Sends requests to the target for the incoming scenarios |
| `mwst-<run>-server` (config map) | The target's server script, `k8s\server.py` |

To remove what a crashed run left: `.\cleanup.ps1 -Cluster current -Run <run id>`, or without `-Run` for everything this suite labels in `gabriela-debug`.

[↑ Contents](#contents)

---

## CI

**The workflow (`.github/workflows/stress.yml`) tests each new mirrord release once, and any release on demand.**

- **Daily:** it checks for a release newer than the last one it tested. If there's none, it stops with "No new release since `<version>`", and nothing else runs.
- **Manual (`Run workflow`):** it always runs, on the latest release or the `version` you enter. `simulate_schedule` takes the daily path instead.
- **The last tested version** is an artifact, `tested-version`, on the last run that tested the latest release successfully. A failed run doesn't update it, so the next day tries the same release again.

Two tiers run side by side, both on GitHub-hosted `windows-2025` runners, with no secrets and no self-hosted runner:

| Tier | What runs | Covers |
|---|---|---|
| **Trace-only** | Every scenario that needs no pod, with `MIRRORD_LOG` unset and set to trace | Injection, startup, every hook's local path, child processes, piped stdio, exit codes, crashes |
| **Cluster** | Every core scenario in cluster mode, against a one-node cluster inside WSL2 (`k8s\kind-up.ps1`). Split over two runners in parallel: `http-burst` alone (about 27 minutes), and everything else | The above against a real agent, plus remote files, outgoing TCP and UDP, remote DNS, TLS, incoming steal and mirror, remote env and hostname |
| **App** (manual runs only) | The real-app tier, when you tick `app_tier` in Run workflow | A .NET 10 web API on Redis, Postgres and a Firestore emulator |

The `record` job saves the tested version only when the trace-only and cluster tiers pass.

<details>
<summary>Why the cluster runs inside WSL2, and what didn't fit</summary>

- **Docker on the Windows runners runs Windows containers only,** and mirrord's agent is a Linux container. So kind, k3d and minikube's Docker driver can't run there.
- **WSL2 works on `windows-2025`,** which has nested virtualization. The `kindest/node` image is imported as a WSL2 distro (with [oci-to-wsl](https://github.com/tg123/oci-to-wsl)), boots systemd and runs `kubeadm`. This is the route [kubernetes-client/csharp](https://github.com/kubernetes-client/csharp/blob/master/.github/workflows/buildtest.yaml) uses. It takes about 2 minutes.
- **A Linux job with kind plus a tunnel to the Windows job** needs a tunnel account and token (ngrok, Tailscale) or a best-effort free service. It would also expose the API server to the internet during the run.
- **Self-hosted runners** are out: this repo is public.
- **A known runner bug** ([runner-images#14938](https://github.com/actions/runner-images/issues/14938)) freezes about 1-2% of jobs that start WSL2. The job timeout bounds it; rerun the job if it hits.

</details>

> [!NOTE]
> GitHub turns off scheduled workflows in a public repo after 60 days without activity. Turn it back on from the Actions tab.

[↑ Contents](#contents)

---

## Add a scenario

A scenario is one TOML file in `scenarios\`. Its name must match the file name.

```toml
name = "child-tree"
description = "A process tree 3 deep and 3 wide (40 processes); every node exits 0."
paths = ["children", "injection"]
command = ["{bin}/tree.exe", "--depth", "3", "--fanout", "3"]

[expect]
stdout = ['^ok tree nodes=40\s*$']
max_seconds = 90
```

| Field | Meaning | Default |
|---|---|---|
| `name`, `description`, `paths` | What it is and which mirrord paths it presses on | required |
| `command` | The program and its arguments, run under `mirrord exec` | required |
| `modes` | `trace-only`, `cluster`, or both | both |
| `methods` | Injection methods | all three |
| `requires` | Tools it needs: `node`, `powershell`, `dotnet-spawn` | none |
| `timeout_seconds` | When a stalled case gets ended | 180 |
| `hook` | Extra steps: `incoming-steal`, `incoming-mirror`, `remote-write` (`harness\stresstest\hooks.py`) | none |
| `baseline` | Also run it once without mirrord | true if it runs in trace-only |
| `[env]` | Extra environment variables for the app | none |
| `[mirrord]` | Merged into the mirrord config for this scenario | none |
| `[expect] exit_code` | The exit code | 0 |
| `[expect] stdout`, `stdout_absent`, `stderr_absent` | Regular expressions (multiline) | none |
| `[expect] max_seconds` | Time bound | 60 |
| `[expect] crash_reports` | How many crash reports; -1 means any | 0 |
| `[expect] leftover_grace_seconds` | How long the tree may outlive the root | 20 |
| `[[known_issue]]` | `reason`, `link`, and optional `modes`, `methods`, `logs` it applies to | none |

**Placeholders** work in `command`, `[env]` and `[mirrord]`:

| Placeholder | Value |
|---|---|
| `{bin}`, `{probes}` | `.\bin` (built probes) and `.\probes` |
| `{python}`, `{node}`, `{powershell}` | The interpreters |
| `{root}` | The case folder, for files the probe writes |
| `{run}`, `{case}`, `{marker}` | The run id, the case id, and a string unique to the case |
| `{pod}`, `{pod_ip}`, `{service}`, `{namespace}` | The target, in cluster mode |

### Write a probe

Probes live in `probes\` (Rust in `probes\rust\src\bin\`, others by language). Each one checks its own work:

- **Success:** exit 0, and the last stdout line is `ok <probe> key=value ...`.
- **A broken check:** `FAIL <probe>: <expected, then seen>` on stderr, and exit 1.
- **Metrics:** stdout lines `metric <name>=<integer>`.
- **No windows, no sleeping to wait:** wait on handles or events with a deadline, and fail clearly instead of hanging.

[↑ Contents](#contents)

---

## Glossary

- **layer** — the DLL mirrord injects into the app and each child it starts. It hooks file, network, DNS, environment and process calls.
- **injection method** — how the layer gets in: `load-library` (a remote `LoadLibraryW` thread), `apc` (a queued user APC), or `iat` (a patched import table). Chosen with `--injection-method`.
- **agent** — the pod mirrord starts next to the target. It does the remote side of every hooked call.
- **trace-only mode** — the layer injects and hooks, but never connects (`MIRRORD_LAYER_TRACE_ONLY=true`). File access stays local; DNS, outgoing and incoming are off.
- **cluster mode** — a real target pod and agent answer the hooks.
- **case** — one scenario in one mode, method and log level.
- **probe** — a small program that exercises one path and checks its own result.
- **fixture** — the pods, service and config map one run creates.
