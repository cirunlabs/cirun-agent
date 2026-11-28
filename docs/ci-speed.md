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

## Results

See the end of this file (filled in after the runs on `ci-speed`).
