phi.register_tool("session_info", {
	description = "Get basic information about the current session",
	session_metadata = true,
	handler = function(_, ctx)
		local session = ctx.session
		if not session then
			return "No session is bound to this tool"
		end

		return {
			id = session.id(),
			name = session.name(),
			file = session.file(),
			entry_count = session.entry_count(),
		}
	end,
})
