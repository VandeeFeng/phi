-- Example phi Lua extension: git worktree commands.
-- Copy this file to ~/.phi/extensions/worktree.lua; process calls use normal command permissions.

phi.register_extension({
  name = "worktree",
  capabilities = {
    process = {
      Command = { "git" },
    },
  },
})

local function trim(value)
  return (value:gsub("^%s+", ""):gsub("%s+$", ""))
end

local function run_git(ctx, args)
  local ok, result = pcall(ctx.process.run, "git", args)
  if not ok then
    ctx.ui.notify("git command failed: " .. result)
    return
  end
  local output = trim(result.success and result.stdout or result.stderr)
  if output == "" then
    output = result.success and "done" or "git command failed"
  end
  ctx.ui.notify(output)
end

local new_usage = "usage: /worktree new <branch-name> or /worktree-new <branch-name>"

local function create_worktree(args, ctx)
  local branch = trim(args)
  if branch == "" then
    ctx.ui.notify(new_usage)
    return
  end
  run_git(ctx, { "worktree", "add", "-b", branch, "../" .. branch })
end

phi.register_command("worktree", {
  description = "show git worktree status or run `worktree new <branch>`",
  arguments = { values = { "new" }, tail = "prompt" },
  actions = { new = create_worktree },
  handler = function(args, ctx)
    if args ~= "" then
      ctx.ui.notify(new_usage)
      return
    end
    run_git(ctx, { "worktree", "list" })
  end,
})

phi.register_command("worktree-new", {
  description = "create a git worktree branch",
  prompt = create_worktree,
})
