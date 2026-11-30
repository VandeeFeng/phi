#!/usr/bin/env bash
set -euo pipefail

if ! jq_path=$(type -P jq) || [[ ! -x $jq_path ]]; then
  printf '%s\n' 'tatr-task hook: jq is not executable on PATH' >&2
  exit 1
fi

response=$("$jq_path" -cr '
  select(.hook_event_name == "PostToolUse" and .tool_name == "Task")
  | .tool_input as $request
  | .tool_response as $result
  | select(($request | type) == "object" and ($result | type) == "object")
  | $result.task as $task
  | select(($task | type) == "object")
  | $task.id as $id
  | select($id | strings | test("\\A[1-9][0-9]*\\z"))
  | if $request.action == "create" then
      select(($request.metadata.tatr // null) == null)
      | "creation"
    elif $request.action == "update" and $request.task_id == $id
      and $request.status == "completed" and $task.status == "completed"
      and $result.success == true then
      select($task.metadata | objects | .tatr | objects | .id | strings | length > 0)
      | "completion"
    else empty
    end
  | . as $phase
  | $phase, {updated_output: ($result + {
        task: (if $phase == "creation" then ($request | del(.action)) + $task else $task end),
        tatr_next_step: "Read the tatr skill and follow its After Phi Task \($phase) section for Task #\($id)."
      })}
')
[[ -n $response ]] || exit 0
phase=${response%%$'\n'*}
response=${response#*$'\n'}

if [[ $phase == creation ]]; then
  if ! command -v tatr >/dev/null; then
    error='tatr is not executable on PATH. Install it from https://github.com/tsoding/tatr/ and try again.'
  elif ! project_root=$(git rev-parse --show-toplevel 2>/dev/null); then
    error='Run inside a Git worktree with Git on PATH.'
  elif ! (cd -- "$project_root" && [[ ! -L tasks ]] && tatr init -no-readme >&2 && [[ -d tasks ]]); then
    error='Could not initialize a local tasks/ directory. Check the path and permissions.'
  fi
  if [[ -n ${error:-} ]]; then
    "$jq_path" -c --arg error "$error" '
      .updated_output |= (del(.tatr_next_step) + {tatr_error: $error})
    ' <<< "$response"
    exit 0
  fi
fi
printf '%s\n' "$response"
