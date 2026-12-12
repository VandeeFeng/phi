use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rmcp::model::CacheScope;
use serde::{Deserialize, Serialize};

use super::config::McpServerConfig;

const CACHE_SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct McpMetadataCache {
    version: u32,
    pub servers: HashMap<String, McpServerMetadata>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct McpServerMetadata {
    pub config_hash: u64,
    #[serde(default)]
    pub(crate) protocol: Option<McpProtocolHint>,
    pub tools: Option<McpCachedList<rmcp::model::Tool>>,
    pub resources: Option<McpCachedList<rmcp::model::Resource>>,
    pub prompts: Option<McpCachedList<rmcp::model::Prompt>>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum McpProtocolHint {
    Legacy,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct McpCachedList<T> {
    pub expires_at_ms: u64,
    pub scope: CacheScope,
    pub items: Vec<T>,
}

#[derive(Debug, Clone, Copy)]
pub struct McpCachePolicy {
    pub ttl_ms: u64,
    pub scope: CacheScope,
}

impl Default for McpMetadataCache {
    fn default() -> Self {
        Self {
            version: CACHE_SCHEMA_VERSION,
            servers: HashMap::new(),
        }
    }
}

impl McpCachePolicy {
    pub fn new(ttl_ms: u64, scope: CacheScope) -> Self {
        Self { ttl_ms, scope }
    }

    pub fn transient() -> Self {
        Self::new(0, CacheScope::Private)
    }
}

impl McpMetadataCache {
    pub fn load(configs: &HashMap<String, McpServerConfig>) -> Self {
        Self::load_at(&cache_path(), configs)
    }

    fn load_at(path: &Path, configs: &HashMap<String, McpServerConfig>) -> Self {
        let lock_path = path.with_extension("lock");
        if let Err(error) = CacheWriteLock::clean_idle(&lock_path) {
            tracing::warn!(%error, path = %lock_path.display(), "Failed to clean MCP cache lock");
        }
        let Ok(content) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut cache = decode_cache(&content);
        cache.retain_compatible(configs);
        cache
    }

    pub fn save_server(
        &self,
        configs: &HashMap<String, McpServerConfig>,
        server_name: &str,
    ) -> anyhow::Result<()> {
        self.save_server_at(&cache_path(), configs, server_name)
    }

    fn save_server_at(
        &self,
        path: &Path,
        configs: &HashMap<String, McpServerConfig>,
        server_name: &str,
    ) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let updated = configs
            .get(server_name)
            .filter(|config| config.metadata_cache_persistable())
            .and_then(|_| self.servers.get(server_name))
            .cloned();
        let lock_path = path.with_extension("lock");
        let _lock = CacheWriteLock::acquire(&lock_path)?;
        let mut merged = fs::read_to_string(path)
            .ok()
            .map(|content| decode_cache(&content))
            .unwrap_or_default();
        if let Some(updated) = updated {
            merged.servers.insert(server_name.to_string(), updated);
        } else {
            merged.servers.remove(server_name);
        }
        merged
            .servers
            .retain(|_, metadata| metadata.retain_reusable());
        let tmp_path = path.with_extension(format!(
            "tmp-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::write(&tmp_path, serde_json::to_vec_pretty(&merged)?)?;
        #[cfg(windows)]
        if path.exists() {
            fs::remove_file(path)?;
        }
        fs::rename(tmp_path, path)?;
        Ok(())
    }

    pub(crate) fn snapshot_for(
        &self,
        server_name: &str,
        config: &McpServerConfig,
    ) -> Option<(
        Vec<rmcp::model::Tool>,
        Vec<rmcp::model::Resource>,
        Vec<rmcp::model::Prompt>,
    )> {
        let metadata = self.metadata_for(server_name, config)?;
        let tools = reusable_items(&metadata.tools);
        let resources = config
            .expose_resources()
            .then(|| reusable_items(&metadata.resources))
            .flatten();
        let prompts = reusable_items(&metadata.prompts);
        if tools.is_none() && resources.is_none() && prompts.is_none() {
            return None;
        }
        Some((
            tools.unwrap_or_default(),
            resources.unwrap_or_default(),
            prompts.unwrap_or_default(),
        ))
    }

    pub(crate) fn has_reusable_direct_metadata(
        &self,
        server_name: &str,
        config: &McpServerConfig,
    ) -> bool {
        self.metadata_for(server_name, config)
            .is_some_and(|metadata| reusable_entry(&metadata.tools).is_some())
    }

    pub(crate) fn protocol_hint(
        &self,
        server_name: &str,
        config: &McpServerConfig,
    ) -> Option<McpProtocolHint> {
        let metadata = self.metadata_for(server_name, config)?;
        let reusable = reusable_entry(&metadata.tools).is_some()
            || reusable_entry(&metadata.resources).is_some()
            || reusable_entry(&metadata.prompts).is_some();
        reusable.then_some(metadata.protocol).flatten()
    }

    pub(crate) fn set_protocol_hint(
        &mut self,
        server_name: &str,
        config: &McpServerConfig,
        protocol: McpProtocolHint,
    ) {
        let metadata = self
            .servers
            .entry(server_name.to_string())
            .or_insert_with(|| McpServerMetadata {
                config_hash: config_hash(config),
                protocol: None,
                tools: None,
                resources: None,
                prompts: None,
            });
        if metadata.config_hash == config_hash(config) {
            metadata.protocol = Some(protocol);
        }
    }

    pub fn update_metadata(
        &mut self,
        server_name: &str,
        config: &McpServerConfig,
        tools: (Vec<rmcp::model::Tool>, McpCachePolicy),
        resources: (Vec<rmcp::model::Resource>, McpCachePolicy),
        prompts: (Vec<rmcp::model::Prompt>, McpCachePolicy),
    ) {
        let protocol = self
            .metadata_for(server_name, config)
            .and_then(|metadata| metadata.protocol);
        self.servers.insert(
            server_name.to_string(),
            McpServerMetadata {
                config_hash: config_hash(config),
                protocol,
                tools: Some(McpCachedList::new(tools.0, tools.1)),
                resources: Some(McpCachedList::new(resources.0, resources.1)),
                prompts: Some(McpCachedList::new(prompts.0, prompts.1)),
            },
        );
    }

    pub fn update_tools(
        &mut self,
        server_name: &str,
        tools: Vec<rmcp::model::Tool>,
        policy: McpCachePolicy,
    ) {
        if let Some(metadata) = self.servers.get_mut(server_name) {
            metadata.tools = Some(McpCachedList::new(tools, policy));
        }
    }

    pub fn update_resources(
        &mut self,
        server_name: &str,
        resources: Vec<rmcp::model::Resource>,
        policy: McpCachePolicy,
    ) {
        if let Some(metadata) = self.servers.get_mut(server_name) {
            metadata.resources = Some(McpCachedList::new(resources, policy));
        }
    }

    pub fn update_prompts(
        &mut self,
        server_name: &str,
        prompts: Vec<rmcp::model::Prompt>,
        policy: McpCachePolicy,
    ) {
        if let Some(metadata) = self.servers.get_mut(server_name) {
            metadata.prompts = Some(McpCachedList::new(prompts, policy));
        }
    }

    fn metadata_for(
        &self,
        server_name: &str,
        config: &McpServerConfig,
    ) -> Option<&McpServerMetadata> {
        self.servers
            .get(server_name)
            .filter(|metadata| metadata.config_hash == config_hash(config))
    }

    fn retain_compatible(&mut self, configs: &HashMap<String, McpServerConfig>) {
        self.servers.retain(|name, metadata| {
            configs.get(name).is_some_and(|config| {
                config.metadata_cache_persistable() && metadata.config_hash == config_hash(config)
            })
        });
    }
}

impl<T> McpCachedList<T> {
    fn new(items: Vec<T>, policy: McpCachePolicy) -> Self {
        Self {
            expires_at_ms: now_ms().saturating_add(policy.ttl_ms),
            scope: policy.scope,
            items,
        }
    }

    fn is_reusable(&self) -> bool {
        self.scope == CacheScope::Public && self.expires_at_ms > now_ms()
    }
}

impl McpServerMetadata {
    fn retain_reusable(&mut self) -> bool {
        self.tools = self.tools.take().filter(McpCachedList::is_reusable);
        self.resources = self.resources.take().filter(McpCachedList::is_reusable);
        self.prompts = self.prompts.take().filter(McpCachedList::is_reusable);
        self.tools.is_some() || self.resources.is_some() || self.prompts.is_some()
    }
}

fn reusable_entry<T>(entry: &Option<McpCachedList<T>>) -> Option<&McpCachedList<T>> {
    entry.as_ref().filter(|entry| entry.is_reusable())
}

fn reusable_items<T: Clone>(entry: &Option<McpCachedList<T>>) -> Option<Vec<T>> {
    reusable_entry(entry).map(|entry| entry.items.clone())
}

struct CacheWriteLock<'a> {
    file: File,
    path: &'a Path,
}

impl<'a> CacheWriteLock<'a> {
    fn acquire(path: &'a Path) -> io::Result<Self> {
        loop {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
            file.lock()?;
            if let Some(lock) = Self::current(file, path)? {
                return Ok(lock);
            }
        }
    }

    fn clean_idle(path: &'a Path) -> io::Result<()> {
        let file = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        match file.try_lock() {
            Ok(()) => drop(Self::current(file, path)?),
            Err(TryLockError::WouldBlock) => (),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        Ok(())
    }

    fn current(file: File, path: &'a Path) -> io::Result<Option<Self>> {
        // A waiting writer may have opened a lock file that has since been unlinked.
        Ok(lock_matches_path(&file, path)?.then(|| Self { file, path }))
    }
}

impl Drop for CacheWriteLock<'_> {
    fn drop(&mut self) {
        let result = lock_matches_path(&self.file, self.path).and_then(|matches| {
            if matches {
                fs::remove_file(self.path)?;
            }
            Ok(())
        });
        if let Err(error) = result {
            tracing::warn!(%error, path = %self.path.display(), "Failed to remove MCP cache lock");
        }
    }
}

#[cfg(unix)]
fn lock_matches_path(file: &File, path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    match fs::metadata(path) {
        Ok(current) => {
            let opened = file.metadata()?;
            Ok(opened.dev() == current.dev() && opened.ino() == current.ino())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn lock_matches_path(file: &File, path: &Path) -> io::Result<bool> {
    let opened = same_file::Handle::from_file(file.try_clone()?)?;
    match same_file::Handle::from_path(path) {
        Ok(current) => Ok(opened == current),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn cache_path() -> PathBuf {
    crate::utils::path::phi_config_dir().join("mcp-cache.json")
}

fn config_hash(config: &McpServerConfig) -> u64 {
    let mut hasher = DefaultHasher::new();
    match config {
        McpServerConfig::Command {
            command,
            args,
            env,
            cwd,
            expose_resources,
            ..
        } => {
            "command".hash(&mut hasher);
            command.hash(&mut hasher);
            args.hash(&mut hasher);
            sorted_keys(env).hash(&mut hasher);
            cwd.hash(&mut hasher);
            expose_resources.hash(&mut hasher);
        }
        McpServerConfig::Url {
            url,
            headers,
            auth,
            bearer_token_env,
            expose_resources,
            ..
        } => {
            "url".hash(&mut hasher);
            url.hash(&mut hasher);
            sorted_keys(headers).hash(&mut hasher);
            auth.hash(&mut hasher);
            bearer_token_env.hash(&mut hasher);
            expose_resources.hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn sorted_keys(map: &HashMap<String, String>) -> Vec<&String> {
    let mut keys = map.keys().collect::<Vec<_>>();
    keys.sort();
    keys
}

fn decode_cache(content: &str) -> McpMetadataCache {
    serde_json::from_str::<McpMetadataCache>(content)
        .ok()
        .filter(|cache| cache.version == CACHE_SCHEMA_VERSION)
        .unwrap_or_default()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_cache_cleans_idle_locks_without_disturbing_writers() {
        let dir = std::env::temp_dir().join(format!("phi-mcp-cache-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("mcp-cache.json");
        let lock_path = path.with_extension("lock");
        let config = test_config();
        let configs = HashMap::from([("server".into(), config.clone())]);
        let cache = cache_with(&config);

        let writer = std::fs::File::create(&lock_path).unwrap();
        writer.lock().unwrap();
        McpMetadataCache::load_at(&path, &configs);
        assert!(lock_path.exists());
        drop(writer);
        McpMetadataCache::load_at(&path, &configs);
        assert!(!lock_path.exists());
        assert!(!path.exists());

        cache.save_server_at(&path, &configs, "server").unwrap();
        assert!(!lock_path.exists());
        assert!(
            McpMetadataCache::load_at(&path, &configs)
                .has_reusable_direct_metadata("server", &config)
        );
        assert!(!lock_path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mcp_cache_rejects_an_obsolete_lock_handle() {
        let path = std::env::temp_dir().join(format!("phi-mcp-lock-{}", uuid::Uuid::new_v4()));
        let first = CacheWriteLock::acquire(&path).unwrap();
        let obsolete = File::open(&path).unwrap();
        drop(first);

        let replacement = CacheWriteLock::acquire(&path).unwrap();
        obsolete.lock().unwrap();
        assert!(CacheWriteLock::current(obsolete, &path).unwrap().is_none());
        assert!(path.exists());
        drop(replacement);
        assert!(!path.exists());
    }

    #[test]
    fn persisted_snapshot_filters_private_metadata_per_category() {
        let config: McpServerConfig = serde_json::from_value(serde_json::json!({
            "command": "test",
            "exposeResources": true
        }))
        .unwrap();
        let private = McpCachePolicy::new(60_000, CacheScope::Private);
        let mut cache = McpMetadataCache::default();
        cache.update_metadata(
            "server",
            &config,
            (vec![test_tool("public")], public_policy()),
            (
                vec![rmcp::model::Resource::new("file:///private", "Private")],
                private,
            ),
            (Vec::new(), private),
        );

        let snapshot = cache.snapshot_for("server", &config).unwrap();
        assert_eq!(snapshot.0[0].name, "public");
        assert!(snapshot.1.is_empty());
        assert!(snapshot.2.is_empty());

        cache.update_tools("server", vec![test_tool("private")], private);
        assert!(cache.snapshot_for("server", &config).is_none());
        assert!(!cache.has_reusable_direct_metadata("server", &config));
    }

    #[test]
    fn reusable_direct_tool_metadata_does_not_require_resources() {
        let config = test_config();
        let mut cache = McpMetadataCache::default();
        cache.update_metadata(
            "server",
            &config,
            (Vec::new(), public_policy()),
            (Vec::new(), McpCachePolicy::transient()),
            (Vec::new(), McpCachePolicy::transient()),
        );

        assert!(cache.has_reusable_direct_metadata("server", &config));
    }

    #[test]
    fn protocol_hint_is_reused_only_with_fresh_metadata() {
        let config = test_config();
        let mut cache = McpMetadataCache::default();
        cache.update_metadata(
            "server",
            &config,
            (Vec::new(), public_policy()),
            (Vec::new(), McpCachePolicy::transient()),
            (Vec::new(), McpCachePolicy::transient()),
        );
        cache.set_protocol_hint("server", &config, McpProtocolHint::Legacy);

        assert_eq!(
            cache.protocol_hint("server", &config),
            Some(McpProtocolHint::Legacy)
        );

        cache.update_tools(
            "server",
            Vec::new(),
            McpCachePolicy::new(0, CacheScope::Public),
        );
        assert_eq!(cache.protocol_hint("server", &config), None);
    }

    #[test]
    fn server_cache_merge_preserves_other_server_updates() {
        let config = test_config();
        let configs = HashMap::from([("first".to_string(), config.clone())]);
        let mut existing = McpMetadataCache::default();
        for (server, tool) in [("first", "old-first"), ("second", "newer-second")] {
            existing.update_metadata(
                server,
                &config,
                (vec![test_tool(tool)], public_policy()),
                (Vec::new(), public_policy()),
                (Vec::new(), public_policy()),
            );
        }
        let mut current = McpMetadataCache::default();
        current.update_metadata(
            "first",
            &config,
            (vec![test_tool("new-first")], public_policy()),
            (Vec::new(), public_policy()),
            (Vec::new(), public_policy()),
        );

        let dir = Path::new("/tmp").join(format!("phi-mcp-cache-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("mcp-cache.json");
        fs::write(&path, serde_json::to_vec(&existing).unwrap()).unwrap();
        current.save_server_at(&path, &configs, "first").unwrap();
        let merged = decode_cache(&fs::read_to_string(&path).unwrap());
        fs::remove_dir_all(dir).unwrap();

        assert_eq!(
            merged.servers["first"].tools.as_ref().unwrap().items[0].name,
            "new-first"
        );
        assert_eq!(
            merged.servers["second"].tools.as_ref().unwrap().items[0].name,
            "newer-second"
        );
    }

    #[test]
    fn persisted_cache_enforces_identity_scope_and_freshness() {
        let dir = Path::new("/tmp").join(format!("phi-mcp-cache-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("mcp-cache.json");
        for value in [
            serde_json::json!({ "command": "test", "env": { "PROFILE": "prod" } }),
            serde_json::json!({ "url": "https://example.com", "headers": { "X-Tenant": "prod" } }),
            serde_json::json!({ "url": "https://example.com", "bearerToken": "secret" }),
            serde_json::json!({ "url": "https://example.com", "bearerTokenEnv": "TOKEN" }),
            serde_json::json!({ "url": "https://example.com", "auth": "oauth" }),
        ] {
            let config: McpServerConfig = serde_json::from_value(value).unwrap();
            let configs = HashMap::from([("server".to_string(), config.clone())]);
            let cache = cache_with(&config);
            fs::write(&path, serde_json::to_vec(&cache).unwrap()).unwrap();
            assert!(
                McpMetadataCache::load_at(&path, &configs)
                    .servers
                    .is_empty()
            );
            cache.save_server_at(&path, &configs, "server").unwrap();
            assert!(
                decode_cache(&fs::read_to_string(&path).unwrap())
                    .servers
                    .is_empty()
            );
        }

        let config = test_config();
        let configs = HashMap::from([("server".to_string(), config.clone())]);
        cache_with(&config)
            .save_server_at(&path, &configs, "server")
            .unwrap();
        let persisted = decode_cache(&fs::read_to_string(&path).unwrap());
        fs::remove_dir_all(dir).unwrap();
        let metadata = &persisted.servers["server"];
        assert!(metadata.tools.is_some());
        assert!(metadata.resources.is_none());
        assert!(metadata.prompts.is_none());
    }

    fn cache_with(config: &McpServerConfig) -> McpMetadataCache {
        let mut cache = McpMetadataCache::default();
        cache.update_metadata(
            "server",
            config,
            (vec![test_tool("public")], public_policy()),
            (Vec::new(), McpCachePolicy::transient()),
            (Vec::new(), McpCachePolicy::new(0, CacheScope::Public)),
        );
        cache
    }

    fn public_policy() -> McpCachePolicy {
        McpCachePolicy::new(60_000, CacheScope::Public)
    }

    fn test_config() -> McpServerConfig {
        serde_json::from_value(serde_json::json!({ "command": "test" })).unwrap()
    }

    fn test_tool(name: &str) -> rmcp::model::Tool {
        let mut tool = rmcp::model::Tool::default();
        tool.name = name.to_string().into();
        tool
    }
}
