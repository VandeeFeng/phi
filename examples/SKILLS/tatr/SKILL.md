---
name: tatr
description: Use when a Phi Task result contains tatr_next_step or the user asks to link a Phi Task to tatr or close its linked task. Propose a repository TODO and TASK.md for new links. Confirm with the user before creating or closing a tatr task.
---

# tatr

- Use the task details from the hook result. If you only have a Task ID, call `Task` with `action: get` and `task_id`.
- Use repository-relative paths. The scripts locate the Git worktree root.
- Wait for explicit confirmation in chat before adding a TODO, writing `TASK.md`, or closing a tatr task. The creation hook may initialize `tasks/` before confirmation.
- Relay `tatr_error` or script errors to the user, including any install link.
- Run `tatr help` for more tatr commands.

## After Phi Task creation

1. **Propose.** Show the code file and symbol, exact `TODO:` comment, and `TASK.md` draft (context, work, and acceptance criteria). Ask if the location is unclear. Wait for approval. For manual requests, skip already linked Tasks and include any needed initialization in the proposal.
2. **Convert.** Recheck the location and add the approved comment. Pass its repo-relative path, 1-based line number, and entire line including indentation. Do not edit the file concurrently.

   ```bash
   bash scripts/tatr-task.sh convert "$source_path" "$line_number" "$expected_line"
   ```

3. **Link.** Append the approved draft to the returned `task_path`, preserving tatr properties. Store the returned `{id, source_path, task_path}` as `metadata.tatr` via `Task` with `action: update` and `task_id`. If a later step fails, reuse the existing comment and task file; do not add another TODO.

## After Phi Task completion

1. **Verify.** Confirm the Phi Task is `completed`. Use `metadata.tatr.id` as `huid` and read `metadata.tatr.task_path` and check the linked task:

   ```bash
   bash scripts/tatr-task.sh status "$huid" "$task_path"
   ```

   Stop on error or if already `CLOSED`.
2. **Ask.** Show the HUID and path. Wait for approval to close the tatr task.
3. **Close.** After approval, run:

   ```bash
   bash scripts/tatr-task.sh close "$huid" "$task_path"
   ```

   The script checks the path again and verifies `CLOSED`. Leave the Phi Task and code comment unchanged.

## Enable the example hook

1. Install under `${PHI_CONFIG_DIR:-$HOME/.phi}/skills/tatr`.
2. Select `Task` in the applicable tool allowlists. For the default selection, add `+Task` to `defaultTools`. Merge this hook into global settings, keeping other hook entries:

   ```json
   {
     "hooks": {
       "PostToolUse": [
         {
           "matcher": "Task",
           "hooks": [
             {
               "type": "command",
               "id": "tatr-task",
               "command": "bash \"${PHI_CONFIG_DIR:-$HOME/.phi}/skills/tatr/scripts/task-hook.sh\""
             }
           ]
         }
       ]
     }
   }
   ```

3. Enable workspace hook trust and run `/reload`.

Requires Git, tatr, Bash 4+, and `jq`. Loading the Skill alone does not register the hook. On unlinked Task creation, the hook runs `tatr init -no-readme` at the project root. For a manual link without the hook, run that command from the worktree root if needed after approval.
