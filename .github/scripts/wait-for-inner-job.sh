#!/usr/bin/env bash
# Wait for one job of the cirun-smoke-inner run on this commit to finish
# and exit with its result. Used by both legs of cirun-smoke-host.yml
# once their cirun-agent is installed.
#
#   wait-for-inner-job.sh "<inner job name>"
#
# Needs GH_TOKEN, GITHUB_REPOSITORY and GITHUB_SHA.
#
# AGENT_ID is the ID this host's cirun-agent logged at startup. Any
# agent on the same cirun account can take the inner job, so a green
# inner job alone does not show that the agent built from this commit
# served it. After the job succeeds, its log ("Agent ID: ...") is
# compared with AGENT_ID; a mismatch fails.
#
# Two budgets: if the job is still queued PICKUP_SECS after the agent
# came up, cirun never handed the runner to an agent, so fail fast
# instead of hanging; once picked up, it gets RUN_SECS to finish.
#
# AFTER_JOB names a job of the same inner run that JOB_NAME `needs`.
# Until it has finished, JOB_NAME cannot be queued, so the pickup
# budget starts only once AFTER_JOB has succeeded.
set -euo pipefail

JOB_NAME="$1"
AGENT_ID="${AGENT_ID:?AGENT_ID must be set}"
PICKUP_SECS="${PICKUP_SECS:-120}"
RUN_SECS="${RUN_SECS:-600}"
POLL_SECS="${POLL_SECS:-2}"

# shellcheck source=find-run.sh
. "$(dirname "$0")/find-run.sh"
run_id=$(find_run_for_commit cirun-smoke-inner.yml)
echo "inner run $run_id matches commit $GITHUB_SHA"

job_state() {
  gh run view "$run_id" --repo "$GITHUB_REPOSITORY" --json jobs \
    --jq ".jobs[] | select(.name==\"$1\") | \"\(.status) \(.conclusion)\""
}

if [ -n "${AFTER_JOB:-}" ]; then
  echo "waiting for '$AFTER_JOB' to finish before $JOB_NAME can be queued"
  while :; do
    state=$(job_state "$AFTER_JOB")
    if [ "${state%% *}" = "completed" ]; then
      if [ "${state#* }" != "success" ]; then
        echo "::error::$AFTER_JOB conclusion=${state#* }"
        exit 1
      fi
      echo "$AFTER_JOB finished after ${SECONDS}s"
      break
    fi
    sleep "$POLL_SECS"
  done
fi

start=$SECONDS
picked_up_at=""
last=""
while :; do
  state=$(job_state "$JOB_NAME")
  status=${state%% *}
  conclusion=${state#* }
  if [ "$state" != "$last" ]; then
    echo "$((SECONDS - start))s $JOB_NAME status=$status conclusion=$conclusion"
    last=$state
  fi
  if [ "$status" = "completed" ]; then
    break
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

# Which agent served the job is checked whatever the job's result, so
# a failing inner job still shows whether routing worked. The per-job
# log API is used because `gh run view --log` refuses while other jobs
# of the run are still going. The log can lag the completed status by
# a few seconds.
job_id=$(gh run view "$run_id" --repo "$GITHUB_REPOSITORY" --json jobs \
  --jq ".jobs[] | select(.name==\"$JOB_NAME\") | .databaseId")
served_by=""
deadline=$((SECONDS + 60))
while [ -z "$served_by" ] && [ "$SECONDS" -lt "$deadline" ]; do
  served_by=$(curl -fsSL -H "Authorization: Bearer $GH_TOKEN" \
      "https://api.github.com/repos/$GITHUB_REPOSITORY/actions/jobs/$job_id/logs" 2>/dev/null \
    | grep -o -m1 'Agent ID: [0-9a-f-]*' | cut -d' ' -f3 || true)
  [ -n "$served_by" ] || sleep "$POLL_SECS"
done
rc=0
if [ "$served_by" = "$AGENT_ID" ]; then
  echo "$JOB_NAME was served by this host's agent ($AGENT_ID)"
else
  echo "::error::$JOB_NAME was served by agent '${served_by:-unknown}', not this host's agent $AGENT_ID"
  rc=1
fi
if [ "$conclusion" != "success" ]; then
  echo "::error::$JOB_NAME conclusion=$conclusion"
  rc=1
fi
exit "$rc"
