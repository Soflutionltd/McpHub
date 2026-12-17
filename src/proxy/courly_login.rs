//! Local, user-confirmed handoff for a single verified sign-in template.
use super::{Context, ProxyServer, CODE_RUN};
use crate::confirm_dialog::{ask, DialogAnswer};
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

tokio::task_local! {
    pub(super) static HANDOFF: Option<Value>;
    pub(super) static PRIVATE_READ: ();
}
const DENIED: &str = "Courly sign-in not approved. Nothing was transferred.";
const MISSING: &str = "No matching recent OpenRouter sign-in for that Courly account.";
const SENDER: &str = "notifications@openrouter.ai";

fn approved_request(args: &Value) -> Option<(&str, &str, u64)> {
    let account = args["courlyAccount"].as_str()?;
    let tab = args["tab"].as_str()?;
    if args["from"] != SENDER
        || ["site", "pattern", "waitSeconds"]
            .iter()
            .any(|key| args.get(key).is_some())
        || account.len() > 254
        || !account.contains('@')
        || !account
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".@_+-".contains(&c))
        || tab.len() > 12
        || tab.strip_prefix('t')?.parse::<u32>().is_err()
    {
        return None;
    }
    Some((
        account,
        tab,
        args["maxAgeMinutes"].as_u64().unwrap_or(3).clamp(1, 3) * 60000,
    ))
}

fn match_message<'a>(rows: &'a Value, id: &str, now: u64, age: u64) -> Option<(&'a str, u64)> {
    let row = rows["results"]
        .as_array()?
        .iter()
        .filter(|r| r["account_id"] == id && r["from_address"] == SENDER)
        .max_by_key(|r| r["date"].as_u64())?;
    let date = row["date"].as_u64()?;
    if now.checked_sub(date)? >= age || row["has_attachments"] != false || row["message_count"] != 1
    {
        return None;
    }
    let value = row["subject"]
        .as_str()?
        .strip_suffix(" is your verification code")?;
    if value.len() != 6 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((value, (date + age).min(now + 60000)))
}

impl ProxyServer {
    async fn courly_read(&self, tool: &str, arguments: Value) -> Result<Value, &'static str> {
        // Use the ordinary permission gate, under the same root and session.
        let response = PRIVATE_READ
            .scope(
                (),
                Box::pin(self.handle_execute_in(
                    None,
                    json!({
                        "server":"courly", "tool":tool, "arguments":arguments, "bypass_cache":true
                    }),
                    Context::Hub,
                )),
            )
            .await;
        let reply = response.result.ok_or(DENIED)?;
        if reply["isError"] == true {
            return Err(DENIED);
        }
        serde_json::from_str(reply["content"][0]["text"].as_str().ok_or(MISSING)?)
            .map_err(|_| MISSING)
    }

    pub(super) async fn approve_courly_login(
        &self,
        args: &Value,
        ctx: &Context,
    ) -> Result<Value, &'static str> {
        if !matches!(ctx, Context::Hub)
            || super::is_remote_call()
            || CODE_RUN.try_with(|_| ()).is_ok()
            || crate::child::call_session().is_none()
            || crate::child::call_root().is_none()
        {
            return Err(DENIED);
        }
        let (account, tab, age) = approved_request(args).ok_or(DENIED)?;
        {
            let config = self.config.lock().await;
            if !["courly", "rocketwright"]
                .iter()
                .all(|name| config.servers.get(*name).is_some_and(|s| s.url.is_none()))
            {
                return Err(DENIED);
            }
        }
        let action = if args["submit"] == false {
            "Remplir"
        } else {
            "Remplir et valider"
        };
        let prompt = format!("{action} le code de connexion OpenRouter ?\nCourly · {account}\nChrome Soflution · https://openrouter.ai · {tab}\nUniquement si vous venez de demander cette connexion.");
        if ask(prompt, 60).await != DialogAnswer::Allow {
            return Err(DENIED);
        }
        let accounts = self.courly_read("list_accounts", json!({})).await?;
        let mut matches = accounts["accounts"]
            .as_array()
            .ok_or(MISSING)?
            .iter()
            .filter(|a| a["email"] == account && a["is_active"] == true);
        let id = matches
            .next()
            .and_then(|a| a["id"].as_str())
            .ok_or(MISSING)?;
        if matches.next().is_some() {
            return Err(DENIED);
        }
        let rows = self
            .courly_read(
                "search_messages",
                json!({"account_id":id,"query":format!("from:{SENDER}"),"limit":1}),
            )
            .await?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| DENIED)?
            .as_millis() as u64;
        let (value, expires) = match_message(&rows, id, now, age).ok_or(MISSING)?;
        Ok(json!({"tab":tab,"account":account,"value":value,"expires":expires}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_recent_exact_login_for_the_selected_account() {
        let row = json!({"account_id":"a","from_address":SENDER,"date":100000,"message_count":1,"has_attachments":false,"subject":"012345 is your verification code"});
        let valid = json!({"results":[row]});
        assert_eq!(
            match_message(&valid, "a", 101000, 60000),
            Some(("012345", 160000))
        );
        assert!(match_message(&valid, "b", 101000, 60000).is_none());
        assert!(match_message(&valid, "a", 160000, 60000).is_none());
        assert!(match_message(&valid, "a", 99000, 60000).is_none());
        for (field, change) in [
            ("subject", json!("Approve a payment 012345")),
            ("from_address", json!("other@example.test")),
            ("has_attachments", json!(true)),
            ("message_count", json!(2)),
        ] {
            let mut other = valid.clone();
            other["results"][0][field] = change;
            assert!(match_message(&other, "a", 101000, 60000).is_none());
        }
    }

    #[test]
    fn no_cross_site_overrides_or_dialog_injection() {
        let request = json!({"courlyAccount":"member@example.test","tab":"t12","from":SENDER});
        assert!(approved_request(&request).is_some());
        for key in ["site", "pattern", "courlyAccount", "tab", "from"] {
            let mut bad = request.clone();
            bad[key] = json!("foo\nbar");
            assert!(approved_request(&bad).is_none());
        }
    }
}
