//! A single, opt-in directory operation. Never accept a URL, header, item or company id from the caller.
use reqwest::{header::HeaderValue, Client};
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const TOOL: &str = "credentialed_read";
const HOST: &str = "api-staging.b2brouter.net";
const ORIGIN: &str = "https://api-staging.b2brouter.net";
const OPERATION: &str = "b2brouter.fr.directory.lookup";
const MAX_BODY: usize = 256 * 1024;
const BUDGET: Duration = Duration::from_secs(15);
pub const DENIED: &str = "No authorized staging directory binding for this workspace";
pub const UNAVAILABLE: &str =
    "The dedicated staging credential is unavailable or does not match the authorized account";

#[derive(Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    project: PathBuf,
    account_id: String,
    vault_id: String,
    pub item_id: String,
    #[serde(default)]
    pub executable_sha256: String,
    #[serde(default)]
    pub macos_signed_localvault: bool,
    issuer_fixture: String,
    recipient_fixture: String,
    environment: String,
}
impl Binding {
    fn valid_executable_policy(&self) -> bool {
        if self.macos_signed_localvault {
            return cfg!(target_os = "macos") && self.executable_sha256.is_empty();
        }
        self.executable_sha256.len() == 64
            && self
                .executable_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    operation: String,
    environment: String,
    targets: Vec<String>,
}

pub fn discovery() -> Value {
    json!({"server":"mcphub","tool":TOOL,
       "description":"Check the two configured French directory fixtures in B2Brouter staging. Read only. No invoice or credential is returned.",
       "inputSchema":{"type":"object","additionalProperties":false,"required":["operation","environment","targets"],
       "properties":{"operation":{"type":"string","const":OPERATION},"environment":{"type":"string","const":"staging"},
        "targets":{"type":"array","uniqueItems":true,"minItems":1,"maxItems":2,"items":{"type":"string","enum":["issuer_fixture","recipient_fixture"]}}}}})
}

fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}
fn scheme(s: &str) -> Option<&'static str> {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match s.len() {
        9 => Some("0002"),
        14 => Some("0009"),
        _ => None,
    }
}

pub fn targets(args: &Value) -> Result<Vec<String>, &'static str> {
    let request: Request = serde_json::from_value(args.clone()).map_err(|_| DENIED)?;
    if request.operation != OPERATION
        || request.environment != "staging"
        || !(1..=2).contains(&request.targets.len())
        || request
            .targets
            .iter()
            .any(|key| !matches!(key.as_str(), "issuer_fixture" | "recipient_fixture"))
        || request.targets.windows(2).any(|w| w[0] == w[1])
    {
        return Err(DENIED);
    }
    Ok(request.targets)
}

#[cfg(unix)]
fn load(dir: &Path, project: &Path) -> Option<Binding> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let project = project.canonicalize().ok()?;
    let dir = dir.canonicalize().ok()?;
    if dir.starts_with(&project) || !project.is_dir() {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join("credentialed-read.json"))
        .ok()?;
    let meta = file.metadata().ok()?;
    // SAFETY: geteuid has no arguments or preconditions.
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.len() > 8192
    {
        return None;
    }
    let binding: Binding = serde_json::from_reader(file.take(8193)).ok()?;
    if binding.environment != "staging"
        || project != binding.project
        || !uuid(&binding.item_id)
        || !uuid(&binding.vault_id)
        || (binding.account_id != "primary" && !uuid(&binding.account_id))
        || !binding.valid_executable_policy()
        || scheme(&binding.issuer_fixture).is_none()
        || scheme(&binding.recipient_fixture).is_none()
        || binding.issuer_fixture == binding.recipient_fixture
    {
        return None;
    }
    Some(binding)
}
#[cfg(not(unix))]
fn load(_dir: &Path, _project: &Path) -> Option<Binding> {
    None
}

pub fn same_workspace(cwd: Option<&Path>, root: Option<&Path>) -> bool {
    cwd.and_then(|p| p.canonicalize().ok())
        .zip(root.and_then(|p| p.canonicalize().ok()))
        .is_some_and(|(a, b)| a == b && a.is_dir())
}

pub fn binding(project: &Path) -> Option<Binding> {
    load(&crate::instance::hub_dir(), project)
}

// get_field currently returns no account/vault attestation. Only accept a dedicated API item
// from the pinned local transport. Consume it before response shaping, caching or logging.
pub fn header(reply: Value, expected: &Binding) -> Result<HeaderValue, &'static str> {
    if reply["isError"] == true {
        return Err(UNAVAILABLE);
    }
    let text = reply
        .pointer("/content/0/text")
        .and_then(Value::as_str)
        .filter(|s| s.len() <= 65536)
        .ok_or(UNAVAILABLE)?;
    let item: Value = serde_json::from_str(text).map_err(|_| UNAVAILABLE)?;
    if item["ok"] == false
        || item["item_id"] != expected.item_id
        || item["account_id"] != expected.account_id
        || item["vault_id"] != expected.vault_id
        || item["kind"] != "api"
        || item["archived"] != false
        || item["deleted"] != false
        || !item["totp_uri"].is_null()
        || !item["custom_fields"].as_array().is_some_and(Vec::is_empty)
        || !item["urls"].as_array().is_some_and(|urls| {
            urls.len() == 1
                && urls[0]
                    .as_str()
                    .is_some_and(|s| s == ORIGIN || s == "https://api-staging.b2brouter.net/")
        })
    {
        return Err(UNAVAILABLE);
    }
    let secret = item["password"]
        .as_str()
        .filter(|s| (8..=4096).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or(UNAVAILABLE)?;
    let mut field = HeaderValue::from_str(secret).map_err(|_| UNAVAILABLE)?;
    field.set_sensitive(true);
    Ok(field)
}

fn public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_documentation()
                || a == 0
                || a >= 224
                || matches!(
                    (a, b, c),
                    (100, 64..=127, _) | (192, 0, 0) | (192, 88, 99) | (198, 18..=19, _)
                ))
        }
        // Native globally routed unicast only. Do not allow mapped, tunnel or special-purpose ranges.
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&a)
                && a != 0x2002
                && a != 0x3fff
                && !(a == 0x2001 && (b <= 0x01ff || b == 0x0db8))
        }
    }
}

async fn client() -> Result<Client, &'static str> {
    let ips: Vec<_> = tokio::net::lookup_host((HOST, 443))
        .await
        .map_err(|_| "DNS unavailable")?
        .collect();
    if ips.is_empty() || ips.iter().any(|a| !public(a.ip())) {
        return Err("Directory destination refused");
    }
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(HOST, &ips)
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| "Directory client unavailable")
}

struct Reply {
    status: u16,
    retry: Option<u64>,
    body: Option<Value>,
}

async fn fetch(client: &Client, endpoint: &str, secret: &HeaderValue) -> Result<Reply, ()> {
    let mut response = client
        .get(endpoint)
        .header("X-B2B-API-Key", secret.clone())
        .header("X-B2B-API-Version", "2026-06-26")
        .send()
        .await
        .map_err(|_| ())?;
    let status = response.status().as_u16();
    let retry = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.parse::<u64>().unwrap_or(60));
    let body = if status == 200 {
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
            if bytes.len() + chunk.len() > MAX_BODY {
                return Err(());
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).ok()
    } else {
        None
    };
    Ok(Reply {
        status,
        retry,
        body,
    })
}

fn verified(body: &Value, identifier: &str) -> bool {
    let company = body.get("external_company").unwrap_or(body);
    let france = company
        .get("country")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("fr"));
    let key = if identifier.len() == 9 {
        "siren"
    } else {
        "siret"
    };
    france
        && [key, "identifier", "taxcode", "cin_value", "pin_value"]
            .iter()
            .filter_map(|k| company[*k].as_str())
            .any(|x| x == identifier)
        && company
            .get(key)
            .is_none_or(|value| value.as_str() == Some(identifier))
}

async fn lookup<F, Fut>(alias: &str, id: &str, mut request: F) -> Value
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Reply, ()>>,
{
    let mut retry = None;
    let mut state = "pending";
    for attempt in 0..6 {
        let Ok(reply) = request().await else {
            state = "unavailable";
            break;
        };
        retry = reply.retry;
        state = match reply.status {
            200 if reply.body.as_ref().is_some_and(|v| verified(v, id)) => "found",
            200 => "unverified",
            202 => {
                if attempt == 5 || retry.is_some_and(|s| s >= 15) {
                    break;
                }
                tokio::time::sleep(
                    retry
                        .map(|s| Duration::from_secs(s.max(1)))
                        .unwrap_or(Duration::from_millis(1500)),
                )
                .await;
                continue;
            }
            404 => "absent",
            422 => "invalid",
            424 => "upstream_error",
            401 | 403 => "denied",
            429 => "rate_limited",
            300..=399 => "redirect_refused",
            _ => "unavailable",
        };
        break;
    }
    json!({"target":alias,"status":state,"checked_at":crate::audit::iso_utc_now(),"retry_after_seconds":retry})
}

pub async fn directory(
    binding: &Binding,
    aliases: &[String],
    secret: HeaderValue,
) -> Result<Value, &'static str> {
    let client = tokio::time::timeout(Duration::from_secs(3), client())
        .await
        .map_err(|_| "Directory DNS timed out")??;
    let (client, secret) = (&client, &secret);
    let rows = futures_util::future::join_all(aliases.iter().map(|alias| async move {
        let identifier = if alias == "issuer_fixture" {
            &binding.issuer_fixture
        } else {
            &binding.recipient_fixture
        };
        let scheme = scheme(identifier).ok_or(DENIED)?;
        let endpoint = format!("{ORIGIN}/directory/fr/{scheme}/{identifier}");
        let poll = lookup(alias, identifier, || fetch(client, &endpoint, secret));
        Ok(tokio::time::timeout(BUDGET, poll).await.unwrap_or_else(
            |_| json!({"target":alias,"status":"pending","checked_at":crate::audit::iso_utc_now()}),
        ))
    }))
    .await
    .into_iter()
    .collect::<Result<Vec<Value>, &'static str>>()?;
    Ok(json!({"environment":"staging","targets":rows}))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn binding_fixture() -> Binding {
        Binding {
            project: "/fake".into(),
            account_id: "1".repeat(36),
            vault_id: "2".repeat(36),
            item_id: "3".repeat(36),
            executable_sha256: "a".repeat(64),
            macos_signed_localvault: false,
            environment: "staging".into(),
            issuer_fixture: "123456789".into(),
            recipient_fixture: "12345678900001".into(),
        }
    }
    #[test]
    fn operation_only_accepts_named_staging_targets() {
        let valid = json!({"operation":OPERATION,"targets":["issuer_fixture","recipient_fixture"],"environment":"staging"});
        assert_eq!(targets(&valid).unwrap().len(), 2);
        for (key, value) in [
            ("url", json!("https://example.invalid")),
            ("item_id", json!("x")),
            ("environment", json!("production")),
            ("targets", json!(["recipient_fixture", "recipient_fixture"])),
            ("targets", json!(["123456789"])),
        ] {
            let mut invalid = valid.clone();
            invalid[key] = value;
            assert!(targets(&invalid).is_err());
        }
        for ip in [
            "127.0.0.1",
            "169.254.1.1",
            "10.2.1.2",
            "::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "100.64.1.1",
            "192.0.2.1",
            "2001:db8::1",
        ] {
            assert!(!public(ip.parse().unwrap()))
        }
        assert!(public("1.1.1.1".parse().unwrap()));
        assert_eq!(scheme("012345678"), Some("0002"));
        assert_eq!(scheme("01234567890123"), Some("0009"));
        assert!(scheme("1234/5678").is_none());
    }
    #[test]
    fn explicit_working_dir_cannot_replace_the_client_workspace() {
        let here = std::env::current_dir().unwrap();
        assert!(same_workspace(Some(&here), Some(&here)));
        assert!(!same_workspace(None, Some(&here)));
        assert!(!same_workspace(here.parent(), Some(&here)));
    }
    #[test]
    fn directory_matches_only_exact_french_identifiers() {
        let id = "012345678";
        assert!(verified(&json!({"country":"FR","cin_value":id}), id));
        assert!(verified(
            &json!({"external_company":{"country":"fr","pin_value":id}}),
            id
        ));
        assert!(!verified(
            &json!({"country":"fr","name":id,"tin_value":id}),
            id
        ));
        assert!(!verified(
            &json!({"country":"fr","cin_value":id,"siren":"999999999"}),
            id
        ));
        assert!(!verified(
            &json!({"country":"fr","cin_value":id,"siren":999999999}),
            id
        ));
        assert!(!verified(&json!({"country":"us","pin_value":id}), id));
    }

    #[test]
    fn vault_reply_is_bound_to_account_vault_item_origin_and_kind() {
        let binding = binding_fixture();
        let item = json!({"account_id":binding.account_id,"vault_id":binding.vault_id,"item_id":binding.item_id,"kind":"api","archived":false,"deleted":false,"custom_fields":[],"password":"private-marker","urls":[ORIGIN]});
        let reply = |value: &Value| json!({"content":[{"type":"text","text":value.to_string()}]});
        let key = header(reply(&item), &binding).unwrap();
        assert!(key.is_sensitive());
        assert!(!format!("{key:?}").contains("private-marker"));
        for field in [
            "vault_id",
            "item_id",
            "account_id",
            "kind",
            "password",
            "urls",
            "archived",
            "deleted",
            "totp_uri",
            "custom_fields",
        ] {
            let mut bad = item.clone();
            bad[field] = json!("x");
            assert!(header(reply(&bad), &binding).is_err());
        }
        assert!(header(json!({"isError":true}), &binding).is_err());
    }
    #[tokio::test]
    async fn polling_is_bounded_and_only_returns_allowlisted_fields() {
        let id = "123456789";
        for (status, expected) in [
            (202, "pending"),
            (404, "absent"),
            (401, "denied"),
            (422, "invalid"),
            (424, "upstream_error"),
            (302, "redirect_refused"),
            (429, "rate_limited"),
            (503, "unavailable"),
            (200, "unverified"),
        ] {
            let row = lookup("issuer_fixture", id, || async {
                Ok(Reply {
                    status,
                    retry: Some(900),
                    body: Some(json!({"country":"fr","siren":"wrong","message":"private-marker"})),
                })
            })
            .await;
            assert_eq!(row["status"], expected);
            assert!(!row.to_string().contains("private-marker"));
        }
        let mut calls = 0;
        let row=lookup("issuer_fixture",id,||{calls+=1;let status=if calls==1{202}else{200};
      std::future::ready(Ok(Reply{status,retry:Some(1),body:Some(json!({"country":"fr","siren":id,"polling_url":"https://example.invalid/","message":"private-marker"}))}))
    }).await;
        assert_eq!(calls, 2);
        assert_eq!(row["status"], "found");
        assert!(!row.to_string().contains("private-marker"));
        assert!(!row.to_string().contains(id));
    }
    #[tokio::test]
    async fn private_read_uses_the_header_only_on_the_original_request() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = mock.accept().await.unwrap();
            let mut buffer = vec![0; 4096];
            let size = socket.read(&mut buffer).await.unwrap();
            let request = String::from_utf8_lossy(&buffer[..size]).to_ascii_lowercase();
            assert!(request.starts_with("get /directory/fr/0002/123456789 http/"));
            assert!(request.contains("x-b2b-api-key: private-marker"));
            socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: /wrong\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(150), mock.accept())
                    .await
                    .is_err()
            );
        });
        let test_client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let key = HeaderValue::from_static("private-marker");
        let endpoint = format!("http://{addr}/directory/fr/0002/123456789");
        let row = lookup("issuer_fixture", "123456789", || {
            fetch(&test_client, &endpoint, &key)
        })
        .await;
        assert_eq!(row["status"], "redirect_refused");
        assert!(!row.to_string().contains("private-marker"));
        server.await.unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn config_must_be_private_and_match_the_exact_workspace() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("mcphub-binding-{}", std::process::id()));
        let dir = base.join("hub");
        let project = base.join("workspace");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let path = dir.join("credentialed-read.json");
        let config = json!({"project":project.canonicalize().unwrap(),"environment":"staging","account_id":"primary","vault_id":"22222222-2222-2222-2222-222222222222","item_id":"33333333-3333-3333-3333-333333333333","executable_sha256":"a".repeat(64),"issuer_fixture":"123456789","recipient_fixture":"987654321"});
        std::fs::write(&path, config.to_string()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&dir, &project).is_none());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load(&dir, &project).is_some());
        assert!(load(&dir, &dir).is_none());
        let mut policy = config;
        policy["macos_signed_localvault"] = json!(true);
        std::fs::write(&path, policy.to_string()).unwrap();
        assert!(load(&dir, &project).is_none());
        policy.as_object_mut().unwrap().remove("executable_sha256");
        std::fs::write(&path, policy.to_string()).unwrap();
        assert_eq!(load(&dir, &project).is_some(), cfg!(target_os = "macos"));
        policy["macos_signed_localvault"] = json!(false);
        std::fs::write(&path, policy.to_string()).unwrap();
        assert!(load(&dir, &project).is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
