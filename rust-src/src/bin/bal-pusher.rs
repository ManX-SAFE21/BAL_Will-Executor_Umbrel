extern crate bitcoincore_rpc;
extern crate zmq;
use bitcoin::Network;

use bitcoincore_rpc::{Auth, Client, Error, RpcApi, bitcoin};
use bitcoincore_rpc_json::GetBlockchainInfoResult;

use ed25519_dalek::{Signer as _, SigningKey, pkcs8::DecodePrivateKey};
use log::{debug, error, info, trace, warn};
use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use sqlite::{Connection, Value};
use std::collections::HashMap;
use std::env;
use std::error::Error as StdError;
use std::str;
use std::{thread, time::Duration};
use zmq::{Context, Socket};

use bal_server::db::open_db;
use bal_server::validation::is_valid_welist_url;
use base64::{Engine as _, engine::general_purpose};
use reqwest::Client as rClient;
use std::net::SocketAddr;
use url::Url;

// BIP-65: locktime values below this are block heights, at or above are UNIX
// timestamps. (Ported from upstream fix f106bee — was erroneously 5_000_000.)
const LOCKTIME_THRESHOLD: i64 = 500_000_000;

// ===== UMBREL retry instead of giving up =====
// Upstream marks a transaction as failed (status 2) after the FIRST rejected
// broadcast and never tries again. A will that was rejected only because the
// network was busy at that moment ("mempool min fee not met"), or because the
// node was briefly unreachable, was then lost for this executor even if the
// network emptied an hour later. The rule below never reads the error text of
// a rejection (it changes between Bitcoin Core versions): it asks the node
// whether the coins of the transaction are still unspent in the chain. While
// they are, the transaction can still be confirmed one day, so it stays
// waiting (status 0) and is sent again at every new block.

/// What the node says about the inputs of a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputsState {
    /// Every input is an unspent output in the chain (mempool ignored).
    AllUnspent,
    /// At least one input is spent in a block, or never existed.
    SomeSpent,
    /// The node could not be asked (RPC error, unparsable transaction).
    Unknown,
}

/// What to do with a transaction after a broadcast attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushOutcome {
    /// The node has it (accepted now, or already in its mempool or chain).
    Sent,
    /// Keep it waiting (status 0) and send it again at the next block.
    Retry,
    /// It can never be confirmed: another copy or an invalidation spent its
    /// coins. Status 2, as upstream ("done elsewhere").
    Final,
    /// The transaction itself is invalid by consensus (bad signature, outputs
    /// larger than inputs, ...): no fee level, no waiting and no other node
    /// will ever accept it. Status 2 with push_err "rejected: ...", shown as
    /// REJECTED on the dashboard, never sent again.
    Invalid,
}

/// Rejection reasons that are CONSENSUS failures of the transaction itself.
/// Only these stop the retries: every policy reason (fee too low, mempool
/// full, non-standard, conflicts) can change with time, node version or
/// network conditions, so those are retried with the backoff below.
/// Script failures: "mandatory-script-verify-flag-failed" (Core <= 29) and
/// "block-script-verify-flag-failed" (Core >= 30); the "non-mandatory-" and
/// "mempool-" variants are policy and are NOT listed.
const CONSENSUS_INVALID: &[&str] = &[
    "block-script-verify-flag-failed",
    "bad-txns-in-belowout",
    "bad-txns-vin-empty",
    "bad-txns-vout-empty",
    "bad-txns-vout-negative",
    "bad-txns-vout-toolarge",
    "bad-txns-txouttotal-toolarge",
    "bad-txns-inputs-duplicate",
    "bad-txns-oversize",
    "bad-txns-inputvalues-outofrange",
    "bad-txns-fee-outofrange",
    "tx decode failed",
];

fn is_consensus_invalid(lower_err: &str) -> bool {
    if lower_err.contains("mandatory-script-verify-flag-failed")
        && !lower_err.contains("non-mandatory-script-verify-flag")
    {
        return true;
    }
    CONSENSUS_INVALID.iter().any(|m| lower_err.contains(m))
}

// ---- Backoff ----
// A transaction rejected for a reason that may go away (fee too low for the
// current mempool, node down, conflict) is retried at every block during the
// first day, every hour during the first week, then once a day, for as long
// as its coins stay unspent. Never given up: fees can drop years later.
// `retry_since` (unix seconds) is the start of the current streak of
// rejections, `retry_next` the earliest time of the next attempt; both are
// cleared when the node accepts the transaction.
const RETRY_EVERY_BLOCK_FOR: i64 = 86_400; // 1 day
const RETRY_HOURLY_FOR: i64 = 7 * 86_400; // up to 1 week
const RETRY_HOURLY: i64 = 3_600;
const RETRY_DAILY: i64 = 86_400;

/// Seconds to wait before the next attempt, given how long the transaction
/// has been rejected so far. Reference for the SQL in `retry_update_sql`
/// (the test `backoff_sql_matches_retry_delay` checks they agree).
#[cfg_attr(not(test), allow(dead_code))]
fn retry_delay(rejected_for: i64) -> i64 {
    if rejected_for < RETRY_EVERY_BLOCK_FOR {
        0
    } else if rejected_for < RETRY_HOURLY_FOR {
        RETRY_HOURLY
    } else {
        RETRY_DAILY
    }
}

/// SQL that records one more rejection: starts the streak if needed and
/// schedules the next attempt with `retry_delay`. Bind: ?1 = push_err,
/// ?2 = txid. `now` is an integer produced here, not user input.
fn retry_update_sql(now: i64, extra_set: &str) -> String {
    format!(
        "UPDATE tbl_tx SET {extra}push_err = ?1, date_update = CURRENT_TIMESTAMP, \
         retry_since = COALESCE(retry_since, {now}), \
         retry_next = {now} + CASE \
           WHEN {now} - COALESCE(retry_since, {now}) < {d1} THEN 0 \
           WHEN {now} - COALESCE(retry_since, {now}) < {d7} THEN {h} \
           ELSE {d} END \
         WHERE txid = ?2",
        extra = extra_set,
        now = now,
        d1 = RETRY_EVERY_BLOCK_FOR,
        d7 = RETRY_HOURLY_FOR,
        h = RETRY_HOURLY,
        d = RETRY_DAILY,
    )
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// sendrawtransaction with maxfeerate = 0: the fee was chosen by whoever made
/// the will, and the node's default safety cap (0.10 BTC/kvB) would otherwise
/// reject a will that pays a very high fee, forever.
fn send_tx(rpc: &Client, tx_hex: &str) -> Result<serde_json::Value, Error> {
    rpc.call::<serde_json::Value>("sendrawtransaction", &[json!(tx_hex), json!(0)])
}

/// Add the retry columns if this database does not have them yet (the
/// pusher may start before bal-server has migrated the schema).
fn ensure_retry_columns(db: &Connection) {
    let _ = db.execute("ALTER TABLE tbl_tx ADD COLUMN retry_since INTEGER");
    let _ = db.execute("ALTER TABLE tbl_tx ADD COLUMN retry_next INTEGER");
}

/// Decide the outcome of a REJECTED broadcast.
///
/// `err_text` is only used to recognise "the node already has this very
/// transaction", which is a success; every other case is decided by the
/// coins: unspent -> retry, spent -> final. When the coins cannot be checked
/// the transaction is retried: giving up on a will is the one thing an
/// executor must not do by mistake.
fn decide_push_outcome(err_text: &str, inputs: InputsState) -> PushOutcome {
    let lower = err_text.to_ascii_lowercase();
    if lower.contains("txn-already-in-mempool")
        || lower.contains("txn-already-known")
        || lower.contains("transaction already in block chain")
        || lower.contains("transaction outputs already in utxo set")
    {
        return PushOutcome::Sent;
    }
    // Spent coins first: "done elsewhere" is the more accurate story even if
    // the text also matches an invalidity.
    if inputs != InputsState::SomeSpent && is_consensus_invalid(&lower) {
        return PushOutcome::Invalid;
    }
    match inputs {
        InputsState::SomeSpent => PushOutcome::Final,
        InputsState::AllUnspent | InputsState::Unknown => PushOutcome::Retry,
    }
}

/// Ask the node whether every input of the raw transaction `tx_hex` is still
/// an unspent output in the chain (the mempool is ignored on purpose: a
/// conflicting copy still waiting in the mempool may be dropped later).
fn inputs_state(rpc: &Client, tx_hex: &str) -> InputsState {
    let tx: bitcoin::Transaction = match bitcoin::consensus::encode::deserialize_hex(tx_hex) {
        Ok(t) => t,
        Err(_) => return InputsState::Unknown,
    };
    for input in &tx.input {
        let prev = input.previous_output;
        match rpc.get_tx_out(&prev.txid, prev.vout, Some(false)) {
            Ok(Some(_)) => {}
            Ok(None) => return InputsState::SomeSpent,
            Err(_) => return InputsState::Unknown,
        }
    }
    InputsState::AllUnspent
}

/// Run one UPDATE with string parameters; errors are logged, never fatal.
fn update_tx(db: &Connection, sql: &str, params: &[&str]) {
    match db.prepare(sql) {
        Ok(mut stmt) => {
            for (i, value) in params.iter().enumerate() {
                if let Err(e) = stmt.bind((i + 1, Value::String(value.to_string()))) {
                    error!("Failed to bind parameter {} of {}: {}", i + 1, sql, e);
                    return;
                }
            }
            let _ = stmt.next();
        }
        Err(e) => error!("Failed to prepare {}: {}", sql, e),
    }
}
// ===== end UMBREL retry =====
const VERSION: &str = env!("CARGO_PKG_VERSION");
#[derive(Debug, Clone, Serialize, Deserialize)]
struct MyConfig {
    db_file: String,
    bitcoin_dir: String,
    regtest: NetworkParams,
    testnet: NetworkParams,
    testnet4: NetworkParams,
    signet: NetworkParams,
    mainnet: NetworkParams,
    send_stats: bool,
    url: String,
    ssl_key_path: String,
}

impl Default for MyConfig {
    fn default() -> Self {
        MyConfig {
            db_file: env::var("BAL_PUSHER_DB_FILE").unwrap_or("bal.db".to_string()),
            bitcoin_dir: env::var("BAL_PUSHER_BITCOIN_DIR").unwrap_or("".to_string()),
            regtest: get_network_params_default(Network::Regtest),
            testnet: get_network_params_default(Network::Testnet),
            testnet4: get_network_params_default(Network::Testnet4),
            signet: get_network_params_default(Network::Signet),
            mainnet: get_network_params_default(Network::Bitcoin),
            send_stats: env::var("BAL_PUSHER_SEND_STATS")
                .unwrap_or("false".to_string())
                .parse::<bool>()
                .unwrap_or(false),
            url: env::var("BAL_SERVER_URL").unwrap_or("http://localhost/".to_string()),
            ssl_key_path: env::var("SSL_KEY_PATH").unwrap_or("privkey.pem".to_string()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NetworkParams {
    host: String,
    port: u16,
    dir_path: String,
    db_field: String,
    cookie_file: String,
    rpc_user: String,
    rpc_pass: String,
    zmq_listener: String,
}
fn get_network_params(cfg: &MyConfig, network: Network) -> &NetworkParams {
    match network {
        Network::Testnet => &cfg.testnet,
        Network::Testnet4 => &cfg.testnet4,
        Network::Signet => &cfg.signet,
        Network::Regtest => &cfg.regtest,
        _ => &cfg.mainnet,
    }
}
fn get_network_params_default(network: Network) -> NetworkParams {
    match network {
        Network::Testnet => NetworkParams {
            host: "http://127.0.0.1".to_string(),
            port: 18332,
            dir_path: "testnet3/".to_string(),
            db_field: "testnet".to_string(),
            cookie_file: "".to_string(),
            rpc_user: "".to_string(),
            rpc_pass: "".to_string(),
            zmq_listener: "tcp://127.0.0.1:23332".to_string(),
        },
        Network::Testnet4 => NetworkParams {
            host: "http://127.0.0.1".to_string(),
            port: 48332,
            dir_path: "testnet4/".to_string(),
            db_field: "testnet4".to_string(),
            cookie_file: "".to_string(),
            rpc_user: "".to_string(),
            rpc_pass: "".to_string(),
            zmq_listener: "tcp://127.0.0.1:24332".to_string(),
        },
        Network::Signet => NetworkParams {
            host: "http://127.0.0.1".to_string(),
            port: 18332,
            dir_path: "signet/".to_string(),
            db_field: "signet".to_string(),
            cookie_file: "".to_string(),
            rpc_user: "".to_string(),
            rpc_pass: "".to_string(),
            zmq_listener: "tcp://127.0.0.1:22332".to_string(),
        },
        Network::Regtest => NetworkParams {
            host: "http://127.0.0.1".to_string(),
            port: 18443,
            dir_path: "regtest/".to_string(),
            db_field: "regtest".to_string(),
            cookie_file: "".to_string(),
            rpc_user: "".to_string(),
            rpc_pass: "".to_string(),
            zmq_listener: "tcp://127.0.0.1:21332".to_string(),
        },
        _ => NetworkParams {
            host: "http://127.0.0.1".to_string(),
            port: 8332,
            dir_path: "".to_string(),
            db_field: "bitcoin".to_string(),
            cookie_file: "".to_string(),
            rpc_user: "".to_string(),
            rpc_pass: "".to_string(),
            zmq_listener: "tcp://127.0.0.1:28332".to_string(),
        },
    }
}

fn get_cookie_filename(network: &NetworkParams) -> Result<String, Box<dyn StdError>> {
    if !network.cookie_file.is_empty() {
        Ok(network.cookie_file.clone())
    } else {
        match env::var_os("HOME") {
            Some(home) => match home.to_str() {
                Some(home_str) => {
                    let cookie_file_path =
                        format!("{}/.bitcoin/{}.cookie", home_str, network.dir_path);

                    Ok(cookie_file_path)
                }
                None => Err("wrong HOME value".into()),
            },
            None => Err("Please Set HOME environment variable".into()),
        }
    }
}
fn get_client_from_username(
    url: &str,
    network: &NetworkParams,
) -> Result<(Client, GetBlockchainInfoResult), Box<dyn StdError>> {
    if !network.rpc_user.is_empty() {
        match Client::new(
            url,
            Auth::UserPass(network.rpc_user.to_string(), network.rpc_pass.to_string()),
        ) {
            Ok(client) => match client.get_blockchain_info() {
                Ok(bcinfo) => Ok((client, bcinfo)),
                Err(err) => Err(err.into()),
            },
            Err(err) => Err(err.into()),
        }
    } else {
        Err("Failed".into())
    }
}
fn get_client_from_cookie(
    url: &str,
    network: &NetworkParams,
) -> Result<(Client, GetBlockchainInfoResult), Box<dyn StdError>> {
    match get_cookie_filename(network) {
        Ok(cookie) => match Client::new(url, Auth::CookieFile(cookie.into())) {
            Ok(client) => match client.get_blockchain_info() {
                Ok(bcinfo) => Ok((client, bcinfo)),
                Err(err) => Err(err.into()),
            },
            Err(err) => Err(err.into()),
        },
        Err(err) => Err(err),
    }
}
fn get_client(
    network: &NetworkParams,
) -> Result<(Client, GetBlockchainInfoResult), Box<dyn StdError>> {
    let url = format!("{}:{}/", network.host, network.port);
    debug!("trying to connect to bitcoin daemon:{url}");
    match get_client_from_username(&url, network) {
        Ok(client) => Ok(client),
        Err(_) => match get_client_from_cookie(&url, network) {
            Ok(client) => Ok(client),
            Err(err) => Err(err),
        },
    }
}
async fn main_result(cfg: &MyConfig, network_params: &NetworkParams) -> Result<(), Error> {
    match get_client(network_params) {
        Ok((rpc, bcinfo)) => {
            info!("connected");
            info!("median time: {}", bcinfo.median_time);
            //info!("height time: {}",bcinfo.median_time);
            info!("blocks: {}", bcinfo.blocks);
            debug!("best block hash: {}", bcinfo.best_block_hash);

            // UMBREL: publish the current chain tip for the dashboard heartbeat.
            // Written next to the DB (shared /data volume); umbrel_api serves it at
            // /api/blockheight and the UI shows a big, auto-advancing block number —
            // live proof the executor is watching new blocks. Runs at startup and
            // on every block (main_result is called for both).
            {
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let dir = std::path::Path::new(&cfg.db_file)
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| std::path::PathBuf::from("."));
                let json = format!(
                    "{{\"height\":{},\"network\":\"{}\",\"updated_at\":{}}}",
                    bcinfo.blocks, network_params.db_field, ts
                );
                // One file per network: with several pushers on one data volume a
                // shared file would show whichever chain found a block last.
                let file = if network_params.db_field == "bitcoin" {
                    "block-status.json".to_string()
                } else {
                    format!("block-status-{}.json", network_params.db_field)
                };
                let _ = std::fs::write(dir.join(file), json);
            }

            let average_time = bcinfo.median_time;
            let db = match open_db(&cfg.db_file) {
                Ok(c) => c,
                Err(e) => {
                    error!("Fatal: {}", e);
                    std::process::exit(1);
                }
            };
            info!("db open {}", &cfg.db_file);
            ensure_retry_columns(&db);
            let now = unix_now();

            // UMBREL: guard `AND tx IS NOT NULL AND tx != ''`. A row with no raw
            // tx can never be broadcast, and upstream reads `tx` with the panicking
            // `row.read::<&str>` — a NULL/empty value (e.g. a leftover placeholder
            // row with locktime=0, which is always "mature") crash-loops the pusher.
            let sqlquery = "SELECT  * FROM tbl_tx WHERE network = :network AND status = :status AND tx IS NOT NULL AND tx != '' AND (retry_next IS NULL OR retry_next <= :now) AND ( locktime < :bestblock_height  OR locktime > :locktime_threshold AND locktime < :bestblock_time);";
            let query_tx = match db.prepare(sqlquery) {
                Ok(q) => q.into_iter(),
                Err(e) => {
                    warn!("tbl_tx not ready yet (tables may not exist): {}", e);
                    return Ok(());
                }
            };
            trace!("query_tx: {}", sqlquery);
            trace!(":locktime_threshold: {}", LOCKTIME_THRESHOLD);
            trace!(":bestblock_time: {}", average_time);
            trace!(":bestblock_height: {}", bcinfo.blocks);
            trace!(":network: {}", network_params.db_field.clone());
            trace!(":status: {}", 0);
            //let query_tx = db.prepare("SELECT * FROM tbl_tx where status = :status").unwrap().into_iter();
            let mut pushed_txs: Vec<String> = Vec::new();
            let mut invalid_txs: std::collections::HashMap<String, String> = HashMap::new();
            // UMBREL retry: rejected now, still possible later (see decide_push_outcome).
            let mut retry_txs: std::collections::HashMap<String, String> = HashMap::new();
            for row_result in match query_tx.bind::<&[(_, Value)]>(
                &[
                    (":locktime_threshold", LOCKTIME_THRESHOLD.into()),
                    (":bestblock_time", (average_time as i64).into()),
                    (":bestblock_height", (bcinfo.blocks as i64).into()),
                    (":network", network_params.db_field.clone().into()),
                    (":status", 0.into()),
                    (":now", now.into()),
                ][..],
            ) {
                Ok(bound) => bound,
                Err(e) => {
                    error!("Failed to bind query parameters: {}", e);
                    return Ok(());
                }
            } {
                let row = match row_result {
                    Ok(r) => r,
                    Err(e) => {
                        warn!("Failed to read row: {}", e);
                        continue;
                    }
                };
                let tx = row.read::<&str, _>("tx");
                let txid = row.read::<&str, _>("txid");
                let locktime = row.read::<i64, _>("locktime");
                info!("to be pushed: {}: {}", txid, locktime);
                match send_tx(&rpc, tx) {
                    Ok(o) => {
                        info!("tx: {} pusshata PUSHED\n{}", txid, o);
                        pushed_txs.push(txid.to_string());
                    }
                    Err(err) => {
                        let err_text = err.to_string();
                        let state = inputs_state(&rpc, tx);
                        match decide_push_outcome(&err_text, state) {
                            PushOutcome::Sent => {
                                info!("tx {} already known to the node: {}", txid, err_text);
                                pushed_txs.push(txid.to_string());
                            }
                            PushOutcome::Retry => {
                                warn!(
                                    "tx {} rejected ({}), inputs {:?}: will retry (backoff)",
                                    txid, err_text, state
                                );
                                retry_txs.insert(txid.to_string(), err_text);
                            }
                            PushOutcome::Invalid => {
                                warn!(
                                    "tx {} is invalid and can never be confirmed: {} — not sent again",
                                    txid, err_text
                                );
                                invalid_txs.insert(
                                    txid.to_string(),
                                    format!("rejected: invalid transaction, it can never be confirmed ({})", err_text),
                                );
                            }
                            PushOutcome::Final => {
                                warn!("Error: {}\n{}", err_text, txid);
                                invalid_txs.insert(txid.to_string(), err_text);
                            }
                        }
                    }
                };
            }

            for txid in &pushed_txs {
                // retry_since is kept until the tx confirms: if it keeps
                // falling out of the mempool, the backoff keeps growing.
                let sql = "UPDATE tbl_tx SET status = 1, push_err = NULL, retry_next = NULL WHERE txid = ?";
                match db.prepare(sql) {
                    Ok(mut stmt) => {
                        if let Err(e) = stmt.bind((1, Value::String(txid.clone()))) {
                            error!("Failed to bind txid for status update: {}", e);
                            continue;
                        }
                        let _ = stmt.next();
                    }
                    Err(e) => {
                        error!("Failed to prepare status update: {}", e);
                    }
                }
            }
            for (txid, txerr) in &retry_txs {
                // Status stays 0 (waiting); retry_next says when it is selected
                // again. push_err keeps the last reason for the dashboard.
                let sql = retry_update_sql(now, "") + " AND status = 0";
                update_tx(&db, &sql, &[txerr, txid]);
            }
            for (txid, txerr) in &invalid_txs {
                let sql = "UPDATE tbl_tx SET status = 2, push_err = ?, retry_next = NULL WHERE txid = ?";
                match db.prepare(sql) {
                    Ok(mut stmt) => {
                        if let Err(e) = stmt.bind((1, Value::String(txerr.clone()))) {
                            error!("Failed to bind txerr for error update: {}", e);
                            continue;
                        }
                        if let Err(e) = stmt.bind((2, Value::String(txid.clone()))) {
                            error!("Failed to bind txid for error update: {}", e);
                            continue;
                        }
                        let _ = stmt.next();
                    }
                    Err(e) => {
                        error!("Failed to prepare error update: {}", e);
                    }
                }
            }
            // ===== UMBREL confirmation tracking =====
            // Track blockchain confirmations for already-broadcast (status=1)
            // transactions, and detect when our tx was evicted from the mempool
            // (another will executor won the race → "done elsewhere"). The
            // `confirmations` column feeds the dashboard state model
            // (WAITING / IN MEMPOOL / CONFIRMED / DONE ELSEWHERE).
            // Requires txindex=1 on Bitcoin Core. Fully parameterized (no SQLi).
            // UMBREL retry: the raw tx too, to check its inputs after an eviction.
            let mut conf_txids: Vec<(String, String)> = Vec::new();
            if let Ok(mut check_stmt) =
                db.prepare("SELECT txid, tx FROM tbl_tx WHERE status = 1 AND network = ?")
            {
                let _ = check_stmt.bind((1, Value::String(network_params.db_field.clone())));
                while let Ok(sqlite::State::Row) = check_stmt.next() {
                    if let Ok(t) = check_stmt.read::<String, _>("txid") {
                        let raw = check_stmt.read::<String, _>("tx").unwrap_or_default();
                        conf_txids.push((t, raw));
                    }
                }
            }
            for (txid_str, raw_tx) in &conf_txids {
                let txid = match txid_str.parse::<bitcoin::Txid>() {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                match rpc.get_raw_transaction_info(&txid, None) {
                    Ok(rawinfo) => {
                        let confs = rawinfo.confirmations.unwrap_or(0) as i64;
                        if let Ok(mut s) =
                            db.prepare("UPDATE tbl_tx SET confirmations = ?1, retry_since = CASE WHEN ?1 > 0 THEN NULL ELSE retry_since END WHERE txid = ?2")
                        {
                            let _ = s.bind((1, Value::Integer(confs)));
                            let _ = s.bind((2, Value::String(txid_str.clone())));
                            let _ = s.next();
                        }
                    }
                    Err(_) => {
                        // Not found via getrawtransaction: if it is also gone from
                        // the mempool, our tx was evicted — mark it done-elsewhere.
                        if rpc.get_mempool_entry(&txid).is_err() {
                            // UMBREL retry: gone from the mempool. If its coins
                            // are still unspent it was dropped (e.g. low fee),
                            // not beaten: back to waiting, sent again at the
                            // next block. Only spent coins mean done elsewhere.
                            match inputs_state(&rpc, raw_tx) {
                                InputsState::AllUnspent => {
                                    warn!(
                                        "tx {} dropped from the mempool, inputs unspent: sending it again",
                                        txid_str
                                    );
                                    // Same backoff as a rejection: a tx that
                                    // keeps falling out of the mempool is not
                                    // re-sent at every block forever.
                                    let sql = retry_update_sql(now, "status = 0, confirmations = 0, ");
                                    update_tx(
                                        &db,
                                        &sql,
                                        &["dropped from the mempool, coins still unspent: sending it again", txid_str],
                                    );
                                }
                                InputsState::SomeSpent => {
                                    warn!(
                                        "tx {} not in mempool or chain — likely completed by another executor",
                                        txid_str
                                    );
                                    update_tx(
                                        &db,
                                        "UPDATE tbl_tx SET status = 2, confirmations = -1, push_err = 'double-spent: tx evicted from mempool' WHERE txid = ?",
                                        &[txid_str],
                                    );
                                }
                                // Node not answering: decide at the next block.
                                InputsState::Unknown => {}
                            }
                        }
                    }
                }
            }
            // ===== end UMBREL confirmation tracking =====

            if let Err(e) = send_stats_report(cfg, bcinfo).await {
                error!("send_stats_report failed: {}", e);
            }
            if let Err(e) = calculate_stats(&db, network_params.db_field.clone()).await {
                warn!("calculate_stats failed: {e}");
            }
        }
        Err(erx) => {
            error!("impossible to get client: {}, retrying on next block", erx);
            thread::sleep(Duration::from_secs(5));
            return Ok(());
        }
    }
    Ok(())
}
async fn calculate_stats(db: &Connection, chain: String) -> Result<(), reqwest::Error> {
    // Validate chain to prevent SQL injection via environment variable tampering
    if !chain
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
        || chain.is_empty()
    {
        error!("Invalid chain name: {chain}");
        return Ok(());
    }
    //let sql = "drop table if exists tbl_stats;";
    let sql = format!("DELETE FROM tbl_stats WHERE chain = '{chain}';");
    if let Err(err) = db.execute(&sql) {
        error!("error deleting from tbl_stats where chain:{chain} error: {err}");
    }
    let sql = format!(
        "INSERT INTO tbl_stats (
  report_date, chain, totals, waiting, sent, failed,
  waiting_profit, sent_profit, missed_profit, unique_inputs
)
VALUES (
  CURRENT_TIMESTAMP,
  '{chain}',
  (SELECT COUNT(*) FROM tbl_tx WHERE network = '{chain}'),
  (SELECT COUNT(*) FROM tbl_tx WHERE status = 0 AND network = '{chain}'),
  (SELECT COUNT(*) FROM tbl_tx WHERE status = 1 AND network = '{chain}'),
  (SELECT COUNT(*) FROM tbl_tx WHERE status = 2 AND network = '{chain}'),
  (SELECT IFNULL(SUM(our_fees),0) FROM tbl_tx WHERE status = 0 AND network = '{chain}'),
  (SELECT IFNULL(SUM(our_fees),0) FROM tbl_tx WHERE status = 1 AND network = '{chain}'),
  (SELECT IFNULL(SUM(our_fees),0) FROM tbl_tx WHERE status = 2 AND network = '{chain}'),
  (SELECT COUNT(DISTINCT tbl_inp.in_txid)
     FROM tbl_inp
     JOIN tbl_tx ON tbl_inp.txid = tbl_tx.txid
     WHERE tbl_tx.status = 0 AND tbl_tx.network = '{chain}')
)
ON CONFLICT(chain) DO UPDATE SET
  report_date = excluded.report_date,
  totals = excluded.totals,
  waiting = excluded.waiting,
  sent = excluded.sent,
  failed = excluded.failed,
  waiting_profit = excluded.waiting_profit,
  sent_profit = excluded.sent_profit,
  missed_profit = excluded.missed_profit,
  unique_inputs = excluded.unique_inputs;
  "
    );

    if let Err(err) = db.execute(&sql) {
        error!("error inserting creating stats table {err}");
    } else {
        info!("tbl_stats creation success");
    }
    Ok(())
}
/// Parse the `(host, port)` pair from a base URL like `https://host[:port]`.
///
/// Falls back to the scheme's well-known default port (443 for `https`,
/// 80 for plain `http`), or to 443 when the scheme is unknown.
fn parse_host_port(base_url: &str) -> Option<(String, u16)> {
    let url = Url::parse(base_url).ok()?;
    let host = url
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = url.port_or_known_default().unwrap_or(443);
    Some((host, port))
}

/// Resolve `host:port` and return the first IPv6 (AAAA) address, if any.
///
/// Returns `None` when the host has no IPv6 address.
async fn resolve_first_ipv6(host: &str, port: u16) -> Option<SocketAddr> {
    use std::net::ToSocketAddrs;
    let host = host.to_string();
    tokio::task::spawn_blocking(move || {
        format!("{}:{}", host, port)
            .to_socket_addrs()
            .ok()
            .and_then(|mut addrs| addrs.find(|a| a.is_ipv6()))
    })
    .await
    .ok()
    .flatten()
}

/// Build the HTTP client used for welist reports.
///
/// When `BAL_PUSHER_PREFER_IPV6` is truthy, the welist host is resolved and
/// the client is pinned to its first IPv6 address (the original hostname is
/// still used for the `Host` header and TLS SNI). This works around networks
/// where the IPv4 route to the welist host is broken while IPv6 works: the
/// default connector may otherwise pick the broken family and the request
/// stalls. When the variable is unset (the default), behavior is unchanged.
async fn welist_http_client(welist_url: &str) -> rClient {
    let prefer_ipv6 = env::var("BAL_PUSHER_PREFER_IPV6")
        .unwrap_or("false".to_string())
        .parse::<bool>()
        .unwrap_or(false);
    if !prefer_ipv6 {
        return new_welist_client();
    }
    let (host, port) = match parse_host_port(welist_url) {
        Some(hp) => hp,
        None => {
            warn!("BAL_PUSHER_PREFER_IPV6: cannot parse '{welist_url}', using default resolver");
            return new_welist_client();
        }
    };
    match resolve_first_ipv6(&host, port).await {
        Some(addr) => {
            debug!("BAL_PUSHER_PREFER_IPV6: pinning {host} to {addr}");
            rClient::builder()
                .timeout(Duration::from_secs(10))
                .resolve(&host, addr)
                .build()
                .unwrap_or_else(|_| new_welist_client())
        }
        None => {
            debug!("BAL_PUSHER_PREFER_IPV6: no IPv6 address for {host}, using default resolver");
            new_welist_client()
        }
    }
}

fn new_welist_client() -> rClient {
    rClient::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_else(|_| rClient::new())
}

async fn send_stats_report(
    cfg: &MyConfig,
    bcinfo: GetBlockchainInfoResult,
) -> Result<(), reqwest::Error> {
    if cfg.send_stats {
        debug!("sending report to welist");
        let welist_url = env::var("WELIST_SERVER_URL")
            .unwrap_or("https://welist.bitcoin-after.life".to_string());
        let skip_validation = env::var("WELIST_SKIP_URL_VALIDATION")
            .unwrap_or("false".to_string())
            .parse::<bool>()
            .unwrap_or(false);
        if !skip_validation && !is_valid_welist_url(&welist_url) {
            warn!(
                "Invalid or unsafe WELIST_SERVER_URL: {}. Skipping stats report.",
                welist_url
            );
            return Ok(());
        }
        let client = welist_http_client(&welist_url).await;
        let url = format!("{}/ping", welist_url);
        debug!("welist url: {}", url);
        let chain = bcinfo.chain.to_string().to_lowercase();
        let message = format!(
            "{0}{1}{2}{3}{4}",
            cfg.url, chain, bcinfo.blocks, bcinfo.median_time, bcinfo.best_block_hash
        );
        trace!("message to be sent: {}", message);
        let sign = sign_message(cfg.ssl_key_path.as_str(), message.as_str());
        let response = client
            .post(url)
            .header("User-Agent", format!("bal-pusher/{}", VERSION))
            .json(&json!(
            {
                "url":              cfg.url,
                "chain":            chain,
                "height":           bcinfo.blocks,
                "median_time":      bcinfo.median_time,
                "last_block_hash":  bcinfo.best_block_hash,
                "signature":        sign,
            }))
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await?;
        info!(
            "Report to welist({}) status={} body={}",
            welist_url, status, body
        );
    } else {
        debug!("Not sending stats");
    }
    Ok(())
}
fn sign_message(private_key_path: &str, message: &str) -> String {
    let signing_key =
        SigningKey::read_pkcs8_pem_file(private_key_path).expect("failed to parse private key PEM");
    let signature = signing_key.sign(message.as_bytes());

    general_purpose::STANDARD.encode(signature.to_bytes())
}

fn parse_env(cfg: &mut MyConfig) {
    cfg.regtest = parse_env_netconfig(cfg, "regtest");
    cfg.signet = parse_env_netconfig(cfg, "signet");
    cfg.testnet = parse_env_netconfig(cfg, "testnet");
    cfg.testnet4 = parse_env_netconfig(cfg, "testnet4");
    drop(parse_env_netconfig(cfg, "bitcoin"));
}
fn parse_env_netconfig(cfg_lock: &mut MyConfig, chain: &str) -> NetworkParams {
    //fn parse_env_netconfig(cfg_lock: &MutexGuard<MyConfig>, chain: &str) ->  &NetworkParams{
    let cfg = match chain {
        "regtest" => &mut cfg_lock.regtest,
        "signet" => &mut cfg_lock.signet,
        "testnet" => &mut cfg_lock.testnet,
        "testnet4" => &mut cfg_lock.testnet4,
        &_ => &mut cfg_lock.mainnet,
    };
    if let Ok(value) = env::var(format!("BAL_PUSHER_{}_HOST", chain.to_uppercase())) {
        cfg.host = value;
    }
    if let Ok(value) = env::var(format!("BAL_PUSHER_{}_PORT", chain.to_uppercase()))
        && let Ok(port_num) = value.parse::<u64>()
    {
        if let Ok(port) = u16::try_from(port_num) {
            cfg.port = port;
        } else {
            error!(
                "Port value {} exceeds u16 range for chain {}",
                port_num, chain
            );
        }
    }
    if let Ok(value) = env::var(format!("BAL_PUSHER_{}_DIR_PATH", chain.to_uppercase())) {
        cfg.dir_path = value;
    }
    if let Ok(value) = env::var(format!("BAL_PUSHER_{}_DB_FIELD", chain.to_uppercase())) {
        cfg.db_field = value;
    }
    if let Ok(value) = env::var(format!("BAL_PUSHER_{}_COOKIE_FILE", chain.to_uppercase())) {
        cfg.cookie_file = value;
    }
    if let Ok(value) = env::var(format!("BAL_PUSHER_{}_RPC_USER", chain.to_uppercase())) {
        cfg.rpc_user = value;
    }
    if let Ok(value) = env::var(format!("BAL_PUSHER_{}_RPC_PASSWORD", chain.to_uppercase())) {
        cfg.rpc_pass = value;
    }
    if let Ok(value) = env::var(format!("BAL_PUSHER_{}_ZMQ_HASHBLOCK", chain.to_uppercase())) {
        cfg.zmq_listener = value;
    }
    cfg.clone()
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    env_logger::init();
    let mut cfg = MyConfig::default();

    parse_env(&mut cfg);
    let mut args = std::env::args();
    let _exe_name = args.next().unwrap();
    let arg_network = match args.next() {
        Some(nargs) => nargs,
        None => "bitcoin".to_string(),
    };
    let network = match arg_network.as_str() {
        "testnet" => Network::Testnet,
        "testnet4" => Network::Testnet4,
        "signet" => Network::Signet,
        "regtest" => Network::Regtest,
        _ => Network::Bitcoin,
    };

    info!("Network: {}", arg_network);
    let network_params = get_network_params(&cfg, network);

    let context = Context::new();
    let socket: Socket = context.socket(zmq::SUB).unwrap();

    let zmq_address = network_params.zmq_listener.clone();
    info!("zmq listening on: {}", zmq_address);
    loop {
        match socket.connect(&zmq_address) {
            Ok(_) => break,
            Err(e) => {
                error!("ZMQ connect failed: {}, retrying in 5s...", e);
                thread::sleep(Duration::from_secs(5));
            }
        }
    }

    match socket.set_subscribe(b"") {
        Ok(_) => {
            info!("ZMQ subscribed to all topics on {}", zmq_address);
        }
        Err(e) => {
            error!("ZMQ subscribe failed: {}, exiting", e);
            return Ok(());
        }
    }

    if let Err(e) = main_result(&cfg, network_params).await {
        error!("main_result failed on startup: {}", e);
    }
    info!("waiting new blocks..");
    socket.set_rcvtimeo(5000).unwrap(); // 5 seconds timeout
    let mut consecutive_timeouts: u32 = 0;
    loop {
        let message = match socket.recv_multipart(0) {
            Ok(m) => m,
            Err(e) => {
                consecutive_timeouts += 1;
                if consecutive_timeouts.is_multiple_of(720) {
                    error!(
                        "No ZMQ messages for {}s ({} consecutive timeouts), is bitcoind ZMQ active on {}?",
                        consecutive_timeouts * 5,
                        consecutive_timeouts,
                        zmq_address
                    );
                } else {
                    trace!("ZMQ recv timeout or error: {}, retrying...", e);
                }
                continue;
            }
        };
        if consecutive_timeouts > 0 {
            info!(
                "ZMQ connection restored after {} consecutive timeouts",
                consecutive_timeouts
            );
        }
        consecutive_timeouts = 0;
        let topic = message[0].clone();
        let body = message[1].clone();
        debug!(
            "ZMQ:GET TOPIC: {}",
            String::from_utf8(topic.clone()).expect("invalid topic")
        );
        trace!("ZMQ:GET BODY: {}", hex::encode(&body));
        if topic == b"hashblock" {
            info!("NEW BLOCK: {}", hex::encode(&body));
            if let Err(e) = main_result(&cfg, network_params).await {
                error!("main_result failed on new block: {}", e);
            }
        }
        thread::sleep(Duration::from_millis(100)); // Sleep for 100ms
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn low_fee_with_unspent_coins_is_retried() {
        let err = "JSON-RPC error: RPC error response: RpcError { code: -26, message: \"mempool min fee not met, 120 < 300\", data: None }";
        assert_eq!(decide_push_outcome(err, InputsState::AllUnspent), PushOutcome::Retry);
        let err = "JSON-RPC error: RPC error response: RpcError { code: -26, message: \"min relay fee not met, 100 < 110\", data: None }";
        assert_eq!(decide_push_outcome(err, InputsState::AllUnspent), PushOutcome::Retry);
    }

    #[test]
    fn node_unreachable_is_retried() {
        let err = "JSON-RPC error: transport error: Couldn't connect to host";
        assert_eq!(decide_push_outcome(err, InputsState::Unknown), PushOutcome::Retry);
    }

    #[test]
    fn conflict_still_in_mempool_is_retried() {
        // Another executor's copy waits in the mempool: it may be dropped.
        let err = "RpcError { code: -26, message: \"txn-mempool-conflict\", data: None }";
        assert_eq!(decide_push_outcome(err, InputsState::AllUnspent), PushOutcome::Retry);
    }

    #[test]
    fn spent_coins_are_final() {
        let err = "RpcError { code: -25, message: \"bad-txns-inputs-missingorspent\", data: None }";
        assert_eq!(decide_push_outcome(err, InputsState::SomeSpent), PushOutcome::Final);
        // Whatever the text: spent coins can never come back.
        let err = "RpcError { code: -26, message: \"mempool min fee not met\", data: None }";
        assert_eq!(decide_push_outcome(err, InputsState::SomeSpent), PushOutcome::Final);
    }

    #[test]
    fn already_known_is_sent() {
        for msg in [
            "RpcError { code: -27, message: \"txn-already-in-mempool\", data: None }",
            "RpcError { code: -27, message: \"Transaction already in block chain\", data: None }",
            "RpcError { code: -27, message: \"Transaction outputs already in utxo set\", data: None }",
            "RpcError { code: -26, message: \"txn-already-known\", data: None }",
        ] {
            assert_eq!(decide_push_outcome(msg, InputsState::SomeSpent), PushOutcome::Sent, "{msg}");
            assert_eq!(decide_push_outcome(msg, InputsState::AllUnspent), PushOutcome::Sent, "{msg}");
        }
    }

    #[test]
    fn consensus_invalid_is_rejected_for_good() {
        for msg in [
            "RpcError { code: -26, message: \"mandatory-script-verify-flag-failed (Signature must be zero for failed CHECK(MULTI)SIG operation)\", data: None }",
            "RpcError { code: -26, message: \"block-script-verify-flag-failed (Invalid Schnorr signature)\", data: None }",
            "RpcError { code: -26, message: \"bad-txns-in-belowout, value in (0.001) < value out (0.002)\", data: None }",
            "RpcError { code: -22, message: \"TX decode failed\", data: None }",
        ] {
            assert_eq!(decide_push_outcome(msg, InputsState::AllUnspent), PushOutcome::Invalid, "{msg}");
            assert_eq!(decide_push_outcome(msg, InputsState::Unknown), PushOutcome::Invalid, "{msg}");
            // Spent coins: done elsewhere wins.
            assert_eq!(decide_push_outcome(msg, InputsState::SomeSpent), PushOutcome::Final, "{msg}");
        }
    }

    #[test]
    fn policy_rejections_are_retried_not_rejected() {
        for msg in [
            "RpcError { code: -26, message: \"non-mandatory-script-verify-flag (Witness program hash mismatch)\", data: None }",
            "RpcError { code: -26, message: \"mempool-script-verify-flag-failed (...)\", data: None }",
            "RpcError { code: -26, message: \"min relay fee not met, 0 < 110\", data: None }",
            "RpcError { code: -26, message: \"dust\", data: None }",
            "RpcError { code: -26, message: \"non-final\", data: None }",
            "RpcError { code: -26, message: \"bad-txns-premature-spend-of-coinbase\", data: None }",
            "RpcError { code: -26, message: \"too-long-mempool-chain\", data: None }",
        ] {
            assert_eq!(decide_push_outcome(msg, InputsState::AllUnspent), PushOutcome::Retry, "{msg}");
        }
    }

    #[test]
    fn backoff_schedule() {
        assert_eq!(retry_delay(0), 0);
        assert_eq!(retry_delay(86_399), 0);
        assert_eq!(retry_delay(86_400), 3_600);
        assert_eq!(retry_delay(7 * 86_400 - 1), 3_600);
        assert_eq!(retry_delay(7 * 86_400), 86_400);
        assert_eq!(retry_delay(10 * 365 * 86_400), 86_400);
    }

    /// The SQL backoff must follow retry_delay, on a real SQLite table.
    #[test]
    fn backoff_sql_matches_retry_delay() {
        let db = sqlite::open(":memory:").unwrap();
        db.execute("CREATE TABLE tbl_tx (txid, status INTEGER, confirmations INTEGER, push_err, date_update, retry_since INTEGER, retry_next INTEGER)").unwrap();
        db.execute("INSERT INTO tbl_tx VALUES ('a', 0, 0, NULL, NULL, NULL, NULL)").unwrap();
        let read = |db: &Connection| {
            let mut s = db.prepare("SELECT retry_since, retry_next, push_err FROM tbl_tx WHERE txid = 'a'").unwrap();
            assert_eq!(s.next().unwrap(), sqlite::State::Row);
            (s.read::<i64, _>(0).unwrap(), s.read::<i64, _>(1).unwrap(), s.read::<String, _>(2).unwrap())
        };
        let t0 = 1_800_000_000;
        // First rejection: streak starts, retried at the next block.
        update_tx(&db, &(retry_update_sql(t0, "") + " AND status = 0"), &["fee", "a"]);
        assert_eq!(read(&db), (t0, t0, "fee".to_string()));
        // Two days later: hourly.
        let t = t0 + 2 * 86_400;
        update_tx(&db, &retry_update_sql(t, ""), &["fee", "a"]);
        assert_eq!(read(&db), (t0, t + 3_600, "fee".to_string()));
        // Ten days later: daily; the streak start never moves.
        let t = t0 + 10 * 86_400;
        update_tx(&db, &retry_update_sql(t, "status = 0, confirmations = 0, "), &["dropped", "a"]);
        assert_eq!(read(&db), (t0, t + 86_400, "dropped".to_string()));
    }

    #[test]
    fn unknown_coins_never_give_up() {
        assert_eq!(decide_push_outcome("anything", InputsState::Unknown), PushOutcome::Retry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_host_port_https_default_port() {
        assert_eq!(
            parse_host_port("https://welist.bitcoin-after.life"),
            Some(("welist.bitcoin-after.life".to_string(), 443))
        );
    }

    #[test]
    fn parse_host_port_explicit_port_and_path() {
        assert_eq!(
            parse_host_port("https://example.com:8443/ping"),
            Some(("example.com".to_string(), 8443))
        );
    }

    #[test]
    fn parse_host_port_http_default_port() {
        assert_eq!(
            parse_host_port("http://example.com"),
            Some(("example.com".to_string(), 80))
        );
    }

    #[test]
    fn parse_host_port_ipv6_literal_brackets_stripped() {
        assert_eq!(
            parse_host_port("https://[2a13:2c0::1]:443"),
            Some(("2a13:2c0::1".to_string(), 443))
        );
    }

    #[test]
    fn parse_host_port_invalid_url() {
        assert_eq!(parse_host_port("not a url"), None);
    }
}
