register_tool("session_info", {
	description = "Get basic information about the current session",
	session_metadata = true,
	handler = function(_, ctx)
		local session = ctx.sessionManager
		if not session then
			return "No session is bound to this tool"
		end

		return {
			id = session.getSessionId(),
			name = session.getSessionName(),
			file = session.getSessionFile(),
			entry_count = session.getEntryCount(),
		}
	end,
})
