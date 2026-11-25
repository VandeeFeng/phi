use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ToolDisplay {
    /// Tool label shown before the result is available.
    pub title: Option<String>,
    /// Optional presentation of the invocation input, separate from its label and result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// Optional metadata displayed after the title and input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_suffix: Option<String>,
    /// Whether the result block should be expanded by default.
    pub expand: bool,
    /// Optional display content prepended to successful tool output.
    pub content: Option<String>,
}

impl ToolDisplay {
    pub fn title(title: impl Into<String>) -> Self {
        Self {
            title: Some(title.into()),
            ..Self::default()
        }
    }
}

pub trait ToolDisplayFormatter: Send + Sync {
    fn format_tool_display(&self, name: &str, args: &str) -> anyhow::Result<Option<ToolDisplay>>;
}

#[derive(Default, Clone)]
pub struct ToolDisplayRegistry {
    formatters: Vec<Arc<dyn ToolDisplayFormatter>>,
}

impl ToolDisplayFormatter for ToolDisplayRegistry {
    fn format_tool_display(&self, name: &str, args: &str) -> anyhow::Result<Option<ToolDisplay>> {
        for formatter in &self.formatters {
            match formatter.format_tool_display(name, args) {
                Ok(Some(display)) => return Ok(Some(display)),
                Ok(None) => {}
                Err(error) => tracing::warn!(tool = name, "tool display formatter failed: {error}"),
            }
        }
        Ok(None)
    }
}

impl ToolDisplayRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_formatter(mut self, formatter: Arc<dyn ToolDisplayFormatter>) -> Self {
        self.push(formatter);
        self
    }

    pub fn push(&mut self, formatter: Arc<dyn ToolDisplayFormatter>) {
        self.formatters.push(formatter);
    }

    pub(crate) fn remove_formatter(&mut self, removed: &Arc<dyn ToolDisplayFormatter>) {
        self.formatters
            .retain(|formatter| !Arc::ptr_eq(formatter, removed));
    }

    pub(crate) fn replace_formatter(
        &mut self,
        previous: &Arc<dyn ToolDisplayFormatter>,
        replacement: Arc<dyn ToolDisplayFormatter>,
    ) {
        for formatter in &mut self.formatters {
            if Arc::ptr_eq(formatter, previous) {
                *formatter = replacement.clone();
            }
        }
    }

    pub fn format_tool_display(
        &self,
        name: &str,
        args: &str,
    ) -> anyhow::Result<Option<ToolDisplay>> {
        ToolDisplayFormatter::format_tool_display(self, name, args)
    }
}

impl<F> ToolDisplayFormatter for F
where
    F: Fn(&str, &str) -> anyhow::Result<Option<ToolDisplay>> + Send + Sync,
{
    fn format_tool_display(&self, name: &str, args: &str) -> anyhow::Result<Option<ToolDisplay>> {
        self(name, args)
    }
}

impl<T> ToolDisplayFormatter for Arc<T>
where
    T: ToolDisplayFormatter + ?Sized,
{
    fn format_tool_display(&self, name: &str, args: &str) -> anyhow::Result<Option<ToolDisplay>> {
        self.as_ref().format_tool_display(name, args)
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;

    proptest::proptest! {
        #[test]
        fn tool_display_preserves_input_and_suffix(input in ".*", suffix in ".*") {
            let display = ToolDisplay {
                title: Some("label".into()),
                input: Some(input),
                title_suffix: Some(suffix),
                ..ToolDisplay::default()
            };
            let encoded = serde_json::to_value(&display).unwrap();
            let restored: ToolDisplay = serde_json::from_value(encoded).unwrap();
            proptest::prop_assert_eq!(restored, display);
        }
    }

    #[test]
    fn legacy_tool_display_without_input_remains_valid() {
        let display: ToolDisplay = serde_json::from_value(serde_json::json!({
            "title": "custom title", "expand": false, "content": null
        }))
        .unwrap();
        assert_eq!(display.input, None);
        assert_eq!(display.title_suffix, None);
    }

    #[test]
    fn continues_after_formatter_failure() {
        let registry = ToolDisplayRegistry::new()
            .with_formatter(Arc::new(|_: &str, _: &str| anyhow::bail!("broken")))
            .with_formatter(Arc::new(|_: &str, _: &str| {
                Ok(Some(ToolDisplay::title("fallback")))
            }));

        let display = registry.format_tool_display("test", "{}").unwrap();

        assert_eq!(
            display.and_then(|display| display.title).as_deref(),
            Some("fallback")
        );
    }
}
