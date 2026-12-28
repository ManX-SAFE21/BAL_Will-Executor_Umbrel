//! Umbrel-specific HTTP endpoints (the SAFE21 dashboard backend), layered on
//! top of the vanilla upstream bal-server.
//!
//! WHY A SEPARATE MODULE: to keep upstream `src/` pristine so future syncs from
//! the Gitea source are trivial. The only touch-points in upstream files are:
//!   - `lib.rs`            : `pub mod umbrel_api;`   (feature-gated)
//!   - `bal-server.rs main`: `.configure(bal_server::umbrel_api::configure)`
//!   - `db.rs`             : one ALTER TABLE adding the `confirmations` column
//! Everything else the Umbrel product needs lives here.
//!
//! DESIGN: handlers are self-contained. They read configuration from the
//! environment and open their own SQLite connection per request via
//! `crate::db::open_db`, so this module does NOT depend on the binary's
//! private `AppState`. Endpoints are registered under non-colliding paths so
//! the upstream router stays untouched.

use actix_web::{HttpRequest, HttpResponse, Responder, web};
use bitcoin::Transaction;
use hex_conservative::FromHex;
use serde::{Deserialize, Serialize};
use sqlite::{State, Value};
use std::env;
use std::fs;
use std::path::Path;

use crate::db::open_db;

const NETWORKS: [&str; 5] = ["bitcoin", "testnet", "testnet4", "signet", "regtest"];

// ---------------------------------------------------------------------------
// Config helpers (self-contained — read straight from the environment)
// ---------------------------------------------------------------------------

fn db_file() -> String {
    env::var("BAL_SERVER_DB_FILE").unwrap_or_else(|_| "bal.db".to_string())
}

/// Does `addr` parse as a mainnet Bitcoin address?
///
/// The dashboard's address is the one `entrypoint-server.sh` maps to
/// `BAL_SERVER_BITCOIN_ADDRESS`, i.e. mainnet — and it is where every future
/// fee is paid. A typo here silently sends income to an address nobody holds,
/// and nothing downstream would complain, so refuse it at the door.
fn is_valid_bitcoin_address(addr: &str) -> bool {
    use std::str::FromStr;
    bitcoin::Address::from_str(addr)
        .map(|a| a.is_valid_for_network(bitcoin::Network::Bitcoin))
        .unwrap_or(false)
}

fn net_from_str(s: &str) -> bitcoin::Network {
    match s {
        "regtest" => bitcoin::Network::Regtest,
        "testnet" => bitcoin::Network::Testnet,
        "testnet4" => bitcoin::Network::Testnet4,
        "signet" => bitcoin::Network::Signet,
        _ => bitcoin::Network::Bitcoin,
    }
}

/// Read one parameter from a raw query string (everything after `?`).
/// Returns the still-URL-encoded value; callers sanitize as needed.
fn query_param(qs: &str, key: &str) -> Option<String> {
    qs.split('&').find_map(|pair| {
        let mut it = pair.splitn(2, '=');
        match (it.next(), it.next()) {
            (Some(k), v) if k == key => Some(v.unwrap_or("").to_string()),
            _ => None,
        }
    })
}

// ---------------------------------------------------------------------------
// Response types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub struct StatsResponse {
    pub report_date: String,
    pub chain: String,
    pub totals: i64,
    pub waiting: i64,
    pub sent: i64,
    pub failed: i64,
    pub waiting_profit: i64,
    pub sent_profit: i64,
    pub missed_profit: i64,
    pub unique_inputs: i64,
    // Umbrel additions (need the `confirmations` column):
    pub confirmed_profit: i64,
    pub mempool_profit: i64,
    // Umbrel, see value.rs. None until the pusher has checked the coins.
    pub protected_sats: Option<i64>,
    pub active_plans: Option<i64>,
    pub expected_fees: Option<i64>,
    /// Wills confirmed on chain through this executor.
    pub delivered: i64,
    /// Day of the first envelope received.
    pub since: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TxListEntry {
    pub txid: String,
    pub network: String,
    pub our_fees: String,
    pub our_address: String,
    pub status: i64,
    pub locktime: i64,
    pub date_creation: String,
    pub confirmations: i64,
    /// UMBREL retry: waiting (status 0) after a rejected broadcast; the
    /// pusher sends it again at every block (push_err holds the reason).
    pub retrying: bool,
    /// UMBREL retry: status 2 because the transaction is invalid by consensus
    /// (push_err starts with "rejected:"); never sent again.
    pub rejected: bool,
    /// UMBREL fee levels: which copy of the will this is, and how many the
    /// will has (1 of 1 for a will with a single fee).
    pub level: i64,
    pub levels: i64,
    /// UMBREL fee levels: not broadcast because another level of the same
    /// will is in the mempool or confirmed.
    pub replaced: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TxListResponse {
    pub total: i64,
    pub txs: Vec<TxListEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct InputEntry {
    pub in_txid: String,
    pub in_vout: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OutputEntry {
    pub script_pubkey: String,
    pub amount: String,
    pub vout: String,
    pub address: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TxDetailResponse {
    pub txid: String,
    pub network: String,
    pub our_fees: String,
    pub our_address: String,
    pub status: i64,
    pub locktime: i64,
    pub date_creation: String,
    pub date_update: String,
    pub tx: String,
    pub push_err: Option<String>,
    pub network_fees: String,
    pub total_output: String,
    pub inputs: Vec<InputEntry>,
    pub outputs: Vec<OutputEntry>,
    pub confirmations: i64,
    /// UMBREL retry: earliest time (unix seconds) of the next broadcast
    /// attempt of a rejected transaction; None when not retrying.
    pub retry_next: Option<i64>,
}

// ---------------------------------------------------------------------------
// GET /txstats/{network}
// Extended per-network stats: base tbl_stats row + confirmed_profit and
// mempool_profit computed from the `confirmations` column (Umbrel additions).
// ---------------------------------------------------------------------------

async fn stats(path: web::Path<String>) -> impl Responder {
    let chain = path.into_inner();
    if !NETWORKS.contains(&chain.as_str()) {
        return HttpResponse::NotFound().body("unknown network");
    }
    let db = match open_db(&db_file()) {
        Ok(d) => d,
        Err(e) => {
            log::error!("umbrel stats: db open failed: {}", e);
            return HttpResponse::InternalServerError().body("db error");
        }
    };
    // The chain is bound; the subqueries reference the column `s.chain`, so no
    // user text is ever interpolated into the SQL.
    let sql = "SELECT s.report_date, s.chain, s.totals, s.waiting, s.sent, s.failed, \
               s.waiting_profit, s.sent_profit, s.missed_profit, s.unique_inputs, \
               IFNULL((SELECT SUM(CAST(our_fees AS INTEGER)) FROM tbl_tx \
                       WHERE status=1 AND confirmations>0 AND network=s.chain), 0) AS confirmed_profit, \
               IFNULL((SELECT SUM(CAST(our_fees AS INTEGER)) FROM tbl_tx \
                       WHERE status=1 AND confirmations=0 AND network=s.chain), 0) AS mempool_profit, \
               v.protected_sats, v.active_plans, v.expected_fees, \
               (SELECT COUNT(DISTINCT COALESCE(will_key, txid)) FROM tbl_tx \
                       WHERE status=1 AND confirmations>0 AND network=s.chain) AS delivered, \
               (SELECT date(MIN(date_creation)) FROM tbl_tx \
                       WHERE network=s.chain AND tx IS NOT NULL AND tx != '') AS since \
               FROM tbl_stats s LEFT JOIN tbl_value v ON v.chain = s.chain WHERE s.chain = ?";
    let mut stmt = match db.prepare(sql) {
        Ok(s) => s,
        Err(e) => {
            log::error!("umbrel stats: prepare failed: {}", e);
            return HttpResponse::InternalServerError().body("db error");
        }
    };
    if let Err(e) = stmt.bind((1, Value::String(chain.clone()))) {
        log::error!("umbrel stats: bind failed: {}", e);
        return HttpResponse::InternalServerError().body("db error");
    }
    let mut out: Vec<StatsResponse> = Vec::new();
    while let Ok(State::Row) = stmt.next() {
        out.push(StatsResponse {
            report_date: stmt.read::<String, _>("report_date").unwrap_or_default(),
            chain: stmt.read::<String, _>("chain").unwrap_or_default(),
            totals: stmt.read::<i64, _>("totals").unwrap_or(0),
            waiting: stmt.read::<i64, _>("waiting").unwrap_or(0),
            sent: stmt.read::<i64, _>("sent").unwrap_or(0),
            failed: stmt.read::<i64, _>("failed").unwrap_or(0),
            waiting_profit: stmt.read::<i64, _>("waiting_profit").unwrap_or(0),
            sent_profit: stmt.read::<i64, _>("sent_profit").unwrap_or(0),
            missed_profit: stmt.read::<i64, _>("missed_profit").unwrap_or(0),
            unique_inputs: stmt.read::<i64, _>("unique_inputs").unwrap_or(0),
            confirmed_profit: stmt.read::<i64, _>("confirmed_profit").unwrap_or(0),
            mempool_profit: stmt.read::<i64, _>("mempool_profit").unwrap_or(0),
            protected_sats: stmt.read::<Option<i64>, _>("protected_sats").ok().flatten().map(crate::value::rounded),
            active_plans: stmt.read::<Option<i64>, _>("active_plans").ok().flatten(),
            expected_fees: stmt.read::<Option<i64>, _>("expected_fees").ok().flatten(),
            delivered: stmt.read::<i64, _>("delivered").unwrap_or(0),
            since: stmt.read::<Option<String>, _>("since").ok().flatten(),
        });
    }
    HttpResponse::Ok().json(out)
}

/// SQL count of the lower (or higher) fee levels of the row in `tbl_tx`.
///
/// An UPDATE of a will has the same coins and heirs as the version it replaces,
/// so `will_key` alone does not tell the two apart. Fee levels are delivered
/// together, and the later one pays more: same coins, so less to the outputs.
fn other_levels_sql(higher: bool) -> String {
    let (when, paid) = if higher { (">", "<") } else { ("<", ">") };
    let out = |t: &str| format!("(SELECT SUM(CAST(o.amount AS INTEGER)) FROM tbl_out o WHERE o.txid = {t}.txid)");
    format!(
        "(SELECT COUNT(*) FROM tbl_tx s WHERE s.will_key = tbl_tx.will_key AND s.network = tbl_tx.network \
          AND s.locktime {when} tbl_tx.locktime \
          AND ABS(strftime('%s', s.date_creation) - strftime('%s', tbl_tx.date_creation)) <= 60 \
          AND {} {paid} {})",
        out("s"),
        out("tbl_tx")
    )
}

// ---------------------------------------------------------------------------
// GET /txlist?network=&show_failed=&search=&limit=&offset=&sort=&dir=
// Paginated / searchable / sortable transaction list. Fully parameterized;
// ORDER BY chosen from a fixed whitelist; txid search sanitized to hex.
// ---------------------------------------------------------------------------

async fn txlist(req: HttpRequest) -> impl Responder {
    let qs = req.query_string();
    let network = query_param(qs, "network").filter(|s| !s.is_empty());
    let show_failed = query_param(qs, "show_failed").as_deref() == Some("1");
    let search: String = query_param(qs, "search")
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(64)
        .collect();
    let limit: i64 = query_param(qs, "limit")
        .and_then(|s| s.parse().ok())
        .unwrap_or(25)
        .clamp(1, 200);
    let offset: i64 = query_param(qs, "offset")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
        .max(0);
    let order_expr = match query_param(qs, "sort").as_deref() {
        Some("txid") => "txid",
        Some("network") => "network",
        Some("our_fees") => "CAST(our_fees AS INTEGER)",
        Some("locktime") => "locktime",
        // Lifecycle order of the unified UI "State" column.
        Some("state") => "CASE \
            WHEN status=0 THEN 0 \
            WHEN status=1 AND confirmations>0 THEN 2 \
            WHEN status=1 THEN 1 \
            WHEN status=2 AND confirmations=-1 THEN 3 \
            ELSE 4 END",
        _ => "date_creation",
    };
    let dir = if query_param(qs, "dir").as_deref() == Some("asc") {
        "ASC"
    } else {
        "DESC"
    };

    // A row without a transaction is a placeholder: nothing to show.
    let mut where_parts: Vec<&str> = vec!["tx IS NOT NULL AND tx != ''"];
    let mut binds: Vec<Value> = Vec::new();
    if let Some(ref net) = network {
        where_parts.push("network = ?");
        binds.push(Value::String(net.clone()));
    }
    if !show_failed {
        where_parts.push("status IN (0,1)");
    }
    if !search.is_empty() {
        where_parts.push("txid LIKE ?");
        binds.push(Value::String(format!("{}%", search)));
    }
    let where_sql = where_parts.join(" AND ");

    let db = match open_db(&db_file()) {
        Ok(d) => d,
        Err(e) => {
            log::error!("umbrel txlist: db open failed: {}", e);
            return HttpResponse::InternalServerError().body("db error");
        }
    };

    let count_sql = format!("SELECT COUNT(*) AS c FROM tbl_tx WHERE {}", where_sql);
    let mut total: i64 = 0;
    if let Ok(mut cstmt) = db.prepare(&count_sql) {
        for (i, v) in binds.iter().enumerate() {
            let _ = cstmt.bind((i + 1, v.clone()));
        }
        if let Ok(State::Row) = cstmt.next() {
            total = cstmt.read::<i64, _>("c").unwrap_or(0);
        }
    }

    let select_sql = format!(
        "SELECT txid, network, our_fees, our_address, status, locktime, date_creation, confirmations, \
         (status = 0 AND push_err IS NOT NULL AND push_err != '') AS retrying, \
         (status = 2 AND push_err LIKE 'rejected:%') AS rejected, \
         1 + {} AS level, \
         1 + {} + {} AS levels, \
         (status != 1 AND EXISTS (SELECT 1 FROM tbl_tx s WHERE s.will_key = tbl_tx.will_key \
              AND s.network = tbl_tx.network AND s.status = 1)) AS replaced \
         FROM tbl_tx WHERE {} ORDER BY {} {} LIMIT ? OFFSET ?",
        other_levels_sql(false), other_levels_sql(false), other_levels_sql(true), where_sql, order_expr, dir
    );
    let mut txs: Vec<TxListEntry> = Vec::new();
    if let Ok(mut stmt) = db.prepare(&select_sql) {
        let mut i: usize = 1;
        for v in &binds {
            let _ = stmt.bind((i, v.clone()));
            i += 1;
        }
        let _ = stmt.bind((i, Value::Integer(limit)));
        let _ = stmt.bind((i + 1, Value::Integer(offset)));
        while let Ok(State::Row) = stmt.next() {
            txs.push(TxListEntry {
                txid: stmt.read::<String, _>("txid").unwrap_or_default(),
                network: stmt.read::<String, _>("network").unwrap_or_default(),
                our_fees: stmt.read::<String, _>("our_fees").unwrap_or_default(),
                our_address: stmt.read::<String, _>("our_address").unwrap_or_default(),
                status: stmt.read::<i64, _>("status").unwrap_or(0),
                locktime: stmt.read::<i64, _>("locktime").unwrap_or(0),
                date_creation: stmt.read::<String, _>("date_creation").unwrap_or_default(),
                confirmations: stmt.read::<i64, _>("confirmations").unwrap_or(0),
                retrying: stmt.read::<i64, _>("retrying").unwrap_or(0) != 0,
                rejected: stmt.read::<i64, _>("rejected").unwrap_or(0) != 0,
                level: stmt.read::<i64, _>("level").unwrap_or(1),
                levels: stmt.read::<i64, _>("levels").unwrap_or(1),
                replaced: stmt.read::<i64, _>("replaced").unwrap_or(0) != 0,
            });
        }
    }

    HttpResponse::Ok().json(TxListResponse { total, txs })
}

// ---------------------------------------------------------------------------
// GET /txdetail?txid=<hex>
// Full detail for one transaction, including decoded inputs/outputs.
// ---------------------------------------------------------------------------

async fn txdetail(req: HttpRequest) -> impl Responder {
    let txid: String = query_param(req.query_string(), "txid")
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(64)
        .collect();
    if txid.is_empty() {
        return HttpResponse::BadRequest().body("missing txid");
    }

    let db = match open_db(&db_file()) {
        Ok(d) => d,
        Err(e) => {
            log::error!("umbrel txdetail: db open failed: {}", e);
            return HttpResponse::InternalServerError().body("db error");
        }
    };
    let mut stmt = match db.prepare("SELECT * FROM tbl_tx WHERE txid = ? LIMIT 1") {
        Ok(s) => s,
        Err(e) => {
            log::error!("umbrel txdetail: prepare failed: {}", e);
            return HttpResponse::InternalServerError().body("db error");
        }
    };
    if stmt.bind((1, txid.as_str())).is_err() {
        return HttpResponse::InternalServerError().body("db error");
    }

    let mut data = TxDetailResponse {
        txid: String::new(),
        network: String::new(),
        our_fees: String::new(),
        our_address: String::new(),
        status: 0,
        locktime: 0,
        date_creation: String::new(),
        date_update: String::new(),
        tx: String::new(),
        push_err: None,
        network_fees: String::new(),
        total_output: String::new(),
        inputs: vec![],
        outputs: vec![],
        confirmations: 0,
        retry_next: None,
    };

    if let Ok(State::Row) = stmt.next() {
        data.txid = stmt.read::<String, _>("txid").unwrap_or_default();
        data.network = stmt.read::<String, _>("network").unwrap_or_default();
        data.our_fees = stmt.read::<String, _>("our_fees").unwrap_or_default();
        data.our_address = stmt.read::<String, _>("our_address").unwrap_or_default();
        data.status = stmt.read::<i64, _>("status").unwrap_or(0);
        data.locktime = stmt.read::<i64, _>("locktime").unwrap_or(0);
        data.date_creation = stmt.read::<String, _>("date_creation").unwrap_or_default();
        data.date_update = stmt.read::<String, _>("date_update").unwrap_or_default();
        data.tx = stmt.read::<String, _>("tx").unwrap_or_default();
        data.push_err = stmt.read::<String, _>("push_err").ok();
        data.network_fees = stmt.read::<String, _>("network_fees").unwrap_or_default();
        data.confirmations = stmt.read::<i64, _>("confirmations").unwrap_or(0);
        data.retry_next = stmt.read::<Option<i64>, _>("retry_next").ok().flatten();

        let bitcoin_network = net_from_str(&data.network);

        if let Ok(mut inp_stmt) = db.prepare("SELECT in_txid, in_vout FROM tbl_inp WHERE txid = ?") {
            let _ = inp_stmt.bind((1, txid.as_str()));
            while let Ok(State::Row) = inp_stmt.next() {
                data.inputs.push(InputEntry {
                    in_txid: inp_stmt.read::<String, _>("in_txid").unwrap_or_default(),
                    in_vout: inp_stmt.read::<String, _>("in_vout").unwrap_or_default(),
                });
            }
        }

        // Decode the raw tx once to recover output addresses for legacy rows.
        let tx_output_data: Vec<(bitcoin::ScriptBuf, u64)> = if !data.tx.is_empty() {
            Vec::<u8>::from_hex(&data.tx)
                .ok()
                .and_then(|b| consensus_deserialize(&b))
                .map(|t| {
                    t.output
                        .into_iter()
                        .map(|o| (o.script_pubkey, o.value.to_sat()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        } else {
            vec![]
        };

        if let Ok(mut out_stmt) = db
            .prepare("SELECT script_pubkey, amount, vout, address FROM tbl_out WHERE txid = ? ORDER BY vout")
        {
            let _ = out_stmt.bind((1, txid.as_str()));
            let mut total_out: u64 = 0;
            while let Ok(State::Row) = out_stmt.next() {
                let script_pubkey = out_stmt.read::<String, _>("script_pubkey").unwrap_or_default();
                let amount = out_stmt.read::<String, _>("amount").unwrap_or_default();
                let vout = out_stmt.read::<String, _>("vout").unwrap_or_default();
                let mut address = out_stmt.read::<String, _>("address").unwrap_or_default();
                if address.is_empty() {
                    let idx: usize = vout.parse().unwrap_or(0);
                    address = tx_output_data
                        .get(idx)
                        .and_then(|(s, _)| {
                            bitcoin::Address::from_script(s.as_script(), bitcoin_network).ok()
                        })
                        .map(|a| a.to_string())
                        .unwrap_or_default();
                }
                if let Ok(sat) = amount.parse::<u64>() {
                    total_out += sat;
                }
                data.outputs.push(OutputEntry {
                    script_pubkey,
                    address,
                    amount,
                    vout,
                });
            }
            data.total_output = total_out.to_string();
        }
    }

    HttpResponse::Ok().json(data)
}

/// Deserialize a raw Bitcoin transaction from bytes (helper kept local so the
/// call sites stay tidy).
fn consensus_deserialize(bytes: &[u8]) -> Option<Transaction> {
    bitcoin::consensus::encode::deserialize::<Transaction>(bytes).ok()
}

// ===========================================================================
// Management endpoints: backup / restore / merge / settings / branding.
// All file/SQL operations are self-contained (own connection per request).
//
// NOTE on settings: the values below (bitcoin address, fee, info) are persisted
// to settings.json, which the container entrypoint reads into the BAL_SERVER_*
// environment at startup. Upstream's config is immutable at runtime, so a
// settings change takes effect on the next container restart (see AGENTS.md).
// ===========================================================================

#[derive(Debug, Serialize, Deserialize, Default)]
struct BitcoinSettings {
    #[serde(default)]
    address: String,
    #[serde(default)]
    fee: u64,
    #[serde(default)]
    info: String,
    #[serde(default)]
    logo_text: String,
    #[serde(default)]
    logo_format: String,
    // Testnet4, served when the "Will Executor Testnet4" app (its node and
    // pusher) is installed next to this one. Empty = testnet4 not offered.
    #[serde(default)]
    testnet4_address: String,
    #[serde(default)]
    testnet4_fee: u64,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct BackupConfig {
    #[serde(default)]
    backup_path: String,
}

// ---- path helpers (all derived from the db_file directory) ----

fn data_dir() -> std::path::PathBuf {
    Path::new(&db_file())
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

fn settings_path() -> String {
    data_dir().join("settings.json").to_string_lossy().into_owned()
}

fn logo_path() -> String {
    data_dir().join("custom_logo").to_string_lossy().into_owned()
}

fn backup_config_path() -> String {
    data_dir()
        .join("backup_config.json")
        .to_string_lossy()
        .into_owned()
}

fn load_settings() -> BitcoinSettings {
    fs::read_to_string(settings_path())
        .ok()
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_default()
}

fn save_settings(s: &BitcoinSettings) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(s).unwrap_or_default();
    fs::write(settings_path(), json)
}

fn load_backup_config() -> BackupConfig {
    fs::read_to_string(backup_config_path())
        .ok()
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_default()
}

fn backup_dir() -> String {
    let c = load_backup_config();
    if !c.backup_path.is_empty() {
        return c.backup_path;
    }
    data_dir().join("backup").to_string_lossy().into_owned()
}

// ---- image helpers (for custom branding logo) ----

fn detect_image_format(data: &[u8]) -> Option<&'static str> {
    if data.len() < 4 {
        return None;
    }
    if data[0] == 0x89 && data[1] == b'P' && data[2] == b'N' && data[3] == b'G' {
        return Some("png");
    }
    if data[0] == 0xff && data[1] == 0xd8 {
        return Some("jpeg");
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Some("webp");
    }
    let head = std::str::from_utf8(&data[..data.len().min(256)]).unwrap_or("");
    if head.trim_start().starts_with("<?xml") || head.trim_start().starts_with("<svg") {
        return Some("svg");
    }
    None
}

fn mime_for_format(fmt: &str) -> &'static str {
    match fmt {
        "png" => "image/png",
        "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

// Recompute per-network tbl_stats from tbl_tx (used after a merge/restore).
// One row per will, as in the pusher: see db::wills_sql.
fn recompute_stats_sql() -> String {
    let wills = crate::db::wills_sql(
        "status = 0 AND (locktime < 500000000 OR locktime > CAST(strftime('%s','now') AS INTEGER))",
    );
    format!("WITH w AS ({wills}) INSERT INTO tbl_stats(report_date, chain, totals, waiting, sent, failed, waiting_profit, sent_profit, missed_profit, unique_inputs) \
SELECT CURRENT_TIMESTAMP, network, COUNT(*), \
SUM(CASE WHEN NOT is_sent AND is_waiting THEN 1 ELSE 0 END), \
SUM(CASE WHEN is_sent THEN 1 ELSE 0 END), \
SUM(CASE WHEN NOT is_sent AND NOT is_open THEN 1 ELSE 0 END), \
COALESCE(SUM(CASE WHEN NOT is_sent AND is_waiting THEN fee ELSE 0 END), 0), \
COALESCE(SUM(CASE WHEN is_sent THEN fee ELSE 0 END), 0), \
COALESCE(SUM(CASE WHEN NOT is_sent AND NOT is_open THEN fee ELSE 0 END), 0), 0 \
FROM w GROUP BY network")
}

/// Merge all rows from a server-local SQLite file at `src` into the live db
/// (INSERT OR IGNORE, then recompute stats). Shared by /merge and /restore.
/// Does the SQLite file at `path` actually carry the three tables a merge
/// needs? This has to EXECUTE the query: `prepare()` alone succeeds on any
/// readable SQLite file regardless of its schema, which is how the original
/// check passed everything.
fn db_has_our_tables(path: &str) -> bool {
    let db = match open_db(path) {
        Ok(d) => d,
        Err(_) => return false,
    };
    let mut stmt = match db.prepare(
        "SELECT COUNT(*) AS n FROM sqlite_master \
         WHERE type='table' AND name IN ('tbl_tx','tbl_inp','tbl_out')",
    ) {
        Ok(s) => s,
        Err(_) => return false,
    };
    matches!(stmt.next(), Ok(State::Row)) && stmt.read::<i64, _>("n").unwrap_or(0) == 3
}

/// Column names of `schema.table` (schema "main" or "bak"), in table order.
fn table_columns(db: &sqlite::Connection, schema: &str, table: &str) -> Result<Vec<String>, String> {
    // Both names are fixed strings from merge_from_db, never user input.
    let mut stmt = db
        .prepare(format!("PRAGMA {}.table_info({})", schema, table))
        .map_err(|e| e.to_string())?;
    let mut cols = Vec::new();
    while let Ok(State::Row) = stmt.next() {
        cols.push(stmt.read::<String, _>("name").map_err(|e| e.to_string())?);
    }
    Ok(cols)
}

/// `INSERT OR IGNORE INTO t(cols) SELECT cols FROM bak.t` over the columns
/// both databases share. Column names come from an uploaded file, so only
/// plain identifiers are accepted, and they are quoted.
fn merge_sql(db: &sqlite::Connection, table: &str) -> Result<String, String> {
    let ours = table_columns(db, "main", table)?;
    let theirs = table_columns(db, "bak", table)?;
    if theirs.is_empty() {
        return Err(format!("{} missing in the backup", table));
    }
    let common: Vec<String> = ours
        .into_iter()
        .filter(|c| theirs.iter().any(|t| t.eq_ignore_ascii_case(c)))
        .filter(|c| !c.is_empty() && c.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_'))
        .map(|c| format!("\"{}\"", c))
        .collect();
    if common.is_empty() {
        return Err(format!("{}: no common columns", table));
    }
    let cols = common.join(",");
    Ok(format!(
        "INSERT OR IGNORE INTO main.{t}({c}) SELECT {c} FROM bak.{t}",
        t = table,
        c = cols
    ))
}

/// Merge all rows from a server-local SQLite file at `src` into the live db
/// (INSERT OR IGNORE, then recompute stats). Shared by /merge and /restore.
///
/// Every step is checked: the original ignored all of them with `let _ =` and
/// still answered `{"status":"ok"}`, so a merge that silently did nothing —
/// or that deleted tbl_stats and failed to rebuild it — looked successful.
fn merge_from_db(src: &str) -> HttpResponse {
    let db = match open_db(&db_file()) {
        Ok(d) => d,
        Err(e) => {
            return HttpResponse::InternalServerError()
                .body(format!("{{\"error\":\"db open: {}\"}}", e));
        }
    };

    let fail = |db: &sqlite::Connection, step: &str, e: String| -> HttpResponse {
        let _ = db.execute("ROLLBACK");
        let _ = db.execute("DETACH DATABASE bak");
        log::error!("umbrel merge: {} failed: {}", step, e);
        HttpResponse::InternalServerError()
            .body(format!("{{\"error\":\"{} failed: {}\"}}", step, e))
    };

    if let Err(e) = db.execute("BEGIN IMMEDIATE") {
        return HttpResponse::InternalServerError()
            .body(format!("{{\"error\":\"begin: {}\"}}", e));
    }

    // Bind the path instead of interpolating it into the SQL text.
    match db.prepare("ATTACH DATABASE ? AS bak") {
        Ok(mut stmt) => {
            if let Err(e) = stmt.bind((1, Value::String(src.to_string()))) {
                return fail(&db, "attach-bind", e.to_string());
            }
            if let Err(e) = stmt.next() {
                return fail(&db, "attach", e.to_string());
            }
        }
        Err(e) => return fail(&db, "attach-prepare", e.to_string()),
    }

    // Required: validated to exist before we got here. Columns are copied BY
    // NAME (those both databases have): `SELECT *` needs the same columns in
    // the same order, so every backup taken before a column was added (e.g.
    // retry_since/retry_next in umbrel.9) would fail to restore. Columns the
    // backup lacks take their default (NULL, or 0 for confirmations).
    for step in ["tbl_tx", "tbl_inp", "tbl_out"] {
        let sql = match merge_sql(&db, step) {
            Ok(s) => s,
            Err(e) => return fail(&db, step, e),
        };
        if let Err(e) = db.execute(sql) {
            return fail(&db, step, e.to_string());
        }
    }

    // Optional: older backups legitimately lack these, so a failure here is
    // reported but must not abort an otherwise good merge.
    let mut skipped: Vec<&str> = Vec::new();
    if db
        .execute("INSERT OR IGNORE INTO tbl_xpub(network,xpub) SELECT network,xpub FROM bak.tbl_xpub")
        .is_err()
    {
        skipped.push("tbl_xpub");
    }
    if merge_sql(&db, "tbl_address").and_then(|s| db.execute(s).map_err(|e| e.to_string())).is_err() {
        skipped.push("tbl_address");
    }

    // Stats are derived: deleting them is only safe if the rebuild succeeds.
    if let Err(e) = db.execute("DELETE FROM tbl_stats") {
        return fail(&db, "clear-stats", e.to_string());
    }
    if let Err(e) = db.execute(recompute_stats_sql()) {
        return fail(&db, "recompute-stats", e.to_string());
    }

    let _ = db.execute("DETACH DATABASE bak");
    if let Err(e) = db.execute("COMMIT") {
        return fail(&db, "commit", e.to_string());
    }

    HttpResponse::Ok().json(serde_json::json!({
        "status": "ok",
        "skipped_tables": skipped,
    }))
}

// ---- database snapshots ----

const AUTO_BACKUP_EVERY_DAYS: i64 = 7;
const AUTO_BACKUP_KEEP: usize = 12;
const AUTO_BACKUP_CHECK_SECS: u64 = 3600;

/// Write a consistent copy of the database, WAL content included, to `dest`
/// (which must not exist yet).
fn snapshot_db(db_file: &str, dest: &Path) -> Result<(), String> {
    let db = open_db(db_file)?;
    let dest = dest.to_string_lossy().replace('\'', "''");
    db.execute(format!("VACUUM INTO '{}';", dest))
        .map_err(|e| e.to_string())
}

/// Date of an automatic backup from its name (`bal-YYYYMMDD.db`). Downloaded
/// (`bal-backup-*.db`) or hand-named files do not match, so they are never pruned.
fn auto_backup_date(name: &str) -> Option<chrono::NaiveDate> {
    let date = name.strip_prefix("bal-")?.strip_suffix(".db")?;
    if date.len() != 8 {
        return None;
    }
    chrono::NaiveDate::parse_from_str(date, "%Y%m%d").ok()
}

/// Create a backup if the newest automatic one is at least a week old (or none
/// exists), then keep only the newest `AUTO_BACKUP_KEEP`. Works from the file
/// dates rather than a weekday, so a backup missed while offline is caught up.
/// Returns the new file's name, or None if no backup was due.
fn run_auto_backup(
    db_file: &str,
    dir: &Path,
    today: chrono::NaiveDate,
) -> Result<Option<String>, String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut existing: Vec<(chrono::NaiveDate, String)> = fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            auto_backup_date(&name).map(|d| (d, name))
        })
        .collect();
    existing.sort();
    if let Some((newest, _)) = existing.last() {
        if (today - *newest).num_days() < AUTO_BACKUP_EVERY_DAYS {
            return Ok(None);
        }
    }

    let name = format!("bal-{}.db", today.format("%Y%m%d"));
    // Via a temp name, so an interrupted run never leaves a partial "bal-*.db".
    let tmp = dir.join(format!("{}.tmp", name));
    let _ = fs::remove_file(&tmp);
    snapshot_db(db_file, &tmp)?;
    fs::rename(&tmp, dir.join(&name)).map_err(|e| e.to_string())?;

    existing.push((today, name.clone()));
    let excess = existing.len().saturating_sub(AUTO_BACKUP_KEEP);
    for (_, old) in existing.iter().take(excess) {
        if let Err(e) = fs::remove_file(dir.join(old)) {
            log::warn!("auto backup: cannot remove {}: {}", old, e);
        }
    }
    Ok(Some(name))
}

fn start_auto_backup_thread() {
    std::thread::spawn(|| {
        loop {
            let today = chrono::Utc::now().date_naive();
            match run_auto_backup(&db_file(), Path::new(&backup_dir()), today) {
                Ok(Some(name)) => log::info!("auto backup: created {}", name),
                Ok(None) => log::debug!("auto backup: not due yet"),
                Err(e) => log::error!("auto backup failed: {}", e),
            }
            std::thread::sleep(std::time::Duration::from_secs(AUTO_BACKUP_CHECK_SECS));
        }
    });
}

// ---- handlers ----

async fn backup() -> impl Responder {
    // Never read bal.db directly: in WAL mode the newest transactions are still
    // in bal.db-wal, and a copy of the main file alone would silently lack them.
    let tmp = data_dir().join(format!(
        "backup-download-{}-{}.tmp",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let result = snapshot_db(&db_file(), &tmp).and_then(|_| fs::read(&tmp).map_err(|e| e.to_string()));
    let _ = fs::remove_file(&tmp);
    match result {
        Ok(data) => {
            let filename = format!("bal-backup-{}.db", chrono::Utc::now().format("%Y%m%d"));
            HttpResponse::Ok()
                .insert_header(("Content-Type", "application/octet-stream"))
                .insert_header((
                    "Content-Disposition",
                    format!("attachment; filename=\"{}\"", filename),
                ))
                .body(data)
        }
        Err(e) => HttpResponse::InternalServerError().body(format!("error: {}", e)),
    }
}

async fn backups_list() -> impl Responder {
    let dir = backup_dir();
    let mut backups: Vec<serde_json::Value> = vec![];
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if let Ok(md) = entry.metadata() {
                if md.is_file() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.ends_with(".db") {
                        let modified = md
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        backups.push(serde_json::json!({
                            "filename": name,
                            "size": md.len(),
                            "modified": modified
                        }));
                    }
                }
            }
        }
    }
    backups.sort_by(|a, b| {
        b["modified"]
            .as_i64()
            .unwrap_or(0)
            .cmp(&a["modified"].as_i64().unwrap_or(0))
    });
    HttpResponse::Ok().json(backups)
}

async fn backup_config() -> impl Responder {
    HttpResponse::Ok().json(load_backup_config())
}

async fn set_backup_config(body: web::Bytes) -> impl Responder {
    let cfg: BackupConfig = match serde_json::from_slice(&body) {
        Ok(c) => c,
        Err(e) => return HttpResponse::BadRequest().body(format!("Invalid JSON: {}", e)),
    };
    // This value becomes `backup_dir()`, which /restore joins a filename onto
    // and the automatic backup writes into. `restore` sanitizes only the
    // filename, so an unvalidated directory here would move the whole target
    // elsewhere. Empty means "use the default next to the database".
    if !cfg.backup_path.is_empty() {
        let p = Path::new(&cfg.backup_path);
        if !p.is_absolute() {
            return HttpResponse::BadRequest()
                .body("{\"error\":\"backup path must be absolute\"}");
        }
        if p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return HttpResponse::BadRequest()
                .body("{\"error\":\"backup path must not contain '..'\"}");
        }
    }
    let json = serde_json::to_string_pretty(&cfg).unwrap_or_default();
    match fs::write(backup_config_path(), json) {
        Ok(_) => HttpResponse::Ok().body("ok"),
        Err(e) => HttpResponse::InternalServerError().body(format!("error: {}", e)),
    }
}

async fn merge(body: web::Bytes) -> impl Responder {
    // Staged inside the app's own data directory, not /tmp: a predictable name
    // in a world-writable directory invites a symlink being planted at that
    // path, and `fs::write` would follow it.
    // Unique per request, not just per process: actix serves requests
    // concurrently, so a name derived only from the PID is the SAME path for
    // two overlapping merges — the second upload would overwrite the first
    // between its validation and its merge, and the database actually merged
    // would not be the one that passed the check.
    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = data_dir()
        .join(format!("merge-upload-{}-{}.db.tmp", std::process::id(), uniq))
        .to_string_lossy()
        .into_owned();

    if let Err(e) = fs::write(&tmp, &body) {
        return HttpResponse::InternalServerError()
            .body(format!("{{\"error\":\"cannot write temp file: {}\"}}", e));
    }
    if !db_has_our_tables(&tmp) {
        let _ = fs::remove_file(&tmp);
        return HttpResponse::BadRequest().body(
            "{\"error\":\"not a Will Executor database (tbl_tx/tbl_inp/tbl_out missing)\"}",
        );
    }
    let resp = merge_from_db(&tmp);
    let _ = fs::remove_file(&tmp);
    resp
}

async fn restore(path: web::Path<String>) -> impl Responder {
    let filename = path.into_inner();
    // Prevent path traversal — filename must be a plain name in the backup dir.
    if filename.contains("..") || filename.contains('/') || filename.contains('\\') {
        return HttpResponse::BadRequest().body("{\"error\":\"invalid filename\"}");
    }
    let backup_path = Path::new(&backup_dir()).join(&filename);
    if !backup_path.exists() {
        return HttpResponse::BadRequest()
            .body(format!("{{\"error\":\"backup file '{}' not found\"}}", filename));
    }
    merge_from_db(&backup_path.to_string_lossy())
}

async fn get_settings() -> impl Responder {
    let s = load_settings();
    let has_logo = Path::new(&logo_path()).exists();
    HttpResponse::Ok().json(serde_json::json!({
        "address": s.address,
        "fee": s.fee,
        "info": s.info,
        "logo_text": s.logo_text,
        "has_logo": has_logo,
        "testnet4_address": s.testnet4_address,
        "testnet4_fee": s.testnet4_fee,
    }))
}

#[derive(Debug, Deserialize)]
struct NetSettings {
    address: String,
    fee: u64,
}

// POST /settings/testnet4 — payout address and fee for testnet4. Kept apart
// from POST /settings so saving the mainnet form never touches these.
async fn set_settings_testnet4(body: web::Bytes) -> impl Responder {
    let incoming: NetSettings = match serde_json::from_slice(&body) {
        Ok(s) => s,
        Err(e) => return HttpResponse::BadRequest().body(format!("Invalid JSON: {}", e)),
    };
    let addr = incoming.address.trim().to_string();
    if !addr.is_empty() {
        use std::str::FromStr;
        let ok = bitcoin::Address::from_str(&addr)
            .map(|a| a.is_valid_for_network(bitcoin::Network::Testnet4))
            .unwrap_or(false);
        if !ok {
            return HttpResponse::BadRequest()
                .body("Not a valid testnet4 address (tb1...) — refusing to save it.");
        }
        if incoming.fee == 0 {
            return HttpResponse::BadRequest().body("Fee cannot be 0");
        }
    }
    let mut s = load_settings();
    s.testnet4_address = addr;
    s.testnet4_fee = incoming.fee;
    match save_settings(&s) {
        Ok(_) => HttpResponse::Ok().body("ok"),
        Err(e) => HttpResponse::InternalServerError().body(format!("error: {}", e)),
    }
}

async fn set_settings(body: web::Bytes) -> impl Responder {
    let incoming: BitcoinSettings = match serde_json::from_slice(&body) {
        Ok(s) => s,
        Err(e) => return HttpResponse::BadRequest().body(format!("Invalid JSON: {}", e)),
    };
    if incoming.fee == 0 {
        return HttpResponse::BadRequest().body("Fee cannot be 0");
    }
    // Merge into the persisted settings, preserving logo_format (set by upload).
    let mut s = load_settings();
    if !incoming.address.is_empty() {
        if !is_valid_bitcoin_address(&incoming.address) {
            return HttpResponse::BadRequest()
                .body("Not a valid Bitcoin (mainnet) address — refusing to save it.");
        }
        s.address = incoming.address;
    }
    s.fee = incoming.fee;
    if !incoming.info.is_empty() {
        s.info = incoming.info;
    }
    if incoming.logo_text.len() <= 30 {
        s.logo_text = incoming.logo_text;
    }
    match save_settings(&s) {
        Ok(_) => HttpResponse::Ok().body("ok"),
        Err(e) => HttpResponse::InternalServerError().body(format!("error: {}", e)),
    }
}

// POST /restart-server — explicit, admin-triggered restart so a settings
// change (address/fee/info) takes effect. Upstream reads its config once at
// startup from env vars, and entrypoint-server.sh only re-derives those env
// vars from settings.json on container start — so a running server keeps the
// old values until it restarts.
//
// SAFE BY DESIGN: this does NOT touch the Docker socket or spawn any process
// (that would need host-level Docker access — root-equivalent, and something
// this container must never have). It only exits the current process; Docker
// Compose's `restart: unless-stopped` policy on bal-server brings it back up
// within a couple of seconds, at which point the entrypoint re-reads the
// fresh settings.json. No new privileges, no new attack surface.
//
// The exit is delayed briefly so this handler's "restarting" response reaches
// the client before the process dies (an immediate exit would race the
// in-flight HTTP response and the client would see a connection reset).
async fn restart_server() -> impl Responder {
    log::warn!("umbrel: restart-server requested — exiting for Docker to restart this container");
    actix_web::rt::spawn(async {
        actix_web::rt::time::sleep(std::time::Duration::from_millis(400)).await;
        std::process::exit(0);
    });
    HttpResponse::Ok().json(serde_json::json!({"status": "restarting"}))
}

async fn upload_logo(body: web::Bytes) -> impl Responder {
    if body.len() > 204800 {
        return HttpResponse::BadRequest().body("Logo too large. Maximum 200KB.");
    }
    let fmt = match detect_image_format(&body) {
        Some(f) => f,
        None => {
            return HttpResponse::BadRequest()
                .body("Unsupported image format. Use PNG, JPEG, WebP, or SVG.");
        }
    };
    if let Err(e) = fs::write(logo_path(), &body) {
        return HttpResponse::InternalServerError().body(format!("Failed to save logo: {}", e));
    }
    let mut s = load_settings();
    s.logo_format = fmt.to_string();
    let _ = save_settings(&s);
    HttpResponse::Ok().body("ok")
}

async fn remove_logo() -> impl Responder {
    let p = logo_path();
    if Path::new(&p).exists() {
        let _ = fs::remove_file(&p);
    }
    let mut s = load_settings();
    s.logo_format.clear();
    let _ = save_settings(&s);
    HttpResponse::Ok().body("ok")
}

async fn custom_logo() -> impl Responder {
    match fs::read(logo_path()) {
        Ok(data) => {
            let mime = detect_image_format(&data)
                .map(mime_for_format)
                .unwrap_or("application/octet-stream");
            // SVG is a document, not just a picture: an uploaded one can carry
            // <script>, and browsing straight to this URL would execute it on
            // our own origin (stored XSS). `sandbox` with an empty default-src
            // kills scripting, plugins and navigation while still rendering the
            // image; `nosniff` stops a PNG/JPEG being re-interpreted as markup.
            // Applied to every format — it costs nothing for raster images.
            HttpResponse::Ok()
                .insert_header(("Content-Type", mime))
                .insert_header(("Cache-Control", "public, max-age=86400"))
                .insert_header(("X-Content-Type-Options", "nosniff"))
                .insert_header((
                    "Content-Security-Policy",
                    "default-src 'none'; style-src 'unsafe-inline'; sandbox",
                ))
                .body(data)
        }
        Err(_) => HttpResponse::NotFound().body("Not found"),
    }
}

// GET /blockheight[?network=<net>] — current chain tip published by that
// network's pusher (heartbeat). Defaults to mainnet. The whitelist also keeps
// the query value out of the file path.
async fn blockheight(req: HttpRequest) -> impl Responder {
    let file = match query_param(req.query_string(), "network")
        .filter(|n| n != "bitcoin" && NETWORKS.contains(&n.as_str()))
    {
        Some(n) => format!("block-status-{}.json", n),
        None => "block-status.json".to_string(),
    };
    match fs::read_to_string(data_dir().join(file)) {
        Ok(s) => HttpResponse::Ok()
            .content_type("application/json")
            .body(s),
        Err(_) => HttpResponse::Ok().json(serde_json::json!({ "height": null })),
    }
}

// ---------------------------------------------------------------------------
// Route registration — the single hook upstream `main()` calls.
// ---------------------------------------------------------------------------

pub fn configure(cfg: &mut web::ServiceConfig) {
    // configure() runs once per Actix worker; the backup thread must start once.
    static AUTO_BACKUP: std::sync::Once = std::sync::Once::new();
    AUTO_BACKUP.call_once(start_auto_backup_thread);

    cfg
        // read endpoints
        .service(web::resource("/txstats/{network}").route(web::get().to(stats)))
        .service(web::resource("/txlist").route(web::get().to(txlist)))
        .service(web::resource("/txdetail").route(web::get().to(txdetail)))
        // backup / restore / merge
        .service(web::resource("/backup").route(web::get().to(backup)))
        .service(web::resource("/backups/list").route(web::get().to(backups_list)))
        .service(
            web::resource("/backup/config")
                .route(web::get().to(backup_config))
                .route(web::post().to(set_backup_config)),
        )
        .service(web::resource("/merge").route(web::post().to(merge)))
        .service(web::resource("/restore/{file}").route(web::post().to(restore)))
        // settings + branding
        .service(
            web::resource("/settings")
                .route(web::get().to(get_settings))
                .route(web::post().to(set_settings)),
        )
        .service(
            web::resource("/settings/testnet4").route(web::post().to(set_settings_testnet4)),
        )
        .service(web::resource("/restart-server").route(web::post().to(restart_server)))
        .service(web::resource("/upload-logo").route(web::post().to(upload_logo)))
        .service(web::resource("/remove-logo").route(web::post().to(remove_logo)))
        .service(web::resource("/custom-logo").route(web::get().to(custom_logo)))
        .service(web::resource("/blockheight").route(web::get().to(blockheight)));
}

#[cfg(test)]
mod backup_tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("bal-backup-test-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn date(s: &str) -> chrono::NaiveDate {
        chrono::NaiveDate::parse_from_str(s, "%Y%m%d").unwrap()
    }

    /// A database with one row that is still only in the WAL file. The returned
    /// connection must stay open, or closing it would checkpoint the WAL.
    fn db_with_row_in_wal(dir: &Path) -> (String, sqlite::Connection) {
        let file = dir.join("bal.db").to_string_lossy().into_owned();
        let conn = open_db(&file).unwrap();
        conn.execute("CREATE TABLE t (v TEXT); PRAGMA wal_checkpoint(TRUNCATE); INSERT INTO t VALUES ('recent');")
            .unwrap();
        (file, conn)
    }

    fn row_count(file: &Path) -> i64 {
        let conn = sqlite::open(file).unwrap();
        let mut st = conn.prepare("SELECT COUNT(*) FROM t WHERE v = 'recent'").unwrap();
        st.next().unwrap();
        st.read::<i64, _>(0).unwrap()
    }

    #[test]
    fn snapshot_includes_rows_still_in_the_wal() {
        let dir = temp_dir("snapshot");
        let (file, _keep_open) = db_with_row_in_wal(&dir);
        assert!(fs::metadata(format!("{}-wal", file)).unwrap().len() > 0);
        let dest = dir.join("copy.db");
        snapshot_db(&file, &dest).unwrap();
        assert_eq!(row_count(&dest), 1);
    }

    #[test]
    fn first_backup_runs_then_waits_a_week() {
        let dir = temp_dir("schedule");
        let (file, _keep_open) = db_with_row_in_wal(&dir);
        let bdir = dir.join("backup");

        let name = run_auto_backup(&file, &bdir, date("20261101")).unwrap();
        assert_eq!(name.as_deref(), Some("bal-20261101.db"));
        assert_eq!(row_count(&bdir.join("bal-20261101.db")), 1);
        assert!(!bdir.join("bal-20261101.db.tmp").exists());

        assert_eq!(run_auto_backup(&file, &bdir, date("20261107")).unwrap(), None);
        assert_eq!(
            run_auto_backup(&file, &bdir, date("20261108")).unwrap().as_deref(),
            Some("bal-20261108.db")
        );
    }

    #[test]
    fn overdue_backup_is_caught_up_and_old_files_pruned() {
        let dir = temp_dir("prune");
        let (file, _keep_open) = db_with_row_in_wal(&dir);
        let bdir = dir.join("backup");
        fs::create_dir_all(&bdir).unwrap();
        for day in 1..=12 {
            fs::write(bdir.join(format!("bal-202607{:02}.db", day)), b"old").unwrap();
        }
        fs::write(bdir.join("bal-backup-20260101.db"), b"manual").unwrap();

        assert!(run_auto_backup(&file, &bdir, date("20261103")).unwrap().is_some());

        assert!(!bdir.join("bal-20260701.db").exists());
        assert!(bdir.join("bal-20260702.db").exists());
        assert!(bdir.join("bal-20261103.db").exists());
        assert!(bdir.join("bal-backup-20260101.db").exists());
    }

    /// A backup taken before the retry columns existed (and before
    /// confirmations) must still merge into a database that has them.
    #[test]
    fn merge_backup_with_older_schema() {
        let dir = temp_dir("merge-schema");
        let old = dir.join("old.db").to_string_lossy().into_owned();
        {
            let o = sqlite::open(&old).unwrap();
            o.execute("CREATE TABLE tbl_tx (txid PRIMARY KEY, date_creation TIMESTAMP DEFAULT CURRENT_TIMESTAMP, date_update TIMESTAMP DEFAULT CURRENT_TIMESTAMP, wtxid, ntxid, tx, locktime integer, network, network_fees, reqid, our_fees, our_address, status integer DEFAULT 0, push_err TEXT);
                       INSERT INTO tbl_tx(txid, tx, locktime, network, our_fees, status) VALUES ('aa', '0200', 900000, 'bitcoin', '1000', 0);")
                .unwrap();
        }
        let live = dir.join("bal.db").to_string_lossy().into_owned();
        let db = open_db(&live).unwrap();
        crate::db::create_database(&db);
        db.execute(format!("ATTACH DATABASE '{}' AS bak", old.replace('\'', "''"))).unwrap();

        let sql = merge_sql(&db, "tbl_tx").unwrap();
        assert!(!sql.contains("retry_next"), "{sql}");
        db.execute(&sql).unwrap();

        let mut st = db
            .prepare("SELECT our_fees, confirmations, retry_since, retry_next FROM tbl_tx WHERE txid = 'aa'")
            .unwrap();
        assert_eq!(st.next().unwrap(), State::Row);
        assert_eq!(st.read::<String, _>(0).unwrap(), "1000");
        assert_eq!(st.read::<i64, _>(1).unwrap(), 0);
        assert_eq!(st.read::<Option<i64>, _>(2).unwrap(), None);
        assert_eq!(st.read::<Option<i64>, _>(3).unwrap(), None);
        // The rebuilt stats count the fee levels of a will once.
        db.execute("INSERT INTO tbl_tx(txid, tx, locktime, network, our_fees, status, will_key) VALUES \
                    ('b1', '02', 900000, 'bitcoin', '500', 1, 'k'), ('b2', '02', 902160, 'bitcoin', '500', 0, 'k')")
            .unwrap();
        db.execute(recompute_stats_sql()).unwrap();
        let mut ss = db.prepare("SELECT totals, waiting, sent, failed, waiting_profit, sent_profit FROM tbl_stats").unwrap();
        assert_eq!(ss.next().unwrap(), State::Row);
        let got: Vec<i64> = (0..6).map(|i| ss.read::<i64, _>(i).unwrap()).collect();
        assert_eq!(got, [2, 1, 1, 0, 1000, 500]);
        // Levels: b1/b2 came together and b2 pays more. b3 is an older version
        // (same fee, another day), b4 one sent a minute apart with the same fee.
        db.execute("UPDATE tbl_tx SET date_creation = '2026-12-28 10:00:00' WHERE will_key = 'k'; \
                    INSERT INTO tbl_tx(txid, tx, locktime, network, our_fees, status, will_key, date_creation) VALUES \
                    ('b3', '02', 900144, 'bitcoin', '500', 0, 'k', '2026-10-01 10:00:00'), \
                    ('b4', '02', 899856, 'bitcoin', '500', 0, 'k', '2026-12-28 10:01:00'); \
                    INSERT INTO tbl_out(txid, vout, amount) VALUES ('b1', 0, 9000), ('b1', 1, 900), \
                    ('b2', 0, 8000), ('b2', 1, 900), ('b3', 0, 9900), ('b4', 0, 9900)")
            .unwrap();
        let level = |txid: &str| {
            let sql = format!(
                "SELECT 1 + {}, 1 + {} + {} FROM tbl_tx WHERE txid = '{txid}'",
                other_levels_sql(false),
                other_levels_sql(false),
                other_levels_sql(true)
            );
            let mut st = db.prepare(sql).unwrap();
            assert_eq!(st.next().unwrap(), State::Row);
            (st.read::<i64, _>(0).unwrap(), st.read::<i64, _>(1).unwrap())
        };
        assert_eq!(level("b1"), (1, 2));
        assert_eq!(level("b3"), (1, 1));
        assert_eq!(level("aa"), (1, 1));
        // A table the backup does not have is an error, not an empty merge.
        assert!(merge_sql(&db, "tbl_nope").is_err());
    }
}
