//! Generation changes for one exact process key. A restart is never a retry of a tool call.
use super::*;

impl ServerPool {
    pub(super) fn stateful(&self) -> bool {
        self.holds_state()
            || self.has_sessions()
            || self
                .procs
                .iter()
                .any(|p| p.session_events.load(Ordering::SeqCst))
    }

    fn protected(&self) -> bool {
        self.busy()
            || (!self.revoked.load(Ordering::SeqCst) && (self.holds_state() || self.has_sessions()))
    }

    pub(super) fn accepts_catalog(&self, name: &str, tools: &[ToolDef]) -> bool {
        let old = self.tools();
        old.definitions.len() == tools.len()
            && !tools.is_empty()
            && tools.iter().map(|t| &t.name).collect::<HashSet<_>>().len() == tools.len()
            && tools.iter().all(|tool| {
                old.get(&tool.name).is_some_and(|previous| {
                    crate::toolguard::tool_hash(previous) == crate::toolguard::tool_hash(tool)
                        && crate::toolguard::quarantined(pin_key(name), &tool.name).is_none()
                })
            })
    }
}

fn still_authorized(old: &ServerConfig, new: &ServerConfig) -> bool {
    // Only tuning parameters can change without altering process authority.
    // Replacing an executable, authority, isolation policy or existing secret does not.
    let mut normalized = old.clone();
    normalized.request_timeout_secs = new.request_timeout_secs;
    normalized.idle_timeout = new.idle_timeout;
    normalized.pool = new.pool;
    normalized == *new
}

impl ChildManager {
    pub fn set_exclusive(&self, names: HashSet<String>) {
        *self
            .exclusive
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = names;
    }
    pub(super) fn parallel(&self, name: &str, config: &ServerConfig, old: &ServerPool) -> bool {
        config.pool > 1
            && old.procs.len() > 1
            && config.url.is_none()
            && config.tenant.is_none()
            && !old.stateful()
            && !old.revoked.load(Ordering::SeqCst)
            && !matches!(
                pin_key(name).to_ascii_lowercase().as_str(),
                "rocketwright" | "localvault"
            )
            && !crate::proxy::controls_computer(
                pin_key(name),
                &self
                    .exclusive
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
    }
    pub(super) async fn start_gate(&self, name: &str) -> StartLock {
        self.starting
            .lock()
            .await
            .entry(name.to_string())
            .or_default()
            .clone()
    }
    pub(super) fn pending(&self) -> std::sync::MutexGuard<'_, HashMap<String, u64>> {
        self.deferred
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub async fn update_configs(&self, mut next: HashMap<String, ServerConfig>) {
        let (changed, expired) = {
            let mut current = self.configs.lock().await;
            // Keep a project instance only when the base configuration still exists.
            for key in current.keys().filter(|n| is_root_instance(n)) {
                if let Some(base) = next.get(base_server(key)).cloned() {
                    next.insert(key.clone(), base);
                }
            }
            let pools = self.pools.lock().await;
            let mut changes = Vec::new();
            let mut expired = Vec::new();
            for (name, old) in current.iter().filter(|(k, v)| next.get(*k) != Some(*v)) {
                expired.push(name.clone());
                if let Some(pool) = pools.get(name) {
                    if !next.get(name).is_some_and(|new| still_authorized(old, new)) {
                        pool.revoked.store(true, Ordering::SeqCst);
                    }
                    changes.push((name.clone(), pool.generation));
                }
            }
            *current = next;
            (changes, expired)
        };
        // A new credential or a replacement configuration can immediately recover a failed start.
        for name in expired {
            self.clear_start_failure(&name).await;
        }
        if !changed.is_empty() {
            self.bump_epoch();
        }
        for (name, generation) in changed {
            if let Err(reason) = self.reload_generation(&name, generation, false).await {
                eprintln!("[McpHub] {name}: {reason}");
            }
        }
    }

    pub async fn restart_deferred(&self) {
        let waiting = self.pending().clone();
        for (name, generation) in waiting {
            if let Err(reason) = self.reload_generation(&name, generation, false).await {
                eprintln!("[McpHub] {name}: {reason}");
            }
        }
    }

    async fn reload_generation(
        &self,
        name: &str,
        generation: u64,
        eager: bool,
    ) -> Result<Option<usize>, String> {
        let gate = self.start_gate(name).await;
        let mut failure = gate.lock().await;
        let Some(old) = self.pool(name).await else {
            self.pending().remove(name);
            return Ok(None);
        };
        if generation != old.generation {
            self.pending().retain(|n, g| n != name || *g != generation);
            return Ok(Some(old.tools().definitions.len()));
        }
        let config = self.configs.lock().await.get(name).cloned();
        if config
            .as_ref()
            .is_some_and(|cfg| self.parallel(name, cfg, &old))
        {
            self.pending().remove(name);
            let fresh = match self.try_start_pool(name, Some(&old)).await {
                Ok(pool) => pool,
                Err(_) if old.protected() && !old.revoked.load(Ordering::SeqCst) => {
                    self.pending().insert(name.to_string(), generation);
                    return Ok(None);
                }
                Err(reason) => return Err(reason),
            };
            *failure = None;
            return Ok(Some(fresh.tools().definitions.len()));
        }
        let removed = {
            let mut pools = self.pools.lock().await;
            if !pools.get(name).is_some_and(|p| Arc::ptr_eq(p, &old)) {
                return Ok(None);
            }
            if old.protected() {
                self.pending().insert(name.to_string(), generation);
                return Ok(None);
            }
            old.revoked.store(true, Ordering::SeqCst);
            // Paired with the second check on entering exchange.
            if old.busy() {
                self.pending().insert(name.to_string(), generation);
                return Ok(None);
            }
            pools.remove(name)
        };
        self.pending().remove(name);
        if let Some(pool) = removed {
            self.bump_epoch();
            pool.kill_now().await;
        }
        *failure = None;
        if eager && config.is_some() {
            return self
                .try_start_pool(name, None)
                .await
                .map(|pool| Some(pool.tools().definitions.len()));
        }
        Ok(None)
    }

    /// The caller must pass the exact key. Concurrent requests for one generation coalesce.
    pub async fn restart_server(&self, name: &str) -> Result<Option<usize>, String> {
        let generation = self
            .pool(name)
            .await
            .ok_or("Server is not running")?
            .generation;
        self.reload_generation(name, generation, true).await
    }

    /// A client might already have restarted the process during the health backoff.
    pub async fn recover_server(&self, name: &str) -> Result<usize, String> {
        if !self.has_config(name).await {
            return Err("Server is no longer configured".into());
        }
        Ok(self.ensure_pool(name).await?.tools().definitions.len())
    }
}
