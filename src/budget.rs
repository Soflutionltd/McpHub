//! Optional local limits. A reservation is durable before dispatch and survives a crash.
use rusqlite::{params, Connection, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::Duration,
};
use time::{OffsetDateTime, UtcOffset};

type Check<T> = Result<T, &'static str>;
const DATABASE: &str = "Budget ledger unavailable";
const INVALID: &str = "Invalid budget policy";
pub const DENY: &str = "[non transmis] Budget: ";

#[derive(Default, Clone)]
pub struct Caller {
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
fn binding(key: &str, caller: &Caller) -> Check<String> {
    if caller.remote.is_some() {
        return Err("No verified local identity for remote caller");
    }
    std::env::var(format!("MCPHUB_BUDGET_{key}"))
        .ok()
        .filter(|v| !v.trim().is_empty())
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
            && binding(scope, caller)? != target.ok_or(INVALID)?
        {
            return Ok(None);
        }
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
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)
            .map_err(|_| DATABASE)?;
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
    if warn {
        crate::health::send_notification("McpHub", "Budget warning threshold reached.")
    }
    Ok(Some(ticket))
}
pub async fn reserve(server: &str, params: &Value) -> Result<Option<Ticket>, String> {
    let home = crate::instance::hub_dir();
    if matches!(home.join("budgets.json").try_exists(), Ok(false)) {
        return Ok(None);
    }
    let caller = CALLER.try_with(Clone::clone).unwrap_or_default();
    let server = crate::child::pin_key(server).to_owned();
    let params = params.clone();
    tokio::task::spawn_blocking(move || {
        prepare(
            &home,
            &server,
            params["name"].as_str().ok_or(INVALID)?,
            &params["arguments"],
            &caller,
        )
    })
    .await
    .unwrap_or(Err(DATABASE))
    .map_err(|reason| format!("{DENY}{reason}"))
}

impl Ticket {
    fn finish(self, status: &str) -> Check<()> {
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
