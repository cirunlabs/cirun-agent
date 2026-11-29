# Sourced by the smoke-test wait scripts. Needs GH_TOKEN,
# GITHUB_REPOSITORY and GITHUB_SHA; POLL_SECS (default 2).
#
#   run_id=$(find_run_for_commit <workflow file>)
#
# Several runs of one workflow can exist for a commit (a push run plus
# workflow_dispatch runs, or a re-run of an old push run, which keeps
# its original created_at). The newest by created_at may be an
# already-finished run: a waiter would then act on the wrong run.
# Prefer a run that is still active; otherwise take the most recently
# updated one. The run is created by the same push or dispatch, so it
# normally exists on the first try; give up after 90 s.
find_run_for_commit() {
  local workflow="$1" id="" deadline=$((SECONDS + 90))
  while :; do
    id=$(gh run list --repo "$GITHUB_REPOSITORY" \
      --workflow "$workflow" --commit "$GITHUB_SHA" \
      --limit 20 --json databaseId,status,updatedAt \
      --jq '((map(select(.status != "completed")) | sort_by(.updatedAt) | last) // (sort_by(.updatedAt) | last)) | .databaseId // empty')
    if [ -n "$id" ]; then
      echo "$id"
      return 0
    fi
    if [ "$SECONDS" -ge "$deadline" ]; then
      echo "::error::no $workflow run found for $GITHUB_SHA" >&2
      return 1
    fi
    sleep "${POLL_SECS:-2}"
  done
}
