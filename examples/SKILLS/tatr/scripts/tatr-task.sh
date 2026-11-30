#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

fail() {
  printf 'tatr-task: %s\n' "$*" >&2
  exit 1
}

check_dependencies() {
  local executable
  executable=$(type -P tatr) && [[ -x $executable ]] ||
    fail 'tatr is not executable on PATH. Install it from https://github.com/tsoding/tatr/ and try again.'
  local dependency
  for dependency in git jq sed awk; do
    executable=$(type -P "$dependency") && [[ -x $executable ]] ||
      fail "$dependency is not executable on PATH"
  done
}

huid_pattern='[0-9]{8}-[0-9]{6}(-[a-zA-Z0-9-]*)?'

resolve_task() {
  local huid=$1 expected found
  [[ $huid =~ ^${huid_pattern}$ ]] || fail "Invalid HUID: $huid"
  expected="tasks/$huid/TASK.md"
  [[ -f $expected && ! -L tasks/$huid && ! -L $expected ]] ||
    fail "Missing task file or symlink: $expected"
  found=$(tatr find -path-only "$huid") || fail "Cannot resolve task: $huid"
  [[ $found == "$expected" || $found == "./$expected" ]] || fail "Unexpected task path: $found"
  printf '%s\n' "$expected"
}

converted_id() {
  local line=$1 prefix=$2 suffix=$3 marker pattern="^TASK\(($huid_pattern)\):$"
  [[ $line == "$prefix"*"$suffix" ]] || return 1
  marker=${line#"$prefix"}
  marker=${marker%"$suffix"}
  [[ $marker =~ $pattern ]] || return 1
  printf '%s\n' "${BASH_REMATCH[1]}"
}

clean_title() {
  local task_path=$1 heading text cleaned ending=''
  heading=$(sed -n '1{p;q;}' "$task_path")
  [[ $heading == '# '* ]] || return 0
  text=${heading#'# '}
  if [[ $text == *$'\r' ]]; then
    ending=$'\r'
    text=${text%$'\r'}
  fi
  cleaned=$(jq -nr --arg text "$text" '
    $text | match("[\\p{L}\\p{N}](?:.*[\\p{L}\\p{N}])?\\p{M}*").string // ""
  ')
  [[ $cleaned != "$text" ]] || return 0
  cleaned=${cleaned//\\/\\\\}
  cleaned=${cleaned//&/\\&}
  cleaned=${cleaned//|/\\|}
  sed -i "1s|.*|# ${cleaned}${ending}|" "$task_path"
}

convert() {
  local source_path=$1 line_number=$2 expected_line=$3 directory
  local prefix suffix huid task_path line index count
  local -a lines=() answers=()
  [[ $source_path != /* ]] || fail 'Use a repository-relative source path'
  source_path=./$source_path
  [[ -f $source_path && ! -L $source_path ]] || fail "Missing source file or symlink: $source_path"
  directory=$(CDPATH= cd -P -- "${source_path%/*}/" && pwd -P) || fail "Cannot resolve source directory: $source_path"
  [[ $directory == "$project_root" || $directory == "$project_root/"* ]] || fail 'Source file is outside the repository'
  source_path=${directory%/}/${source_path##*/}
  source_path=${source_path#"$project_root/"}
  [[ $line_number =~ ^[1-9][0-9]*$ ]] || fail 'Expected a positive line number'
  [[ $expected_line == *TODO:* && $expected_line != *$'\n'* ]] || fail 'Expected one complete TODO line'
  prefix=${expected_line%%TODO:*}
  suffix=${expected_line#*TODO:}

  mapfile -t lines < "$source_path"
  count=${#lines[@]}
  ((${#line_number} <= ${#count} && line_number <= count)) || fail 'Line number is out of range'
  line=${lines[line_number-1]}
  if [[ $line == "$expected_line" ]]; then
    for index in "${!lines[@]}"; do
      [[ ${lines[index]} == *TODO:* ]] || continue
      if ((index + 1 == line_number)); then
        answers+=(y)
      else
        answers+=(n)
      fi
    done
    printf '%s\n' "${answers[@]}" q | tatr todo "./$source_path" >&2 || fail 'TODO conversion failed; inspect the source and tasks/ before retrying'
    line=$(sed -n "${line_number}p" -- "$source_path")
  fi

  huid=$(converted_id "$line" "$prefix" "$suffix") || fail 'Target line does not match the expected TODO or its converted form'
  task_path=$(resolve_task "$huid")
  clean_title "$task_path"
  jq -cn --arg id "$huid" --arg source_path "$source_path" --arg task_path "$task_path" \
    '{id: $id, source_path: $source_path, task_path: $task_path}'
}

read_status() {
  awk '
    /^#/ && !header { header = 1; next }
    !header || (!properties && /^[[:space:]]*$/) { next }
    !/^[[:blank:]]*-[[:blank:]]*[[:alnum:]]+[[:blank:]]*:/ { exit }
    { properties = 1 }
    /^[[:blank:]]*-[[:blank:]]*STATUS[[:blank:]]*:/ {
      sub(/^[^:]*:[[:space:]]*/, "")
      sub(/[[:space:]]+$/, "")
      status = $0
    }
    END { print status }
  ' "$1"
}

linked_task() {
  local action=$1 huid=$2 stored_path=$3 task_path status
  task_path=$(resolve_task "$huid")
  [[ $task_path == "$stored_path" ]] || fail "Stored path does not match: $task_path"
  status=$(read_status "$task_path")
  case $status in
    OPEN|CLOSED) ;;
    *) fail "Invalid or missing status in $task_path" ;;
  esac
  if [[ $action == close && $status == OPEN ]]; then
    tatr ls -update close "$huid" >&2
    status=$(read_status "$task_path")
    [[ $status == CLOSED ]] || fail "Task did not close: $task_path"
  fi
  printf '%s\n' "$status"
}

[[ $# == 1 && ${1:-} == check || $# == 4 && ${1:-} == convert || $# == 3 && ( ${1:-} == status || ${1:-} == close ) ]] ||
  fail 'Usage: tatr-task.sh check | convert <source_path> <line_number> <expected_line> | {status|close} <huid> <task_path>'
check_dependencies
[[ $1 != check ]] || exit 0
project_root=$(git rev-parse --show-toplevel 2>/dev/null) || fail 'Run inside a Git worktree'
cd -P -- "$project_root"
project_root=$PWD
[[ -d tasks && ! -L tasks ]] || fail 'The Git worktree must have a local tasks/ directory'
case $1 in
  convert) convert "$2" "$3" "$4" ;;
  status|close) linked_task "$1" "$2" "$3" ;;
esac
