#!/usr/bin/env bash
# Wait for one job of the cirun-smoke-inner run on this commit to finish
# and exit with its result. Used by both legs of cirun-smoke-host.yml
# once their cirun-agent is installed.
#
#   wait-for-inner-job.sh "<inner job name>"
#
# Needs GH_TOKEN, GITHUB_REPOSITORY and GITHUB_SHA.
#
# Two budgets: if the job is still queued PICKUP_SECS after the agent
# came up, cirun never handed the runner to an agent, so fail fast
# instead of hanging; once picked up, it gets RUN_SECS to finish.
set -euo pipefail

JOB_NAME="$1"
PICKUP_SECS="${PICKUP_SECS:-120}"
RUN_SECS="${RUN_SECS:-600}"
POLL_SECS="${POLL_SECS:-2}"

# Several inner runs can exist for one commit (a push run plus
# workflow_dispatch runs, or a re-run of an old push run, which keeps
# its original created_at). The newest by created_at may be an
# already-finished run: the host would then exit at once and tear down
# the agent while it is serving the run that is actually waiting.
# Prefer a run that is still active; otherwise take the most recently
# updated one. The inner run is created by the same push, so it
# normally exists on the first try.
run_id=""
deadline=$((SECONDS + 90))
while [ -z "$run_id" ]; do
  run_id=$(gh run list --repo "$GITHUB_REPOSITORY" \
    --workflow cirun-smoke-inner.yml --commit "$GITHUB_SHA" \
    --limit 20 --json databaseId,status,updatedAt \
    --jq '((map(select(.status != "completed")) | sort_by(.updatedAt) | last) // (sort_by(.updatedAt) | last)) | .databaseId // empty')
  if [ -z "$run_id" ]; then
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "::error::no cirun-smoke-inner run found for $GITHUB_SHA"
      exit 1
    fi
    sleep "$POLL_SECS"
  fi
done
echo "inner run $run_id matches commit $GITHUB_SHA"

start=$SECONDS
picked_up_at=""
last=""
while :; do
  state=$(gh run view "$run_id" --repo "$GITHUB_REPOSITORY" --json jobs \
    --jq ".jobs[] | select(.name==\"$JOB_NAME\") | \"\(.status) \(.conclusion)\"")
  status=${state%% *}
  conclusion=${state#* }
  if [ "$state" != "$last" ]; then
    echo "$((SECONDS - start))s $JOB_NAME status=$status conclusion=$conclusion"
    last=$state
  fi
  if [ "$status" = "completed" ]; then
    [ "$conclusion" = "success" ] && exit 0
    echo "::error::$JOB_NAME conclusion=$conclusion"
    exit 1
  fi
  if [ -z "$picked_up_at" ] && [ -n "$status" ] && [ "$status" != "queued" ]; then
    picked_up_at=$SECONDS
  fi
  if [ -z "$picked_up_at" ] && [ $((SECONDS - start)) -ge "$PICKUP_SECS" ]; then
    echo "::error::$JOB_NAME still queued after ${PICKUP_SECS}s: cirun never dispatched the runner to an agent"
    exit 1
  fi
  if [ -n "$picked_up_at" ] && [ $((SECONDS - picked_up_at)) -ge "$RUN_SECS" ]; then
    echo "::error::timeout waiting for $JOB_NAME to finish running"
    exit 1
  fi
  sleep "$POLL_SECS"
done
