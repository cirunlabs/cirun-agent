#!/usr/bin/env bash
# Wait for one job of the cirun-smoke-inner run on this commit to finish
# and exit with its result. Used by both legs of cirun-smoke-host.yml
# once their cirun-agent is installed.
#
#   wait-for-inner-job.sh "<inner job name>"
#
# Needs GH_TOKEN, GITHUB_REPOSITORY and GITHUB_SHA.
#
# AGENT_ID is the ID this host's cirun-agent logged at startup. A green
# inner job alone does not show that this host's agent served it, so
# after the job succeeds, the agent ID cirun wrote into the job's setup
# block ("Agent ID: ...", the agent that claimed its runner) must equal
# AGENT_ID.
#
# Three budgets: the inner run can sit pending in its concurrency group
# with no jobs yet (behind an older run whose job is held by a runner
# that is gone), so the job gets CREATE_SECS to appear. If it is then
# still queued PICKUP_SECS after it appeared, cirun never handed the
# runner to an agent, so fail fast instead of hanging; once picked up,
# it gets RUN_SECS to finish.
set -euo pipefail

JOB_NAME="$1"
AGENT_ID="${AGENT_ID:?AGENT_ID must be set}"
CREATE_SECS="${CREATE_SECS:-900}"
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
created_at=""
picked_up_at=""
last=""
while :; do
  state=$(gh run view "$run_id" --repo "$GITHUB_REPOSITORY" --json jobs \
    --jq ".jobs[] | select(.name==\"$JOB_NAME\") | \"\(.status) \(.conclusion)\"")
  if [ -z "$state" ]; then
    if [ $((SECONDS - start)) -ge "$CREATE_SECS" ]; then
      echo "::error::$JOB_NAME not created after ${CREATE_SECS}s: inner run $run_id is still pending"
      exit 1
    fi
    sleep "$POLL_SECS"
    continue
  fi
  if [ -z "$created_at" ]; then
    created_at=$SECONDS
    echo "$((SECONDS - start))s $JOB_NAME created"
  fi
  status=${state%% *}
  conclusion=${state#* }
  if [ "$state" != "$last" ]; then
    echo "$((SECONDS - start))s $JOB_NAME status=$status conclusion=$conclusion"
    last=$state
  fi
  if [ "$status" = "completed" ]; then
    if [ "$conclusion" != "success" ]; then
      echo "::error::$JOB_NAME conclusion=$conclusion"
      exit 1
    fi
    break
  fi
  if [ -z "$picked_up_at" ] && [ -n "$status" ] && [ "$status" != "queued" ]; then
    picked_up_at=$SECONDS
  fi
  if [ -z "$picked_up_at" ] && [ $((SECONDS - created_at)) -ge "$PICKUP_SECS" ]; then
    echo "::error::$JOB_NAME still queued ${PICKUP_SECS}s after it was created: cirun never dispatched the runner to an agent"
    exit 1
  fi
  if [ -n "$picked_up_at" ] && [ $((SECONDS - picked_up_at)) -ge "$RUN_SECS" ]; then
    echo "::error::timeout waiting for $JOB_NAME to finish running"
    exit 1
  fi
  sleep "$POLL_SECS"
done

# Read the job's log through the jobs API. `gh run view --log` refuses
# while any other job of the run is still in progress, which is the
# normal case here (the linux jobs run one at a time), and newer gh
# refuses to print this endpoint's output without a flag older gh lacks.
# The log can lag the completed status by a few seconds.
job_id=$(gh run view "$run_id" --repo "$GITHUB_REPOSITORY" --json jobs \
  --jq ".jobs[] | select(.name==\"$JOB_NAME\") | .databaseId")
runner=$(gh api "repos/$GITHUB_REPOSITORY/actions/jobs/$job_id" --jq .runner_name)
served_by=""
deadline=$((SECONDS + 60))
while :; do
  served_by=$(curl -fsSL -H "Authorization: Bearer $GH_TOKEN" \
    -H "Accept: application/vnd.github+json" \
    "https://api.github.com/repos/$GITHUB_REPOSITORY/actions/jobs/$job_id/logs" 2>/dev/null \
    | grep -o -m1 'Agent ID: [0-9a-f-]*' | cut -d' ' -f3 || true)
  [ -n "$served_by" ] && break
  if [ "$SECONDS" -ge "$deadline" ]; then
    echo "::error::no 'Agent ID:' line in the log of $JOB_NAME (job $job_id, runner $runner)"
    exit 1
  fi
  sleep "$POLL_SECS"
done
if [ "$served_by" = "$AGENT_ID" ]; then
  echo "$JOB_NAME (runner $runner) was served by this host's agent ($AGENT_ID)"
  exit 0
fi
echo "::error::$JOB_NAME (runner $runner) was served by agent $served_by, not this host's agent $AGENT_ID"
exit 1
