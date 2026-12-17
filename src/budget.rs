//! Optional local limits. A reservation is durable before dispatch and survives a crash.
use rusqlite::{params, Connection, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use time::{OffsetDateTime, UtcOffset};

type Check<T> = Result<T, &'static str>;
const DATABASE: &str = "Budget ledger unavailable";
const INVALID: &str = "Invalid budget policy";
pub const DENY: &str = "[non transmis] Budget: ";

#[derive(Default, Clone)]
pub struct Caller {
    pub bindings: Arc<Bindings>,
    pub remote: Option<String>,
    pub tenant: Option<String>,
}
tokio::task_local! {pub static CALLER: Caller;}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Global,
    Connector,
    Application,
    Agent,
    Project,
    Conversation,
}
#[derive(Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum Period {
    #[default]
    Lifetime,
    Day,
    Month,
    Conversation,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    id: String,
    scope: Scope,
    target: Option<String>,
    unit: String,
    limit: i64,
    warning: Option<i64>,
    #[serde(default)]
    period: Period,
    #[serde(default)]
    offset_minutes: i32,
    #[serde(default)]
    prices: BTreeMap<String, BTreeMap<String, Price>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Price {
    fixed: i64,
    variable: Option<Variable>,
    maximum: Option<i64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Variable {
    quantity: String,
    rate: i64,
}

fn digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}
fn nonce() -> Check<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| DATABASE)?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

// Only the launcher may bind identities. MCP arguments and clientInfo are not credentials.
pub type Bindings = BTreeMap<String, String>;
tokio::task_local! {pub static CONNECTED:Arc<Bindings>;}
pub const HEADER: &str = "x-mcphub-budget-bindings";
pub fn launch_bindings(session: Option<&str>) -> Bindings {
    let mut keys = Bindings::new();
    for axis in ["APPLICATION", "PROJECT", "AGENT", "CONVERSATION"] {
        let explicit = std::env::var(format!("MCPHUB_BUDGET_{axis}"))
            .ok()
            .filter(|v| !v.trim().is_empty());
        let value = explicit.or_else(|| match axis {
            "PROJECT" => std::env::current_dir()
                .ok()
                .and_then(|path| path.to_str().map(str::to_owned)),
            "AGENT" => std::env::var("MCPHUB_PROFILE").ok(),
            "CONVERSATION" => session.map(str::to_owned),
            _ => None,
        });
        if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
            keys.insert(axis.into(), digest(&value));
        }
    }
    keys
}
pub fn parse_bindings(raw: Option<&String>) -> Bindings {
    raw.and_then(|s| serde_json::from_str::<Bindings>(s).ok())
        .filter(|bindings| {
            bindings.len() <= 4
                && bindings
                    .values()
                    .all(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .unwrap_or_default()
}
pub fn connection() -> Arc<Bindings> {
    CONNECTED.try_with(Clone::clone).unwrap_or_default()
}
fn binding(key: &str, caller: &Caller) -> Check<String> {
    if caller.remote.is_some() {
        return Err("No verified local identity for remote caller");
    }
    caller
        .bindings
        .get(key)
        .cloned()
        .ok_or("Missing trusted budget identity")
}
struct Charge {
    bucket: String,
    unit: String,
    estimate: i64,
    hold: i64,
    limit: i64,
    warning: Option<i64>,
}
impl Rule {
    fn bucket(&self, caller: &Caller, now: OffsetDateTime) -> Check<String> {
        let target = self.target.as_deref();
        let scope = match self.scope {
            Scope::Global => "global",
            Scope::Connector => "connector",
            Scope::Application => "APPLICATION",
            Scope::Agent => "AGENT",
            Scope::Project => "PROJECT",
            Scope::Conversation => "CONVERSATION",
        };
        let date = now.to_offset(
            UtcOffset::from_whole_seconds(self.offset_minutes * 60).map_err(|_| INVALID)?,
        );
        let period = match self.period {
            Period::Lifetime => "all".into(),
            Period::Day => date.date().to_string(),
            Period::Month => format!("{}-{:02}", date.year(), u8::from(date.month())),
            Period::Conversation => json!([
                caller.tenant,
                binding("APPLICATION", caller)?,
                binding("PROJECT", caller)?,
                binding("AGENT", caller)?,
                binding("CONVERSATION", caller)?
            ])
            .to_string(),
        };
        let bucket = digest(&json!([self.id, scope, target, self.unit, period]).to_string());

        Ok(bucket)
    }

    fn quote(
        &self,
        server: &str,
        tool: &str,
        args: &Value,
        caller: &Caller,
        now: OffsetDateTime,
    ) -> Check<Option<Charge>> {
        let target = self.target.as_deref().filter(|s| !s.trim().is_empty());
        if self.id.trim().is_empty()
            || self.limit < 0
            || self.warning.is_some_and(|w| w < 0 || w > self.limit)
            || !(-1439..=1439).contains(&self.offset_minutes)
        {
            return Err(INVALID);
        }
        let scope = match self.scope {
            Scope::Global if self.target.is_none() => "global",
            Scope::Global => return Err(INVALID),
            Scope::Connector => {
                if !server.eq_ignore_ascii_case(target.ok_or(INVALID)?) {
                    return Ok(None);
                }
                "connector"
            }
            Scope::Application => "APPLICATION",
            Scope::Agent => "AGENT",
            Scope::Project => "PROJECT",
            Scope::Conversation => "CONVERSATION",
        };
        if !matches!(self.scope, Scope::Connector | Scope::Global)
            && binding(scope, caller)? != digest(target.ok_or(INVALID)?)
        {
            return Ok(None);
        }
        let bucket = self.bucket(caller, now)?;
        let (estimate, hold) = if self.unit == "calls" {
            if !self.prices.is_empty() {
                return Err(INVALID);
            }
            (1, 1)
        } else {
            if !(self
                .unit
                .strip_prefix("credits:")
                .is_some_and(|s| !s.trim().is_empty())
                || self
                    .unit
                    .strip_prefix("money:")
                    .is_some_and(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_uppercase())))
            {
                return Err(INVALID);
            }
            let price = self
                .prices
                .get(server)
                .and_then(|tools| tools.get(tool))
                .ok_or("No bounded price for this tool")?;
            if price.fixed < 0 {
                return Err(INVALID);
            }
            let mut cost = price.fixed;
            if let Some(v) = &price.variable {
                if v.rate < 0 || v.quantity.is_empty() {
                    return Err(INVALID);
                }
                let count = args
                    .get(&v.quantity)
                    .and_then(Value::as_i64)
                    .filter(|n| *n >= 0)
                    .ok_or("Missing or invalid priced quantity")?;
                cost = count
                    .checked_mul(v.rate)
                    .and_then(|extra| extra.checked_add(cost))
                    .ok_or(INVALID)?;
            }
            let maximum = price.maximum.unwrap_or(cost);
            if maximum < cost {
                return Err("Quote exceeds maximum");
            }
            (cost, maximum)
        };
        Ok(Some(Charge {
            bucket,
            unit: self.unit.clone(),
            estimate,
            hold,
            limit: self.limit,
            warning: self.warning,
        }))
    }
}

fn open(path: &Path) -> Check<Connection> {
    let schema_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("schema-lock"))
        .map_err(|_| DATABASE)?;
    schema_lock.lock().map_err(|_| DATABASE)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A separate open/close of an existing SQLite file can release POSIX locks
        // belonging to another connection in this process. Only create a new file.
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(file) => drop(file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(DATABASE),
        }
    }
    let db = Connection::open(path).map_err(|_| DATABASE)?;
    db.busy_timeout(Duration::from_secs(8))
        .map_err(|_| DATABASE)?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
    CREATE TABLE IF NOT EXISTS charges(
      bucket TEXT NOT NULL, op TEXT NOT NULL, account TEXT NOT NULL, unit TEXT NOT NULL,
      estimate INTEGER NOT NULL, held INTEGER NOT NULL, billed INTEGER, status TEXT NOT NULL,
      created INTEGER NOT NULL, PRIMARY KEY(bucket,op));
    CREATE INDEX IF NOT EXISTS charge_op ON charges(op);
    CREATE TABLE IF NOT EXISTS receipts(proof TEXT PRIMARY KEY, op TEXT NOT NULL, unit TEXT NOT NULL, amount INTEGER NOT NULL);").map_err(|_|DATABASE)?;
    Ok(db)
}

pub struct Ticket {
    path: PathBuf,
    op: String,
}
fn claim(path: PathBuf, op: String, account: &str, charges: &[Charge]) -> Check<(Ticket, bool)> {
    let mut db = open(&path)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| DATABASE)?;
    let mut warn = false;
    for cost in charges {
        let used:i64=tx.query_row("SELECT COALESCE(SUM(COALESCE(billed,held)),0) FROM charges WHERE bucket=? AND status!='released'",[&cost.bucket],|row|row.get(0)).map_err(|_|DATABASE)?;
        let total = used.checked_add(cost.hold).ok_or(INVALID)?;
        if total > cost.limit {
            return Err("Limit exceeded, request blocked");
        }
        warn |= cost
            .warning
            .is_some_and(|w| (used < w || (used == 0 && w == 0)) && total >= w && total > used);
        tx.execute("INSERT INTO charges(bucket,op,account,unit,estimate,held,status,created) VALUES(?,?,?,?,?,?,'pending',unixepoch())",
            params![cost.bucket,op,account,cost.unit,cost.estimate,cost.hold]).map_err(|_|DATABASE)?;
    }
    tx.commit().map_err(|_| DATABASE)?;
    Ok((Ticket { path, op }, warn))
}

fn prepare(
    home: &Path,
    server: &str,
    tool: &str,
    args: &Value,
    caller: &Caller,
) -> Check<Option<Ticket>> {
    let _guard = policy_lock(home, false)?;
    verify_ledger(home)?;
    let policy: Policy =
        serde_json::from_slice(&std::fs::read(home.join("budgets.json")).map_err(|_| INVALID)?)
            .map_err(|_| INVALID)?;
    let now = OffsetDateTime::now_utc();
    let mut ids = BTreeSet::new();
    let mut costs = Vec::new();
    for rule in &policy.rules {
        if !ids.insert(&rule.id) {
            return Err(INVALID);
        }
        if let Some(cost) = rule.quote(server, tool, args, caller, now)? {
            costs.push(cost)
        }
    }
    if costs.is_empty() {
        return Ok(None);
    }
    let account = digest(&json!([caller.tenant, caller.remote, server]).to_string());
    let (ticket, warn) = claim(home.join("budgets.sqlite3"), nonce()?, &account, &costs)?;
    drop(_guard);
    if warn {
        let french = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .into_iter()
            .filter_map(|key| std::env::var(key).ok())
            .find(|value| !value.is_empty())
            .is_some_and(|locale| locale.starts_with("fr"));
        crate::health::send_notification(
            "McpHub",
            if french {
                "Seuil d’alerte du budget atteint."
            } else {
                "Budget warning threshold reached."
            },
        )
    }
    Ok(Some(ticket))
}
pub async fn reserve(server: &str, params: &Value) -> Result<Option<Ticket>, String> {
    let home = crate::instance::hub_dir();
    if matches!(home.join("budgets.json").try_exists(), Ok(false)) {
        return Ok(None);
    }
    let caller = CALLER.try_with(Clone::clone).unwrap_or_else(|_| Caller {
        bindings: connection(),
        ..Default::default()
    });
    let server = crate::child::pin_key(server).to_owned();
    // Billing never needs the private handoff in transport metadata.
    let tool = params["name"].as_str().map(str::to_owned);
    let arguments = params["arguments"].clone();
    tokio::task::spawn_blocking(move || {
        prepare(
            &home,
            &server,
            tool.as_deref().ok_or(INVALID)?,
            &arguments,
            &caller,
        )
    })
    .await
    .unwrap_or(Err(DATABASE))
    .map_err(|reason| format!("{DENY}{reason}"))
}

impl Ticket {
    fn finish(self, status: &str) -> Check<()> {
        if !self.path.is_file() {
            return Err(DATABASE);
        }
        open(&self.path)?
            .execute(
                "UPDATE charges SET status=? WHERE op=? AND status='pending'",
                params![status, self.op],
            )
            .map_err(|_| DATABASE)?;
        Ok(())
    }
    pub async fn settle(self, status: &'static str) {
        if !matches!(
            tokio::task::spawn_blocking(move || self.finish(status)).await,
            Ok(Ok(()))
        ) {
            eprintln!("[McpHub] Budget settlement unavailable. Reservation retained.");
        }
    }
}

// Owner-only reconciliation. A provider total or an MCP response is never a receipt.
fn reconcile(
    db: &mut Connection,
    account: &str,
    op: &str,
    unit: &str,
    amount: i64,
    reference: &str,
) -> Check<()> {
    if amount < 0 || reference.trim().is_empty() || unit == "calls" {
        return Err(INVALID);
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| DATABASE)?;
    let proof = digest(&json!([account, reference, unit]).to_string());
    let added = tx
        .execute(
            "INSERT OR IGNORE INTO receipts VALUES(?,?,?,?)",
            params![proof, op, unit, amount],
        )
        .map_err(|_| DATABASE)?;
    if added == 0 {
        return Err("Receipt already applied");
    }
    let count=tx.execute("UPDATE charges SET billed=?,status='confirmed' WHERE account=? AND op=? AND unit=? AND status IN ('estimated','unknown','confirmed')",
        params![amount,account,op,unit]).map_err(|_|DATABASE)?;
    if count == 0 {
        return Err("No matching settled operation");
    }
    tx.commit().map_err(|_| DATABASE)
}

pub fn cli(args: &[String]) -> Check<()> {
    verify_ledger(&crate::instance::hub_dir())?;
    let mut db = open(&crate::instance::hub_dir().join("budgets.sqlite3"))?;
    match args {
        [] => {
            let mut statement=db.prepare("SELECT bucket,op,account,unit,estimate,held,billed,status,created FROM charges ORDER BY created DESC,op").map_err(|_|DATABASE)?;
            let mut rows = statement.query([]).map_err(|_| DATABASE)?;
            while let Some(row) = rows.next().map_err(|_| DATABASE)? {
                let mut record = serde_json::Map::new();
                for (i, key) in [
                    "bucket",
                    "operation",
                    "account",
                    "unit",
                    "estimate",
                    "reservedMaximum",
                    "billed",
                    "status",
                    "created",
                ]
                .iter()
                .enumerate()
                {
                    let field = row.get_ref(i).map_err(|_| DATABASE)?;
                    let value = match field {
                        rusqlite::types::ValueRef::Null => Value::Null,
                        rusqlite::types::ValueRef::Integer(n) => json!(n),
                        rusqlite::types::ValueRef::Text(s) => {
                            json!(std::str::from_utf8(s).map_err(|_| DATABASE)?)
                        }
                        _ => return Err(DATABASE),
                    };
                    record.insert(key.to_string(), value);
                }
                println!("{}", Value::Object(record));
            }
            Ok(())
        }
        [cmd, account, op, unit, amount, reference] if cmd == "confirm" => reconcile(
            &mut db,
            account,
            op,
            unit,
            amount.parse().map_err(|_| INVALID)?,
            reference,
        ),
        _ => Err("Usage: McpHub budget [confirm ACCOUNT OPERATION UNIT AMOUNT RECEIPT_ID]"),
    }
}

fn verify_ledger(home: &Path) -> Check<()> {
    let db = home.join("budgets.sqlite3");
    let mark = home.join("budgets.initialized");
    if mark.try_exists().map_err(|_| DATABASE)? {
        if std::fs::metadata(db).map_err(|_| DATABASE)?.len() == 0 {
            return Err(DATABASE);
        }
    } else {
        drop(open(&db)?);
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(mark)
            .map_err(|_| DATABASE)?
            .sync_all()
            .map_err(|_| DATABASE)?;
    }
    Ok(())
}
fn policy_lock(home: &Path, exclusive: bool) -> Check<std::fs::File> {
    let file = std::fs::File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(home.join("budgets.lock"))
        .map_err(|_| DATABASE)?;
    if exclusive {
        file.lock()
    } else {
        file.lock_shared()
    }
    .map_err(|_| DATABASE)?;
    Ok(file)
}

pub fn dashboard(update: Option<Value>) -> Check<Value> {
    dashboard_at(&crate::instance::hub_dir(), update)
}
fn dashboard_at(home: &Path, update: Option<Value>) -> Check<Value> {
    let path = home.join("budgets.json");
    if update.is_none() && !path.try_exists().map_err(|_| INVALID)? {
        return Ok(json!({"rules":[],"revision":""}));
    }
    let _lock = policy_lock(home, update.is_some())?;
    let (mut value, revision) = match std::fs::read(&path) {
        Ok(bytes) => (
            serde_json::from_slice::<Value>(&bytes).map_err(|_| INVALID)?,
            digest(&String::from_utf8_lossy(&bytes)),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (json!({"rules":[]}), String::new()),
        Err(_) => return Err(INVALID),
    };
    let saving = update.is_some();
    if let Some(update) = update {
        if update["revision"] != revision {
            return Err("Stale budget revision");
        }
        let rules = value["rules"].as_array_mut().ok_or(INVALID)?;
        let mut next = update["rule"].clone();
        if let Some(id) = next.get("id").and_then(Value::as_str) {
            let existing = rules.iter_mut().find(|r| r["id"] == id).ok_or(INVALID)?;
            for field in ["scope", "target", "unit", "period", "offset_minutes"] {
                if existing[field] != next[field] {
                    return Err(INVALID);
                }
            }
            *existing = next;
        } else {
            if !next.is_object() {
                return Err(INVALID);
            }
            next["id"] = json!(nonce()?);
            rules.push(next);
        }
    }
    let policy: Policy = serde_json::from_value(value.clone()).map_err(|_| INVALID)?;
    verify_ledger(home)?;
    let db = open(&home.join("budgets.sqlite3"))?;
    let mut report = Vec::new();
    let mut ids = BTreeSet::new();
    let now = OffsetDateTime::now_utc();
    for (index, rule) in policy.rules.iter().enumerate() {
        if !ids.insert(&rule.id) {
            return Err(INVALID);
        }
        let server = rule.target.as_deref().unwrap_or_default();
        let mut caller = Caller {
            bindings: Arc::new(launch_bindings(None)),
            ..Default::default()
        };
        let axis = match rule.scope {
            Scope::Application => "APPLICATION",
            Scope::Project => "PROJECT",
            Scope::Agent => "AGENT",
            Scope::Conversation => "CONVERSATION",
            _ => "",
        };
        if !axis.is_empty() {
            Arc::make_mut(&mut caller.bindings).insert(axis.to_owned(), digest(server));
        }
        let contextual = matches!(rule.period, Period::Conversation);
        if contextual {
            // The owner page has no caller conversation. Validate prices without
            // inventing a balance for that particular connection.
            for axis in ["APPLICATION", "PROJECT", "AGENT", "CONVERSATION"] {
                Arc::make_mut(&mut caller.bindings)
                    .entry(axis.into())
                    .or_default();
            }
        }
        if saving {
            if rule.unit != "calls" && rule.prices.is_empty() {
                return Err(INVALID);
            }
            if rule.unit == "calls" {
                rule.quote(server, "", &Value::Null, &caller, now)?;
            }
            for (provider, tools) in &rule.prices {
                if provider.trim().is_empty() || tools.is_empty() {
                    return Err(INVALID);
                }
                for (tool, price) in tools {
                    let mut args = json!({});
                    if let Some(var) = &price.variable {
                        args[&var.quantity] = json!(0)
                    }
                    if tool.trim().is_empty()
                        || rule.quote(provider, tool, &args, &caller, now)?.is_none()
                    {
                        return Err(INVALID);
                    }
                }
            }
        }
        if contextual {
            report.push(json!({"rule":value["rules"][index],"totals":null}));
            continue;
        }
        let bucket = rule.bucket(&caller, now)?;
        let totals:Value=db.query_row("SELECT
            COALESCE(SUM(COALESCE(billed,held)),0),
            COALESCE(SUM(billed),0),
            COALESCE(SUM(CASE WHEN status='estimated' THEN estimate ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='pending' THEN held ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN status='unknown' THEN held ELSE 0 END),0)
            FROM charges WHERE bucket=? AND status!='released'",[bucket],|row|Ok(json!({
                "used":row.get::<_,i64>(0)?,"confirmed":row.get::<_,i64>(1)?,"estimated":row.get::<_,i64>(2)?,"pending":row.get::<_,i64>(3)?,"unknown":row.get::<_,i64>(4)?
            }))).map_err(|_|DATABASE)?;
        report.push(json!({"rule":value["rules"][index],"totals":totals}));
    }
    let revision = if saving {
        crate::config::write_raw_atomic(&path, &value).map_err(|_| "Budget policy write failed")?;
        digest(&String::from_utf8_lossy(
            &std::fs::read(&path).map_err(|_| INVALID)?,
        ))
    } else {
        revision
    };
    Ok(json!({"revision":revision,"rules":report}))
}

#[test]
fn editor_preserves_previous_spend_and_rejects_stale_saves() {
    let dir = std::env::temp_dir().join(nonce().unwrap());
    std::fs::create_dir(&dir).unwrap();
    let first =
        json!({"revision":"","rule":{"scope":"global","unit":"calls","limit":5,"period":"day"}});
    let snapshot = dashboard_at(&dir, Some(first.clone())).unwrap();
    assert!(dashboard_at(&dir, Some(first)).is_err());
    let ticket = prepare(&dir, "demo", "run", &json!({}), &Caller::default())
        .unwrap()
        .unwrap();
    ticket.finish("estimated").unwrap();
    let mut edit = json!({"revision":snapshot["revision"],"rule":snapshot["rules"][0]["rule"]});
    edit["rule"]["limit"] = json!(1);
    let status = dashboard_at(&dir, Some(edit)).unwrap();
    assert_eq!(status["rules"][0]["totals"]["used"], 1);
    assert!(prepare(&dir, "demo", "run", &json!({}), &Caller::default()).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    fn directory() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("budget-{}", nonce().unwrap()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }
    fn credit(bucket: &str, limit: i64) -> Charge {
        Charge {
            bucket: bucket.into(),
            unit: "credits:demo".into(),
            estimate: 1,
            hold: 1,
            limit,
            warning: Some(limit),
        }
    }
    #[test]
    fn separate_process() {
        let Some(dir) = std::env::var_os("HUB_LEDGER_TEST_DIR") else {
            return;
        };
        let path = PathBuf::from(dir).join("test.db");
        std::thread::scope(|scope| {
            for _ in 0..10 {
                scope.spawn(|| {
                    for _ in 0..5 {
                        match claim(
                            path.clone(),
                            nonce().unwrap(),
                            "owner",
                            &[credit("shared", 10)],
                        ) {
                            Ok((ticket, _)) => ticket.finish("estimated").unwrap(),
                            Err("Limit exceeded, request blocked") => {}
                            Err(err) => panic!("{err}"),
                        }
                    }
                });
            }
        });
    }
    #[test]
    fn missing_ledger_never_reopens_a_budget() {
        let dir = directory();
        verify_ledger(&dir).unwrap();
        std::fs::rename(dir.join("budgets.sqlite3"), dir.join("moved")).unwrap();
        assert_eq!(verify_ledger(&dir), Err(DATABASE));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn policies_use_connection_identity_instead_of_arguments() {
        let now = OffsetDateTime::now_utc();
        for axis in ["application", "project", "agent", "conversation"] {
            let rule: Rule = serde_json::from_value(
                json!({"scope":axis,"target":"example","unit":"calls","limit":1,"id":axis}),
            )
            .unwrap();
            let mut caller = Caller::default();
            let args =
                json!({"_mcphub_context":{"client":"example","session":"example","cwd":"example"}});
            assert!(rule.quote("demo", "run", &args, &caller, now).is_err());
            Arc::make_mut(&mut caller.bindings).insert(axis.to_uppercase(), digest("unrelated"));
            assert!(rule
                .quote("demo", "run", &args, &caller, now)
                .unwrap()
                .is_none());
            Arc::make_mut(&mut caller.bindings).insert(axis.to_uppercase(), digest("example"));
            assert!(rule
                .quote("demo", "run", &args, &caller, now)
                .unwrap()
                .is_some());
        }
    }
    #[test]
    fn race_across_processes() {
        let dir = directory();
        let path = dir.join("test.db");
        drop(open(&path).unwrap());
        let mut children: Vec<_> = (0..2)
            .map(|_| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "budget::tests::separate_process"])
                    .env("HUB_LEDGER_TEST_DIR", &dir)
                    .spawn()
                    .unwrap()
            })
            .collect();
        for child in &mut children {
            assert!(child.wait().unwrap().success())
        }
        assert_eq!(
            open(&path)
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM charges WHERE status='estimated'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            10
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn atomic_limits_crash_release_and_evidence() {
        let dir = directory();
        let path = dir.join("test.db");
        let book = |op: &str, costs: &[Charge]| claim(path.clone(), op.into(), "owner", costs);
        assert!(book("rollback", &[credit("a", 1), credit("b", 0)]).is_err());
        let (ticket, warn) = book("a", &[credit("a", 1)]).unwrap();
        assert!(warn);
        assert!(book("retry", &[credit("a", 1)]).is_err());
        ticket.finish("released").unwrap();
        let (ticket, _) = book("b", &[credit("a", 1)]).unwrap();
        ticket.finish("unknown").unwrap();
        assert!(book("retry", &[credit("a", 1)]).is_err());
        let mut db = open(&path).unwrap();
        let mut proof = |account: &str, amount, reference: &str| {
            reconcile(&mut db, account, "b", "credits:demo", amount, reference)
        };
        assert!(proof("other", 0, "1").is_err());
        proof("owner", 1, "1").unwrap();
        assert!(proof("owner", 0, "1").is_err());
        proof("owner", 0, "2").unwrap();
        drop(db);
        drop(book("orphan", &[credit("a", 1)]).unwrap());
        assert!(book("after_crash", &[credit("a", 1)]).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn bounded_quantity_and_rollover() {
        let rule:Rule=serde_json::from_value(json!({"id":"example","scope":"connector","target":"demo","unit":"money:EUR","limit":200,"period":"month","offset_minutes":60,
        "prices":{"demo":{"run":{"fixed":2,"variable":{"quantity":"count","rate":3},"maximum":50}}}})).unwrap();
        let quote = |n: i64, hour: u8| {
            rule.quote(
                "demo",
                "run",
                &json!({"count":n}),
                &Caller::default(),
                time::macros::datetime!(2026-01-31 22:00 UTC)
                    .replace_hour(hour)
                    .unwrap(),
            )
        };
        let c = quote(10, 22).unwrap().unwrap();
        assert_eq!((c.estimate, c.hold), (32, 50));
        assert_ne!(c.bucket, quote(10, 23).unwrap().unwrap().bucket);
        for n in [-1, 17, i64::MAX] {
            assert!(quote(n, 22).is_err())
        }
        assert!(rule
            .quote(
                "demo",
                "bad",
                &json!({}),
                &Caller::default(),
                OffsetDateTime::now_utc()
            )
            .is_err());
    }
}
