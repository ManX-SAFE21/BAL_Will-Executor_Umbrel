//! UMBREL: what this executor really protects.
//!
//! Counting envelopes overstates it: every update of a plan is a new set of
//! envelopes for the same coins, and a will whose owner has spent the coins is
//! dead. So the unit here is the COIN: each one counts once, and only while it
//! is unspent.

use std::collections::{HashMap, HashSet};

/// "txid:vout"
pub type Coin = String;

/// Envelopes delivered within this many seconds belong to the same version.
const SAME_DELIVERY: i64 = 60;

#[derive(Debug, Clone)]
pub struct Envelope {
    pub txid: String,
    /// Same key = same coins and heirs (fee levels of one will).
    pub will_key: String,
    pub created: i64,
    pub fee: i64,
    pub inputs: Vec<Coin>,
    /// Already on the network: its outputs are real coins.
    pub sent: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Value {
    pub protected_sats: i64,
    pub active_plans: i64,
    pub expected_fees: i64,
}

/// The real coins behind an envelope. In a plan with several deliveries an
/// envelope spends the change of the previous one: go back to the first.
fn root_coins(env: &Envelope, by_txid: &HashMap<&str, &Envelope>) -> HashSet<Coin> {
    let mut roots = HashSet::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut todo: Vec<&Coin> = env.inputs.iter().collect();
    while let Some(coin) = todo.pop() {
        let parent = coin.split(':').next().unwrap_or_default();
        match by_txid.get(parent) {
            Some(p) if !p.sent => {
                if seen.insert(p.txid.as_str()) {
                    todo.extend(p.inputs.iter());
                }
            }
            _ => {
                roots.insert(coin.clone());
            }
        }
    }
    roots
}

/// `all` = every envelope of one network; `waiting` = txids not sent yet;
/// `amount` = sats of an unspent coin, None if spent. An error of `amount`
/// stops the count: better the previous figure than a wrong one.
pub fn compute<E>(
    all: &[Envelope],
    waiting: &HashSet<String>,
    mut amount: impl FnMut(&Coin) -> Result<Option<i64>, E>,
) -> Result<Value, E> {
    let by_txid: HashMap<&str, &Envelope> = all.iter().map(|e| (e.txid.as_str(), e)).collect();
    let mut coins: HashMap<Coin, Option<i64>> = HashMap::new();
    // Plans: groups of live envelopes that share at least one coin.
    let mut plans: Vec<(HashSet<Coin>, Vec<&Envelope>)> = Vec::new();
    for env in all.iter().filter(|e| waiting.contains(&e.txid)) {
        let mut roots = root_coins(env, &by_txid);
        let mut alive = !roots.is_empty();
        for c in &roots {
            if !coins.contains_key(c) {
                let sats = amount(c)?;
                coins.insert(c.clone(), sats);
            }
            alive &= coins[c].is_some();
        }
        if !alive {
            continue;
        }
        let mut members = vec![env];
        let mut others = Vec::new();
        for (c, m) in plans {
            if c.is_disjoint(&roots) {
                others.push((c, m));
            } else {
                roots.extend(c);
                members.extend(m);
            }
        }
        others.push((roots, members));
        plans = others;
    }
    let mut value = Value { active_plans: plans.len() as i64, ..Value::default() };
    for (roots, members) in &plans {
        value.protected_sats += roots.iter().filter_map(|c| coins[c]).sum::<i64>();
        // Only the last version counts, and its fee levels pay once.
        let last = members.iter().map(|e| e.created).max().unwrap_or(0);
        let mut fees: HashMap<&str, i64> = HashMap::new();
        for e in members.iter().filter(|e| e.created >= last - SAME_DELIVERY) {
            let fee = fees.entry(e.will_key.as_str()).or_insert(0);
            *fee = (*fee).max(e.fee);
        }
        value.expected_fees += fees.values().sum::<i64>();
    }
    Ok(value)
}

/// Two significant digits: the exact sum could point to a single wallet.
pub fn rounded(sats: i64) -> i64 {
    let mut unit = 1;
    while sats / unit >= 100 {
        unit *= 10;
    }
    (sats + unit / 2) / unit * unit
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(txid: &str, key: &str, created: i64, inputs: &[&str]) -> Envelope {
        Envelope {
            txid: txid.into(),
            will_key: key.into(),
            created,
            fee: 1000,
            inputs: inputs.iter().map(|s| s.to_string()).collect(),
            sent: false,
        }
    }

    fn value(all: &[Envelope], spent: &[&str]) -> Value {
        let waiting = all.iter().filter(|e| !e.sent).map(|e| e.txid.clone()).collect();
        compute(all, &waiting, |c| Ok::<_, ()>((!spent.contains(&c.as_str())).then_some(500))).unwrap()
    }

    fn v(protected_sats: i64, active_plans: i64, expected_fees: i64) -> Value {
        Value { protected_sats, active_plans, expected_fees }
    }

    #[test]
    fn a_plan_updated_many_times_counts_once() {
        // Three deliveries a year, each spending the change of the one before.
        let mut all = Vec::new();
        for n in 0..12 {
            let t = n * 86_400;
            all.push(env(&format!("a{n}"), &format!("a{n}"), t, &["x:0", "y:1"]));
            all.push(env(&format!("b{n}"), &format!("b{n}"), t, &[&format!("a{n}:2")]));
            all.push(env(&format!("c{n}"), &format!("c{n}"), t, &[&format!("b{n}:2")]));
        }
        assert_eq!(value(&all, &[]), v(1000, 1, 3000));
        // The owner spent one of the coins: nothing of that plan can be sent.
        assert_eq!(value(&all, &["y:1"]), v(0, 0, 0));
    }

    #[test]
    fn update_after_receiving_and_after_spending() {
        let old = env("a", "a", 0, &["x:0"]);
        let received = env("b", "b", 90_000, &["x:0", "y:0"]);
        assert_eq!(value(&[old.clone(), received], &[]), v(1000, 1, 1000));
        let spent = env("c", "c", 90_000, &["change:1"]);
        assert_eq!(value(&[old, spent], &["x:0"]), v(500, 1, 1000));
    }

    #[test]
    fn fee_levels_pay_once_and_other_wallets_add_up() {
        let all = [
            env("a10", "a", 100, &["x:0"]),
            env("a100", "a", 101, &["x:0"]),
            env("b", "b", 100, &["z:0"]),
        ];
        assert_eq!(value(&all, &[]), v(1000, 2, 2000));
    }

    #[test]
    fn a_plan_joined_by_a_later_envelope() {
        let all = [env("a", "a", 0, &["x:0"]), env("b", "b", 0, &["y:0"]), env("c", "c", 900, &["x:0", "y:0"])];
        assert_eq!(value(&all, &[]), v(1000, 1, 1000));
    }

    #[test]
    fn next_delivery_of_a_plan_already_started() {
        // The first envelope is confirmed: its change is now the coin.
        let mut first = env("a", "a", 0, &["x:0"]);
        first.sent = true;
        assert_eq!(value(&[first, env("b", "b", 0, &["a:2"])], &["x:0"]), v(500, 1, 1000));
    }

    #[test]
    fn a_node_error_is_not_a_zero() {
        let all = [env("a", "a", 0, &["x:0"])];
        let waiting = HashSet::from(["a".to_string()]);
        assert_eq!(compute(&all, &waiting, |_| Err::<Option<i64>, _>("down")), Err("down"));
    }

    #[test]
    fn rounding() {
        assert_eq!([0, 7, 99, 123_456_789, 996_000].map(rounded), [0, 7, 99, 120_000_000, 1_000_000]);
    }
}
