-- Example phi Lua extension: RTK + UV command integration.
-- Copy this file to ~/.phi/extensions/command-integration.lua; process calls use normal command permissions.
--
-- phi runs the built-in Bash tool through Rust (`bash -c <command>`, or bwrap + bash
-- when sandboxing is enabled). This extension therefore rewrites Bash tool input in
-- the PreToolUse lifecycle hook instead of replacing Phi's built-in Bash tool.
-- Phi authorizes both the original command and the rewritten result, so an RTK
-- transport cannot hide a configured rule such as `git -C ** push **`.

phi.register_extension({
  name = "command-integration",
  capabilities = {
    process = {
      PreToolUse = { "rtk" },
      Command = { "rtk" },
    },
  },
})

local stats = {}
local function trim(value)
  return ((value or ""):gsub("^%s+", ""):gsub("%s+$", ""))
end

local function command_output(ctx, program, args, accepted_exit_code)
  local ok, result = pcall(ctx.process.run, program, args)
  if not ok then
    return nil, tostring(result)
  end
  if not result.success and (accepted_exit_code == nil or result.exit_code ~= accepted_exit_code) then
    local reason = trim(result.stderr)
    if reason == "" then
      reason = "exit code: " .. tostring(result.exit_code)
    end
    return nil, reason
  end
  return trim(result.stdout)
end

local uv_shell_prefix = [[
phi_uv_python() {
  local program="$1" executable
  shift
  if type -P uv >/dev/null && executable="$(type -P "$program")"; then
    command uv run --no-project --no-python-downloads --python "$executable" -- "$executable" "$@"
  else
    command "$program" "$@"
  fi
}
python() { phi_uv_python python "$@"; }
python3() { phi_uv_python python3 "$@"; }
]]

local function command_tokens(command)
  local tokens = {}
  local i = 1
  local at_command = true
  local quote = nil

  while i <= #command do
    local char = command:sub(i, i)
    if quote ~= nil then
      if char == quote then
        quote = nil
      elseif char == "\\" and quote == '"' then
        i = i + 1
      end
    elseif char == "'" or char == '"' then
      quote = char
    elseif char:match("%s") then
      -- keep current command position
    elseif char == ";" or char == "&" or char == "|" or char == "(" or char == "\n" then
      at_command = true
    else
      local token = command:match("^[%w_%-%.]+", i)
      if token ~= nil then
        if at_command then
          table.insert(tokens, token)
        end
        at_command = false
        i = i + #token - 1
      else
        at_command = false
      end
    end
    i = i + 1
  end

  return tokens
end

local function should_use_uv_shim(command)
  for _, token in ipairs(command_tokens(command)) do
    if token == "python" or token == "python3" then
      return true
    end
  end
  return false
end

local function rewrite_command(ctx, original)
  local command = trim(original)
  if command == "" or command == "rtk" or command:find("^rtk%s") then
    return original
  end
  if command:find("%f[%w]find%f[%W]") or command:find("<<", 1, true) or command:find("$((", 1, true) then
    return original
  end

  local rewrite_needs_approval = 3
  local rewritten = command_output(ctx, "rtk", { "rewrite", command }, rewrite_needs_approval)
  if rewritten ~= nil and rewritten ~= "" and rewritten ~= command then
    return rewritten
  end
  return original
end

phi.register_hook("PreToolUse", function(event, ctx)
  local tool_name = event.payload.tool_name or ""
  if tool_name ~= "Bash" and tool_name ~= "bash" then
    return nil
  end

  local input = event.payload.tool_input
  if type(input) ~= "table" or type(input.command) ~= "string" then
    return nil
  end

  local original = input.command
  local rewritten = rewrite_command(ctx, original)
  if rewritten ~= original then
    local base = original:match("^%s*(%S+)")
    if base ~= nil then
      stats[base] = (stats[base] or 0) + 1
    end
  end

  if should_use_uv_shim(rewritten) then
    rewritten = uv_shell_prefix .. rewritten
  end

  if rewritten == input.command then
    return nil
  end

  input.command = rewritten
  return { updated_input = input }
end)

phi.register_tool_display("Bash", function(input, _ctx)
  if type(input) ~= "table" or type(input.command) ~= "string" then
    return nil
  end
  if input.command:sub(1, #uv_shell_prefix) == uv_shell_prefix then
    return { title = "Bash " .. trim(input.command:sub(#uv_shell_prefix + 1)) }
  end
end)

phi.register_command("rtk-stats", {
  description = "show RTK command rewrite statistics",
  handler = function(_args, ctx)
    local lines = {
      "📊 RTK Session Statistics",
      "──────────────────────────────────────────────────",
    }

    local total = 0
    for _, count in pairs(stats) do
      total = total + count
    end

    if total == 0 then
      table.insert(lines, "(No commands rewritten yet in this session)")
    else
      table.insert(lines, "Commands rewritten this session: " .. total)
      table.insert(lines, "")
      table.insert(lines, "Top commands:")
      for command, count in pairs(stats) do
        table.insert(lines, "  " .. command .. ": " .. count)
      end
    end

    local global, query_error = command_output(ctx, "rtk", { "gain" })
    if global ~= nil and global ~= "" then
      table.insert(lines, "")
      table.insert(lines, "📈 Global Statistics")
      table.insert(lines, "──────────────────────────────────────────────────")
      table.insert(lines, global)
    end

    ctx.ui.notify(table.concat(lines, "\n"))
    if query_error ~= nil then
      ctx.ui.notify("Unable to query RTK statistics:\n" .. query_error)
    end

    if ctx.hooks ~= nil and not ctx.hooks.enabled then
      ctx.ui.notify("Hooks are disabled; automatic RTK command rewriting is inactive.")
    end
  end,
})
