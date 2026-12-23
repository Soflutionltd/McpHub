//! Local stdio has no native client to attach the workspace to each call.
//! Never apply this translation to the HTTP or remote transports.
use crate::native_client::projects::ProjectsState;
use crate::protocol::JsonRpcRequest;
use crate::tenant::{CallOrigin, Registry};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub struct Scope {
    projects: ProjectsState,
    cwd: Option<PathBuf>,
}

impl Scope {
    pub fn local() -> Self {
        let home = crate::instance::hub_dir();
        Self {
            projects: ProjectsState::new(
                crate::tenant::projects_path(),
                home.join("config.json"),
                home.join("tenants"),
            ),
            cwd: std::env::current_dir().ok(),
        }
    }

    pub fn bind(&mut self, req: &mut JsonRpcRequest, registry: &Registry) -> Result<(), String> {
        if req.method != "tools/call" {
            return Ok(());
        }
        let cwd = self
            .cwd
            .as_deref()
            .and_then(Path::to_str)
            .ok_or("Cannot resolve local working directory.")?;
        let name = req
            .params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let launch = CallOrigin {
            cwd: self.cwd.clone(),
            working_dir: None,
            session: None,
        };
        let isolated = registry.context(&launch)?.tenant_id().is_some();
        if !matches!(
            name,
            "mcphub_call" | "execute" | "mcphub_search" | "discover" | "mcphub_run"
        ) {
            if isolated {
                return Err("Use mcphub_call from a client workspace.".into());
            }
            return Ok(());
        }
        let run = name == "mcphub_run";
        let Some(args) = req
            .params
            .get_mut("arguments")
            .and_then(Value::as_object_mut)
        else {
            return Err("Expected tool arguments.".into());
        };
        // Preserve the established native envelope and unscoped discovery catalog.
        if !isolated && !args.contains_key("working_dir") && !args.contains_key("project") {
            return Ok(());
        }
        let mut context = match args.remove("_mcphub_context") {
            Some(Value::Object(map)) => map,
            None => Default::default(),
            _ => return Err("Invalid local context.".into()),
        };
        // Bind to the actual launcher, never to a caller-supplied cwd.
        context.insert("cwd".into(), json!(cwd));
        if let Some(dir) = args.remove("working_dir") {
            if context
                .get("working_dir")
                .is_some_and(|inner| inner != &dir)
            {
                return Err("Conflicting local working directories.".into());
            }
            context.insert("working_dir".into(), dir);
        }
        let dir = context
            .get("working_dir")
            .map(|v| {
                v.as_str()
                    .filter(|s| Path::new(s).is_absolute())
                    .ok_or("Expected an absolute working_dir.")
            })
            .transpose()?;
        let project = args.remove("project");
        let asked = project
            .as_ref()
            .map(|v| {
                v.as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("Invalid project.")
            })
            .transpose()?;
        self.projects.refresh()?;
        let resolved = self.projects.resolve_project(None, dir, cwd)?;
        if asked.is_some() && asked != resolved.map(|(name, _)| name) {
            return Err(
                "Project does not match the local workspace. Pass its absolute working_dir.".into(),
            );
        }
        let origin = CallOrigin {
            working_dir: dir.map(PathBuf::from),
            cwd: self.cwd.clone(),
            session: None,
        };
        let account = registry.context(&origin)?;
        if account.tenant_id() != resolved.and_then(|(_, cfg)| cfg.tenant.as_deref()) {
            return Err("Inconsistent local account routing.".into());
        }
        // ProjectGate checks the resolved server and actual tool arguments on every dispatch.
        if run {
            if let Some(policy) = self.projects.run_policy_for(resolved, dir, cwd, true) {
                if args
                    .get("policy")
                    .is_some_and(|existing| existing != &policy)
                {
                    return Err("Conflicting local project policies.".into());
                }
                args.insert("policy".into(), policy);
            }
        }
        args.insert("_mcphub_context".into(), Value::Object(context));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> JsonRpcRequest {
        serde_json::from_value(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"mcphub_call","arguments":{"server":"example","tool":"read","arguments":{"project":"inner"},"project":"sample","working_dir":"/fixture/site"}
        }})).unwrap()
    }

    #[test]
    fn binds_local_project_and_rejects_mismatches_before_dispatch() {
        let temp = std::env::temp_dir().join(format!("mcphub-scope-{}", std::process::id()));
        std::fs::create_dir(&temp).unwrap();
        let path = temp.join("projects.json");
        std::fs::write(&path,json!({"projects":{"sample":{"workspaces":["/fixture/site"],"tenant":"sample","credentials":{"example":{}}}}}).to_string()).unwrap();
        let registry = Registry::new(path.clone());
        let mut scope = Scope {
            projects: ProjectsState::new(path, temp.join("config.json"), temp.join("tenants")),
            cwd: Some("/fixture/app".into()),
        };
        let mut req = request();
        scope.bind(&mut req, &registry).unwrap();
        let args = &req.params["arguments"];
        assert_eq!(
            registry
                .context(&CallOrigin::from_args(args))
                .unwrap()
                .tenant_id(),
            Some("sample")
        );
        assert_eq!(args["arguments"]["project"], "inner");
        for (key, value) in [
            ("working_dir", json!("relative")),
            ("project", json!("unknown")),
            ("_mcphub_context", json!({"working_dir":"/different"})),
        ] {
            let mut req = request();
            req.params["arguments"][key] = value;
            assert!(scope.bind(&mut req, &registry).is_err());
        }
        let mut direct = request();
        direct.params["name"] = json!("example__read");
        let before = direct.params.clone();
        scope.bind(&mut direct, &registry).unwrap();
        assert_eq!(direct.params, before);
        let mut run = request();
        run.params["name"] = json!("mcphub_run");
        scope.bind(&mut run, &registry).unwrap();
        assert!(run.params["arguments"]["policy"].is_object());
        let mut wrong = request();
        wrong.params["name"] = json!("mcphub_run");
        wrong.params["arguments"]["policy"] = json!({});
        assert!(scope.bind(&mut wrong, &registry).is_err());
        scope.cwd = Some("/fixture/site".into());
        assert!(scope.bind(&mut direct, &registry).is_err());
        let mut req = request();
        let args = req.params["arguments"].as_object_mut().unwrap();
        args.remove("project");
        args.insert("working_dir".into(), json!("/fixture/outside"));
        args.insert("_mcphub_context".into(), json!({"cwd":"/fixture/outside"}));
        assert!(scope.bind(&mut req, &registry).is_err());
        std::fs::remove_dir_all(temp).unwrap();
    }
}
