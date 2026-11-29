# CI speed: where the time goes

Measured from the step timings and logs of the last push to `main`
(all six workflows started within 2 s of the push; runner queue time was
1-2 s for every GitHub-hosted job, so queueing is not a factor).

| Workflow / job | Wall time | Where the time goes |
|---|---|---|
| Lint | 21 s | clippy 15 s (no cache) |
| Build | 49 s | `cargo build` 41 s, cold every time (no cache step) |
| Test Service Installation, ubuntu | 94 s | release build 54 s (cold), fmt + clippy again 13 s, fixed `sleep 5` + `sleep 3` |
| Test Service Installation, macOS | 149 s | release build 80 s (cold), clippy 21 s, toolchain action 12 s + cache save 17 s, same sleeps |
| ci-docker, ubuntu | 52 s | clippy 20 s + build 15 s (cold, 174 crates compiled) |
| ci-docker, macOS | 285 s | **colima boot 207 s**, clippy 27 s, build 21 s, cache save 13 s |
| cirun-smoke-host, linux | 118 s | release build 34 s on a cache *hit*, wait for inner job 58 s |
| cirun-smoke-host, macOS | 369 s | **colima boot 266 s** (brew 33 s, first VM boot 104 s, colima restarts the VM, second boot ~95 s), release build 70 s on a cache hit |
| cirun-smoke-inner (both jobs) | 113 s | queued 79 s until the linux host's agent is up, then 34 s run, of which 31 s is the `docker reachable` loop timing out |

## Findings

1. **The cargo cache is broken on a hit.** Rust 1.100 uses cargo's new
   build-dir layout (`target/<profile>/build/<pkg>/<hash>/`).
   `Swatinem/rust-cache` v2.9.1 cleans that folder before saving by
   cutting each name at its last `-`, so every package with a hyphen in
   its name (`proc-macro2`, `serde_core`'s dependents, ...) is deleted
   from the cache. The smoke-host linux job hit the cache and still
   compiled 95 of 155 crates. Reproduced locally by running the same
   cleaning logic on a local build: 95 crates rebuild afterwards. With
   the v2.9.3 logic (upstream issue #370, fixed by matching the bare
   package name first) only the agent crate rebuilds. The broken caches
   keep their keys, so the prefix key is bumped to force fresh ones.
2. **Caches older than 7 days are gone.** GitHub evicts caches not used
   for 7 days; the push before this one was 16 days earlier, so ci-docker
   and Test Service Installation found no cache at all. Nothing to fix in
   CI; a warm push is the normal case, a cold push costs one full build.
3. **colima in ci-docker is not used.** The 145-154 unit tests finish in
   0.1-0.2 s and none of them talks to a docker daemon; the two binary
   smoke steps (`--help`, `--executors kata`) exit before the agent
   probes docker (`src/main.rs`: the executor filter is parsed and
   rejected before `CirunClient::new` probes the executors). The 207 s colima boot
   proves nothing in that job.
4. **The macOS smoke leg is not exercised end to end.** In every
   successful `cirun-smoke-inner` run checked (5 runs), *both* inner
   jobs, including `inner (mac docker)`, ran on the linux host's agent
   (same Agent ID, `Agent OS: linux`). cirun hands the runner to the
   first agent that polls, and the linux agent is up ~4 min before the
   macOS one. The macOS host then finds `inner-mac` already finished.
   So the macOS leg today proves only: the macOS build installs as a
   launchd service, detects colima's docker, and polls the cirun API.
   Making it prove that a macOS agent picks up a linux docker runner
   needs a way to pin a pool to one agent, which is cirun backend
   behaviour, not something this repo's CI can change.
5. **The inner docker checks always pass, even when docker is broken.**
   In both inner jobs `docker info` fails with
   `dial unix /var/run/docker.sock: no such file or directory`, 30 times,
   and `docker run hello-world` fails too, but both steps end in
   `| head`, and the default `bash -e` shell has no `pipefail`, so the
   step reports success. The container is started with
   `extra_config.privileged: true`, which the runner image documents as
   docker-in-docker; the daemon never comes up. Root cause is in how the
   runner container is started (agent or image), i.e. product
   behaviour, so it is reported here, not changed. The 31 s wait is a
   symptom of it: with a working daemon the loop exits in a second or two.
6. **Smaller waits.** The host wait loops sleep 5 s before every check,
   including the first; Test Service Installation has a fixed `sleep 5`
   before reading logs; the runner image (~15 s of the 19 s container
   start) is pulled only when the agent runs `docker run`, after the
   build and agent start, although it could be pulled during the build.
7. **Duplicated work.** fmt + clippy run in Lint, ci-docker (both OSes)
   and again in Test Service Installation (both OSes, release profile;
   the code has no `debug_assertions`-dependent paths, so the lints are
   the same). Build repeats ci-docker's linux build + test. Duplicates
   cost runner minutes but not wall time, since jobs run in parallel.
8. **Not worth doing here.** cargo-nextest: the tests take 0.1 s.
   Building the binary once and sharing it as an artifact: with a
   working cache the agent crate rebuilds in ~5 s, less than an artifact
   upload + download, and it would serialise jobs that now run in parallel.
   Runner queue time: 1-2 s.
9. **The smoke test can pass on another agent.** In the first run on
   `ci-speed`, both inner jobs were served by an agent that was neither
   of that run's two agents, and started before that run's linux agent
   was up. Any agent on the same cirun account can take the runner, and
   the host only checked that the inner job went green. The wait script
   now compares the `Agent ID` in the inner job's log with the host's
   own agent: a mismatch fails the linux leg, and is a warning on the
   macOS leg (finding 4 means it would always fail there).
10. **Toolchain download, 6-11 s per job.** Rust 1.100.1 came out on
    2026-11-25; the runner images still ship 1.100.0, so
    `dtolnay/rust-toolchain@stable` downloads it in every job. Using the
    preinstalled toolchain would save this, at the cost of testing
    against the runner image's Rust (days behind a new stable) instead
    of the newest stable. Not changed: that is a policy choice.
11. **macOS runner queue.** In the first `ci-speed` round, macOS jobs
    queued 40-84 s (several macOS jobs at once on the account's macOS
    concurrency limit); in the second round 1-3 s. Not controllable from
    the workflows beyond running fewer macOS jobs at once.

## Changes (lowest effort first)

1. rust-cache v2.9.1 -> v2.9.3 everywhere, new prefix key; add the cache
   to Lint, Build and Test Service Installation (which used unpinned
   `actions-rs/*` and `setup-rust-toolchain@v1`); all actions pinned to
   commit SHAs.
2. ci-docker: drop colima from the macOS leg (finding 3).
3. Test Service Installation: drop the duplicate fmt + clippy, wait for
   the agent's first log line instead of `sleep 5`.
4. cirun-smoke-host: pull the runner image during the build; poll the
   inner job every 2 s from the first second, with the same 2 min pickup
   and 10 min run budgets, in one shared script for both legs.
5. cirun-smoke-host: check that this host's agent served the inner job
   (finding 9).

## Results

Runs on `ci-speed`, same commit, dispatched together. "Cold" is the
first run on the new cache key (equal to a push after the caches were
evicted); "warm" is the normal case. Job run time, excluding queue,
unless noted.

| Job | Before (main) | After, cold | After, warm |
|---|---|---|---|
| Lint | 21 s | 40 s | 23 s |
| Build | 49 s | 51 s | 15 s |
| Test Service Installation, ubuntu | 94 s | 74 s | 35 s |
| Test Service Installation, macOS | 149 s | 125 s | 35 s |
| ci-docker, ubuntu | 52 s | 68 s | 29 s |
| ci-docker, macOS | 285 s | 117 s | 23 s |
| cirun-smoke-host, linux | 118 s | 76 s* | 99 s |
| cirun-smoke-host, macOS | 369 s | 481 s | 296 s |
| cirun-smoke-inner (workflow, incl. queue) | 113 s | 62 s* | 97 s |

\* served by a foreign agent (finding 9), so not a valid measurement.

Push to all green: ~6 min before, ~5 min after, set by the macOS smoke
leg. Without it, ~100 s.

## What is still above 1 minute, and why

- **cirun-smoke-host, macOS (~5 min).** colima boot under TCG
  emulation: 245 s in the warm run. Nested virtualisation is not
  available on hosted macOS runners, so there is no faster docker
  daemon to boot there. What this leg proves today is only that the
  macOS agent installs, sees docker and polls cirun (finding 4); the
  part that would need docker, serving a runner, never happens. Options
  for the owner: (a) keep it as is; (b) drop colima from it and keep the
  launchd install + API poll check, ~40 s; (c) make the leg real first,
  which needs cirun to route a pool to a specific agent (product).
- **cirun-smoke-host linux / cirun-smoke-inner (~100 s).** Warm
  timeline from push: 27 s job setup + toolchain + cache + build,
  6 s agent start (it installs and starts meda even though only docker
  is used: product behaviour), ~9 s container start, ~14 s until the
  GitHub runner in the container registers (the image downloads the
  runner at start: image behaviour), then the inner job: 31 s of it is
  the docker-in-docker wait that times out (finding 5, product/image),
  plus ~4 s for the host to see completion and check the agent ID.
  With finding 5 fixed this is ~65 s; with the toolchain download
  (finding 10) also gone, ~55 s.

# Round 2: same coverage, less waiting

## What changed

1. **The macOS agent now serves its own inner job.** cirun gives a
   requested runner to the first agent that polls, and has no way to
   pin a pool to one agent (the agent sends its ID, OS and executors;
   cirun matches on account, runner OS and executor only). So the
   jobs are sequenced instead: the linux host stops its agent once its
   inner job is done and its container is gone, and `inner (mac
   docker)` `needs` a small gate job that waits for that step. The
   macOS inner runner is then requested while the macOS agent is the
   only one of this run still polling. Both legs now fail if another
   agent served their job (before, the macOS leg only warned, and in
   every run it was the linux agent).
2. **The inner docker checks fail when docker fails.** No `| head`
   hiding the exit code, no 30 s wait loop (the image's entrypoint
   already waits for dockerd before the job starts). On failure the
   step prints the socket, capabilities, iptables probe and dockerd
   log.
3. **New checks.** The linux agent must remove the runner container
   within 60 s of the inner job finishing (it does, in 2-3 s). The
   macOS agent must report docker as reachable. The serving agent and
   the cleanup are checked even when the inner job fails.
4. **colima on macOS** (still a full docker VM, still TCG because hosted
   macOS runners have no Hypervisor.framework):
   - aarch64 guest instead of an emulated x86_64 one. lima always picks
     `accel=hvf` and `-cpu host` for a same-arch guest, so qemu is
     called through a wrapper (`$QEMU_SYSTEM_AARCH64`, lima's override
     for the qemu binary) that swaps them for `accel=tcg` and
     `max,pauth-impdef=on`.
   - No second boot: colima rebooted the VM because `docker info` as
     the VM user failed (its ssh session predates the docker group
     membership). A lima provision script opens the socket to VM
     users, so the check passes.
   - Started in the background at the start of the job, during the
     cargo build; the runner image is pulled into the VM before the
     agent starts.
5. **Rust:** the runner image's preinstalled toolchain everywhere
   except Lint (which keeps `dtolnay/rust-toolchain@stable` so new
   stable lints show up). Saves the 6-11 s download. Trade-off: those
   jobs test with the image's Rust, a few days behind a new stable.
6. **The cargo cache is saved when a smoke leg fails** (it was not, so
   every rerun after a failure compiled from scratch).

Tried and dropped: caching colima's disk image (360 MB). The restore
took 18 s, slower than colima's own download (13 s).

## Docker-in-docker is broken in the runner image (product bug)

With the check fixed, `inner (linux docker)` fails, as it should.
Diagnostics from the job: the container is privileged (full bounding
set), but no dockerd was started. The image's entrypoint switches to
`iptables-legacy` and starts dockerd only if a legacy `nat` table write
works; the hosted runners' kernel (7.0, aws/azure flavours) has no
`ip_tables` module, so that probe fails, while `iptables-nft` works.
Inside colima's VM (Ubuntu 6.8 kernel, which has the module) the same
image starts dockerd and `inner (mac docker)` passes. Fix, in the
runner image's entrypoint: fall back to `iptables-nft` (and start
dockerd with it) when the legacy probe fails. Not changed here: it is
the image, which customers run. Until it is fixed the linux smoke leg
is red, which is the truthful result.

## Results (warm caches, job run time)

| Job | Before (round 1, warm) | After |
|---|---|---|
| Lint | 23 s | 17 s |
| Build | 15 s | 20-30 s |
| Test Service Installation, ubuntu | 35 s | 39-43 s |
| Test Service Installation, macOS | 35 s | 27-48 s |
| ci-docker, ubuntu | 29 s | 35-45 s |
| ci-docker, macOS | 23 s | 25-41 s |
| cirun-smoke-host, linux | 99 s | 55 s (red: image bug above) |
| cirun-smoke-inner, linux | 34 s | 2-5 s (fails at the docker check) |
| gate (wait for the linux agent to stop) | n/a | 58-121 s, waiting only |
| cirun-smoke-host, macOS | 296-500 s, served nothing | 326-730 s, serves inner-mac |
| cirun-smoke-inner, mac | 34 s (on the linux agent) | 20-28 s (on the macOS agent) |

The ubuntu/macOS build and test jobs vary by 10-20 s between identical
runs (runner hardware); they stay under a minute.

## Still above 1 minute, and why

- **cirun-smoke-host, macOS, 5.5-12 min** (3 runs: 326, 456, 730 s). Every part is emulated
  CPU work for a VM nested in a VM without hardware virtualisation:
  brew install of qemu 24-42 s, VM boot to docker ready 1 min 50 s to
  3 min 50 s, image pull and unpack 60-226 s, then the agent starts the
  runner container, which downloads and registers the GitHub runner
  under emulation, 78-165 s before the job starts, and the job itself
  18-55 s. The spread is the runner: the same commit on a slower
  macOS host took twice as long in every emulated step. The leg now also includes the time to serve its own runner,
  which it never did before. Not done, next candidates: cache the
  provisioned VM disk with the runner image already in it (keyed on
  the image digest) to skip the pull and first-boot provisioning; the
  disk includes a raw base image of the full disk size, so it needs a
  sparse-aware archive and a measurement before adopting.
- **The gate job** only waits for the linux leg; its time is not work.
