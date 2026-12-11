//! The daemon reapplies the same rules as a standalone client, including
//! for an older client, a script, or a request served from the cache.
use crate::native_client::projects::ProjectsState;
use serde_json::Value;
use std::path::Path;
use std::sync::Mutex;

pub(super) struct ProjectGate(Mutex<ProjectsState>);

impl ProjectGate {
    pub(super) fn local() -> Self {
        let hub = crate::instance::hub_dir();
        Self(Mutex::new(ProjectsState::new(
            crate::tenant::projects_path(),
            hub.join("config.json"),
            hub.join("tenants"),
        )))
    }

    pub(super) fn check(
        &self,
        server: &str,
        tool: &str,
        args: &Value,
        root: Option<&Path>,
    ) -> Result<Option<[u8; 32]>, String> {
        let mut projects = self.0.lock().map_err(|_| "Project policies unavailable")?;
        projects.refresh()?;
        // The daemon's own cwd is never the caller's project. A missing
        // workspace cannot authorize access to a project-owned server.
        let directory = root
            .filter(|path| path.is_absolute())
            .and_then(Path::to_str);
        if root.is_some() && directory.is_none() {
            return Err("Expected an absolute UTF-8 project directory".into());
        }
        let project = match directory {
            Some(path) => projects.resolve_project(None, Some(path), "")?,
            None => {
                projects.assert_projects_present_for_tenants()?;
                None
            }
        };
        projects.enforce_project_policy(project, server, tool, args, directory, "")?;
        Ok(project.map(|(_, policy)| policy.policy_digest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn current_project_rules_apply_without_a_client_snapshot() {
        let dir = std::env::temp_dir().join(format!("hub-daemon-gate-{}", std::process::id()));
        let workspace = dir.join("demo");
        std::fs::create_dir_all(&workspace).unwrap();
        let file = dir.join("projects.json");
        let gate = ProjectGate(Mutex::new(ProjectsState::new(
            file.clone(),
            dir.join("config.json"),
            dir.join("tenants"),
        )));
        let save = |account: &str| {
            std::fs::write(&file, json!({"projects":{"demo":{
            "workspaces":[workspace], "allowedServers":["ledger"], "ownedServers":["ledger"],
            "pinnedArgs":{"ledger":{"account_id":account}}
        }}}).to_string()).unwrap()
        };
        save("one");
        let args = json!({"account_id":"one"});
        let initial = gate
            .check("ledger", "read", &args, Some(&workspace))
            .unwrap();
        assert_eq!(
            initial,
            gate.check("ledger", "read", &Value::Null, Some(&workspace))
                .unwrap()
        );
        assert!(gate.check("ledger", "read", &args, None).is_err());
        assert!(gate.check("ledger", "read", &args, Some(&dir)).is_err());
        assert!(gate
            .check("other", "read", &args, Some(&workspace))
            .is_err());
        save("another");
        assert_ne!(
            initial,
            gate.check("ledger", "read", &Value::Null, Some(&workspace))
                .unwrap()
        );
        assert!(gate
            .check("ledger", "read", &args, Some(&workspace))
            .is_err());
        std::fs::write(&file, "{").unwrap();
        assert!(gate
            .check("ledger", "read", &args, Some(&workspace))
            .is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
