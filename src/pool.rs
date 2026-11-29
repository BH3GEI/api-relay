use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

// Upstream statuses that mean "this key can't serve right now, try the next one"
const RETRY_STATUSES: &[u16] = &[401, 402, 403, 429, 502, 503, 504];

/// Tries a provider's keys in priority order, putting keys that recently failed last.
///
/// Keys are sticky rather than round-robin: upstream prompt caches are per account,
/// so staying on one key until it fails keeps an agent's cache warm.
pub struct KeyPool {
    /// Until when each failed key is held back, and whether it's set aside entirely meanwhile
    cooldowns: Mutex<HashMap<String, (Instant, bool)>>,
    stats: Mutex<HashMap<String, KeyStatus>>,
    /// Requests each key is serving right now, for providers that cap that per key
    slots: Arc<Slots>,
    waits: Waits,
}

/// How long one request waits for busy keys.
#[derive(Clone, Copy)]
pub struct Waits {
    /// Retrying keys the upstream called busy (at their concurrency limit) stops after this
    pub busy: Duration,
    /// All waiting — for busy keys and for a free slot on a capped key — stops after this,
    /// counted from the request's first try
    pub total: Duration,
}

impl Default for Waits {
    fn default() -> Waits {
        // Saturated keys are waited for rather than handed to another model: slower, but the
        // request stays on the provider it was meant for
        Waits { busy: Duration::from_secs(60), total: Duration::from_secs(60) }
    }
}

impl Default for KeyPool {
    fn default() -> KeyPool {
        KeyPool::new(Waits::default())
    }
}

#[derive(Default)]
struct Slots {
    in_flight: Mutex<HashMap<String, usize>>,
    freed: Notify,
}

/// One request's place on a key with a concurrency cap; the place is given back when this is
/// dropped. Hold it for as long as the upstream's answer is being read, streaming included.
pub struct SlotGuard {
    key: String,
    slots: Arc<Slots>,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut in_flight = self.slots.in_flight.lock().unwrap();
        if let Some(n) = in_flight.get_mut(&self.key) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                in_flight.remove(&self.key);
            }
        }
        drop(in_flight);
        self.slots.freed.notify_waiters();
    }
}

/// How a request may use a provider's keys.
#[derive(Clone, Copy)]
pub struct Use {
    /// Requests one key may serve at once; 0 for no cap
    pub per_key: usize,
    /// Try keys set aside (spent or refused) when nothing else is left. A model group says no,
    /// so it moves straight on to its next model.
    pub last_resort: bool,
    /// Try a key that couldn't be reached again, within the wait, rather than give up on it at
    /// once. A model group says yes: a network blip isn't a reason to move to its next model.
    pub retry_unreachable: bool,
}

impl Use {
    /// No cap, and every key as a last resort: model lists, files.
    pub const ANY: Use = Use { per_key: 0, last_resort: true, retry_unreachable: false };
}

/// Every key was tried and none could serve the request.
#[derive(Debug)]
pub struct Exhausted {
    /// Status of the last upstream answer, None when there were no keys or no answer at all
    pub last_status: Option<u16>,
    /// Why no upstream answer was waited for, when that's the reason
    pub local: Option<Local>,
    /// Gave up while the provider was saturated: a key stayed busy until its time ran out, or
    /// was still busy or at its cap at the end. Not when keys were only unreachable, or turned
    /// out spent after being busy for a while.
    pub busy: bool,
}

/// Why the relay gave up without an upstream's answer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Local {
    /// Every key is spent or refused (only when not trying them as a last resort)
    NoUsableKey,
    /// Every usable key stayed at its concurrency cap for the whole wait
    AllKeysFull,
}

/// One try of one key, for the record of the call.
#[derive(Clone, Serialize)]
pub struct Attempt {
    /// The model tried, when a model group tried several
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The key's last few characters
    pub key: String,
    /// The upstream's status; None when it couldn't be reached
    pub status: Option<u16>,
    /// This key's answer is the one passed on
    pub served: bool,
    /// Why it was passed over (Busy, OutOfQuota, …)
    pub failure: Option<String>,
    /// The upstream's error, or the network error
    pub detail: Option<String>,
    pub ms: u64,
}

/// How much of an upstream's error answer an attempt keeps
const DETAIL_MAX: usize = 2000;

/// What the pool has seen of one key since the relay started.
#[derive(Default, Clone, Serialize)]
pub struct KeyStatus {
    pub ok: u64,
    pub failed: u64,
    /// Upstream status code of the last attempt, or "network error"
    pub last_result: Option<String>,
    /// Unix seconds of the last attempt
    pub last_used: Option<u64>,
    /// Seconds left before the key is tried first again; 0 when ready
    pub cooling_secs: u64,
    /// Requests it is serving right now, when its provider caps that
    pub in_flight: usize,
}

/// How often a request waiting for a free slot looks again, in case a release went unnoticed
const SLOT_POLL: Duration = Duration::from_millis(250);

impl KeyPool {
    pub fn new(waits: Waits) -> KeyPool {
        KeyPool { cooldowns: Default::default(), stats: Default::default(), slots: Default::default(), waits }
    }

    /// A place on `key` if it has one free under `cap` (0: no cap, and nothing to hold).
    fn take_slot(&self, key: &str, cap: usize) -> Option<Option<SlotGuard>> {
        if cap == 0 {
            return Some(None);
        }
        let mut in_flight = self.slots.in_flight.lock().unwrap();
        let n = in_flight.entry(key.to_string()).or_default();
        if *n >= cap {
            return None;
        }
        *n += 1;
        Some(Some(SlotGuard { key: key.to_string(), slots: self.slots.clone() }))
    }

    /// Requests `key` is serving right now under a cap.
    pub fn in_flight(&self, key: &str) -> usize {
        self.slots.in_flight.lock().unwrap().get(key).copied().unwrap_or(0)
    }

    /// Keys in try order: ready keys in priority order, then cooling keys, soonest ready first.
    /// Keys set aside (spent or refused) are left out while they cool; when nothing else is
    /// left they are tried as a `last_resort`, or not at all.
    fn order(&self, keys: Vec<String>, last_resort: bool) -> Vec<String> {
        let now = Instant::now();
        let cooldowns = self.cooldowns.lock().unwrap();
        let held = |k: &String| cooldowns.get(k).filter(|(until, _)| *until > now).copied();
        let (ready, mut cooling): (Vec<String>, Vec<String>) = keys.into_iter().partition(|k| held(k).is_none());
        cooling.sort_by_key(|k| held(k).map(|(until, _)| until));
        let (aside, cooling): (Vec<String>, Vec<String>) = cooling.into_iter().partition(|k| held(k).is_some_and(|(_, aside)| aside));
        if ready.is_empty() && cooling.is_empty() {
            return if last_resort { aside } else { Vec::new() };
        }
        ready.into_iter().chain(cooling).collect()
    }

    fn cool(&self, key: &str, dur: Duration, aside: bool) {
        self.cooldowns.lock().unwrap().insert(key.to_string(), (Instant::now() + dur, aside));
    }

    fn record(&self, key: &str, result: String, ok: bool) {
        let mut stats = self.stats.lock().unwrap();
        let s = stats.entry(key.to_string()).or_default();
        if ok { s.ok += 1 } else { s.failed += 1 }
        s.last_result = Some(result);
        s.last_used = SystemTime::now().duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
    }

    pub fn status(&self, key: &str) -> KeyStatus {
        let mut s = self.stats.lock().unwrap().get(key).cloned().unwrap_or_default();
        s.cooling_secs = self.cooldowns.lock().unwrap().get(key)
            .map_or(0, |(until, _)| until.saturating_duration_since(Instant::now()).as_secs());
        s.in_flight = self.in_flight(key);
        s
    }

    /// Send with each key in turn until one gets a response worth returning.
    /// `build` makes the request for a given key; it is called once per attempt, and each
    /// attempt is added to `attempts`.
    ///
    /// Keys that were only busy (at their concurrency limit) are tried again for a while
    /// before giving up, so a burst waits its turn instead of failing. With a cap per key, keys
    /// at the cap aren't sent to at all; the request waits for a free slot instead. The slot
    /// comes back with the response: keep it until the response has been read to the end.
    pub async fn send<F>(&self, keys: Vec<String>, how: Use, attempts: &mut Vec<Attempt>, build: F) -> Result<(reqwest::Response, Option<SlotGuard>), Exhausted>
    where
        F: Fn(&str) -> reqwest::RequestBuilder,
    {
        let started = Instant::now();
        let all = keys.clone();
        let keys = self.order(keys, how.last_resort);
        if keys.is_empty() {
            if all.is_empty() || how.last_resort {
                return Err(Exhausted { last_status: None, local: None, busy: false });
            }
            // What the keys last answered, as trying them all again would most likely end
            let last_status = all.last().and_then(|k| self.stats.lock().unwrap().get(k)?.last_result.as_deref()?.parse().ok());
            return Err(Exhausted { last_status, local: Some(Local::NoUsableKey), busy: false });
        }
        let mut to_try = keys.clone();
        let mut last_status = None;
        let mut busy_rounds = 0u32;
        // Keys the upstream called busy, waiting until `busy_at` to be tried again
        let mut waiting: Vec<String> = Vec::new();
        let mut busy_at = started;
        // Whether a key now waiting was really busy (not just unreachable), and whether a busy
        // key ran out of time: then the provider is saturated, not gone, and a group waits for it
        // rather than look elsewhere
        let mut waiting_has_busy = false;
        let mut had_busy = false;
        loop {
            let mut busy = Vec::new();
            let mut round_busy = false;
            let mut full = Vec::new();
            for key in &to_try {
                let Some(slot) = self.take_slot(key, how.per_key) else {
                    full.push(key.clone());
                    continue;
                };
                let tried = Instant::now();
                let mut attempt = |status, served, failure: Option<String>, detail: Option<String>| attempts.push(Attempt {
                    model: None, key: tail(key).to_string(), status, served, failure,
                    detail: detail.map(|d| d.chars().take(DETAIL_MAX).collect()),
                    ms: tried.elapsed().as_millis() as u64,
                });
                let resp = match build(key).send().await {
                    Ok(r) => r,
                    Err(e) => {
                        attempt(None, false, None, Some(e.to_string()));
                        eprintln!("key …{}: request failed ({e:?}), cooling 10s", tail(key));
                        self.record(key, "network error".into(), false);
                        self.cool(key, Duration::from_secs(10), false);
                        if how.retry_unreachable {
                            // Tried again like a busy key; only a whole wait of these gives up on it
                            busy.push(key.clone());
                        }
                        continue;
                    }
                };
                let status = resp.status().as_u16();
                // A 400 is usually the request's own fault, but some upstreams answer an expired
                // plan or an empty balance with one; read it to tell, and pass it on otherwise
                let (resp, spent) = if status == 400 { read_400(resp).await } else { (resp, false) };
                if !RETRY_STATUSES.contains(&status) && !spent {
                    // Anything we don't retry (including a 400 for a bad request) means the key works
                    self.record(key, status.to_string(), true);
                    self.cooldowns.lock().unwrap().remove(key);
                    attempt(Some(status), true, None, None);
                    return Ok((resp, slot));
                }
                self.record(key, status.to_string(), false);
                let retry_after = retry_after(&resp);
                // The body isn't passed on: upstream errors can name the account behind the key
                let body = resp.text().await.unwrap_or_default();
                drop(slot);
                let failure = Failure::of(status, &body);
                attempt(Some(status), false, Some(format!("{failure:?}")), Some(body));
                let dur = failure.cooldown(retry_after);
                eprintln!("key …{}: upstream {status} ({failure:?}), cooling {}s", tail(key), dur.as_secs());
                self.cool(key, dur, matches!(failure, Failure::OutOfQuota | Failure::Refused));
                if failure == Failure::Busy {
                    round_busy = true;
                    busy.push(key.clone());
                }
                last_status = Some(status);
            }

            // Busy keys are retried after a growing pause, within the busy wait; keys at their cap
            // are tried again as soon as a slot frees. All of it within the total wait, counted
            // from the first try.
            if !busy.is_empty() {
                busy_rounds += 1;
                busy_at = Instant::now() + Duration::from_secs(busy_rounds.min(5) as u64);
                waiting.extend(busy);
                waiting_has_busy |= round_busy;
            }
            // Out of time for busy (or unreachable) keys
            if !waiting.is_empty() && busy_at > started + self.waits.busy {
                waiting.clear();
                had_busy |= waiting_has_busy;
                waiting_has_busy = false;
            }
            let deadline = started + self.waits.total;
            if waiting.is_empty() && full.is_empty() {
                return Err(Exhausted { last_status, local: None, busy: had_busy });
            }
            let now = Instant::now();
            if now >= deadline {
                let local = (last_status.is_none() && !full.is_empty()).then_some(Local::AllKeysFull);
                return Err(Exhausted { last_status, local, busy: had_busy || !full.is_empty() || waiting_has_busy });
            }
            let wake = if waiting.is_empty() { deadline } else { busy_at.min(deadline) };
            if full.is_empty() {
                tokio::time::sleep_until(wake.into()).await;
            } else {
                // A freed slot wakes this early (or it looks again shortly, in case a release
                // went unnoticed); busy keys still wait for their own time
                let _ = tokio::time::timeout(SLOT_POLL.min(wake.saturating_duration_since(now)), self.slots.freed.notified()).await;
            }
            let now = Instant::now();
            let retry_busy = !waiting.is_empty() && now >= busy_at;
            // Try again in the keys' order: the keys at their cap, and the busy ones once due
            to_try = keys.iter().filter(|k| full.contains(k) || (retry_busy && waiting.contains(k))).cloned().collect();
            if retry_busy {
                waiting.clear();
                waiting_has_busy = false;
            }
        }
    }
}

/// Why a key couldn't serve a request, read from the upstream's answer.
#[derive(Debug, PartialEq)]
enum Failure {
    /// At its concurrency limit: free again in moments (Kimi says so with a 403)
    Busy,
    /// Its plan's quota is used up until the window resets
    OutOfQuota,
    /// Rejected: a bad, expired or suspended key
    Refused,
    /// Rate limited, or the upstream is struggling
    Other,
}

impl Failure {
    fn of(status: u16, body: &str) -> Failure {
        let body = body.to_lowercase();
        let says = |words: &[&str]| words.iter().any(|w| body.contains(w));
        if says(&["concurren", "并发"]) {
            Failure::Busy
        } else if status == 400 || status == 429 && says(&["quota", "usage limit", "使用上限", "额度", "余额"]) {
            // A 400 only gets here when it says the plan or balance is spent
            Failure::OutOfQuota
        } else if (401..=403).contains(&status) {
            Failure::Refused
        } else {
            Failure::Other
        }
    }

    fn cooldown(&self, retry_after: Option<u64>) -> Duration {
        Duration::from_secs(match self {
            Failure::Busy => 3,
            // Checked again every half hour, so a key comes back soon after its window resets
            Failure::OutOfQuota => retry_after.unwrap_or(1800).clamp(60, 1800),
            Failure::Refused => 600,
            Failure::Other => retry_after.unwrap_or(30).clamp(1, 600),
        })
    }
}

/// Words in a 400 that mean the key's plan or balance can't pay for requests, not that the
/// request is wrong (Volcengine Ark: "does not have a valid AgentPlan subscription").
const SPENT_WORDS: &[&str] = &["subscription", "订阅", "quota", "额度", "余额", "insufficient balance", "arrear", "欠费"];

/// A 400 answer, read whole, and whether it says the key is spent; the answer comes back as it was.
async fn read_400(resp: reqwest::Response) -> (reqwest::Response, bool) {
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.bytes().await.unwrap_or_default();
    let text = String::from_utf8_lossy(&body).to_lowercase();
    let spent = SPENT_WORDS.iter().any(|w| text.contains(w));
    let mut rebuilt = http::Response::new(body);
    *rebuilt.status_mut() = status;
    *rebuilt.headers_mut() = headers;
    (reqwest::Response::from(rebuilt), spent)
}

fn retry_after(resp: &reqwest::Response) -> Option<u64> {
    resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|s| s.parse().ok())
}

/// The last few characters of a key, enough to tell keys apart in logs and on the admin page.
pub fn tail(key: &str) -> &str {
    key.char_indices().rev().nth(3).map_or(key, |(i, _)| &key[i..])
}
