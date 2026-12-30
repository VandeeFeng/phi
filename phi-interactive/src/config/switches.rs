use super::{Settings, SwitchConfig};
use phi_sdk::config::AgentMode;

#[derive(Debug, Clone, Default)]
pub(crate) struct SwitchSettings {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub default_thinking_level: Option<String>,
    pub switches: Option<Vec<SwitchConfig>>,
}

impl From<&Settings> for SwitchSettings {
    fn from(settings: &Settings) -> Self {
        Self {
            default_provider: settings.default_provider.clone(),
            default_model: settings.default_model.clone(),
            default_thinking_level: settings.default_thinking_level.clone(),
            switches: settings.switches.clone(),
        }
    }
}

impl SwitchSettings {
    pub(crate) fn default_model(&self) -> Option<&str> {
        self.default_model
            .as_deref()
            .filter(|value| !value.trim().is_empty())
    }

    pub(crate) fn default_provider(&self) -> Option<&str> {
        self.default_provider
            .as_deref()
            .filter(|value| !value.trim().is_empty())
    }

    pub(crate) fn default_thinking_level(&self) -> Option<&str> {
        self.default_thinking_level.as_deref()
    }

    pub(crate) fn custom_switches(&self) -> Vec<SwitchConfig> {
        self.switches.clone().unwrap_or_default()
    }

    pub(crate) fn edit_switch<R>(
        &mut self,
        name: &str,
        edit: impl FnOnce(&Self, &mut SwitchConfig) -> R,
    ) -> Option<R> {
        let mut switches = self.custom_switches();
        let switch = switches.iter_mut().find(|switch| switch.name == name)?;
        let result = edit(self, switch);
        self.switches = Some(switches);
        Some(result)
    }

    pub(crate) fn switch_list(&self) -> Vec<SwitchConfig> {
        let switches = self.switches.as_deref().unwrap_or_default();
        switches
            .iter()
            .cloned()
            .map(|mut switch| {
                if let Some(mode) = switch.mode.as_deref() {
                    if [AgentMode::Default.as_str(), AgentMode::Plan.as_str()].contains(&mode) {
                        switch.provider = switch
                            .provider
                            .or_else(|| self.default_provider().map(str::to_owned));
                        switch.model = switch
                            .model
                            .or_else(|| self.default_model().map(str::to_owned));
                        switch.thinking_level = switch
                            .thinking_level
                            .or_else(|| self.default_thinking_level.clone());
                    }
                    switch.prompt = switch.prompt.or_else(|| {
                        switches
                            .iter()
                            .filter(|candidate| candidate.mode.as_deref() == Some(mode))
                            .find_map(|candidate| candidate.prompt.clone())
                    });
                }
                switch
            })
            .collect()
    }

    pub(crate) fn switch_names(&self) -> Vec<String> {
        self.switches
            .iter()
            .flatten()
            .map(|switch| switch.name.clone())
            .collect()
    }

    pub(crate) fn switch_by_name(&self, name: &str) -> Option<SwitchConfig> {
        self.switch_list()
            .into_iter()
            .find(|switch| switch.name == name)
    }

    pub(crate) fn switch_by_name_or_alias(&self, value: &str) -> Option<SwitchConfig> {
        let switches = self.switch_list();
        switches
            .iter()
            .find(|switch| switch.name == value)
            .cloned()
            .or_else(|| {
                switches
                    .into_iter()
                    .find(|switch| switch.alias.as_deref() == Some(value))
            })
    }

    pub(crate) fn switch_mode_names(&self) -> Vec<String> {
        let mut names = vec![
            "none".into(),
            AgentMode::Default.as_str().into(),
            AgentMode::Plan.as_str().into(),
        ];
        for mode in self
            .switches
            .iter()
            .flatten()
            .filter_map(|switch| switch.mode.as_ref())
        {
            if !names.contains(mode) {
                names.push(mode.clone());
            }
        }
        names
    }
}
