use std::{path::Path, sync::Arc};

use rig::tool::{Tool, ToolExecutionError};

use crate::agent::tools::{
    ToolError, WriteArgs, check_perm_path, resolve_tool_path, with_file_mutation_queue,
};
use crate::permission::runtime::PermissionRuntime;
use crate::sandbox::Sandbox;

pub struct WriteTool {
    pub permission: Option<PermissionRuntime>,
    working_dir: std::path::PathBuf,
    sandbox: Arc<Sandbox>,
}

impl WriteTool {
    pub fn new(
        permission: Option<PermissionRuntime>,
        working_dir: std::path::PathBuf,
        sandbox: Arc<Sandbox>,
    ) -> Self {
        Self {
            permission,
            working_dir,
            sandbox,
        }
    }
}

impl Tool for WriteTool {
    const NAME: &'static str = "Write";

    type Error = ToolError;
    type Args = WriteArgs;
    type Output = String;

    fn description(&self) -> String {
        "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to the file to write (relative or absolute)" },
                "content": { "type": "string", "description": "Content to write to the file" }
            },
            "required": ["path", "content"]
        })
    }

    fn map_error(&self, error: ToolError) -> ToolExecutionError {
        error.into_file_feedback()
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        mut args: WriteArgs,
    ) -> Result<String, ToolError> {
        args.path = resolve_tool_path(&self.working_dir, Some(&args.path))
            .to_string_lossy()
            .into_owned();
        check_perm_path(&self.permission, "write", &args.path).await?;

        with_file_mutation_queue(args.path.clone(), async {
            let content = args.content.replace("\r\n", "\n").replace('\r', "\n");
            #[cfg(windows)]
            let content = content.replace('\n', "\r\n");
            self.sandbox
                .write_file(Path::new(&args.path), content.as_bytes(), true)
                .await
                .map_err(|error| {
                    ToolError::Msg(format!("Could not write '{}': {error}", args.path))
                })?;
            Ok(format!("Written {} bytes to {}", content.len(), args.path))
        })
        .await
    }
}
