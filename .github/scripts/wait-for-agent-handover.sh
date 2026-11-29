#!/usr/bin/env bash
# Block until the linux host of the cirun-smoke-host run on this commit
# has stopped its cirun-agent, then exit 0.
#
# cirun gives a requested runner to the first agent that polls. The
# linux host's agent is up minutes before the macOS one, so while it
# runs it takes the macOS leg's runner too. The macOS inner job `needs`
# the job running this script, so its runner is only requested once
# the linux agent is gone and the macOS agent is the one that serves it.
#
# Also returns once the linux host job has finished for any reason
# (its agent dies with the runner VM).
#
# Needs GH_TOKEN, GITHUB_REPOSITORY and GITHUB_SHA.
set -euo pipefail

HOST_JOB="${HOST_JOB:-host (linux + docker)}"
STOP_STEP="${STOP_STEP:-Stop cirun-agent}"
POLL_SECS="${POLL_SECS:-2}"

# shellcheck source=find-run.sh
. "$(dirname "$0")/find-run.sh"
run_id=$(find_run_for_commit cirun-smoke-host.yml)
echo "host run $run_id matches commit $GITHUB_SHA"

last=""
while :; do
  state=$(gh run view "$run_id" --repo "$GITHUB_REPOSITORY" --json jobs \
    --jq ".jobs[] | select(.name==\"$HOST_JOB\") |
      \"\(.status) \((.steps // []) | map(select(.name==\"$STOP_STEP\")) | first | .status // \"none\")\"")
  if [ "$state" != "$last" ]; then
    echo "${SECONDS}s $HOST_JOB job/step status: $state"
    last=$state
  fi
  case "$state" in
    "completed "*|*" completed")
      echo "linux agent stopped; the macOS agent can take the next runner"
      exit 0
      ;;
  esac
  sleep "$POLL_SECS"
done
