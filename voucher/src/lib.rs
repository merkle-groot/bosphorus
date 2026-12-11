//! Gas vouchers (docs/plan/voucher-plan.md): a funded shared private account handed to a new
//! wallet as its GMS sealed to the wallet's sealing key. This crate holds what the server
//! (`bos voucher serve`) and its clients share, without the chain:
//!
//! - [`Challenge`]: stateless and HMAC-authenticated, so the server keeps no per-request state
//!   until a voucher is claimed.
//! - The proof of work: `sha256(nonce ‖ sealing_key ‖ solution)` has at least `difficulty` leading
//!   zero bits, so a solution is bound to the key the voucher gets sealed to.
//! - [`StockRecord`] (one minted voucher, secret) and the ledger of handed-out accounts.
//! - [`Dispenser`]: the server's checks and its ledger, which is fsynced before a voucher leaves.

use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{self, Write as _},
    net::IpAddr,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use hmac::{Hmac, Mac as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// ≈50 s of solving on one core of the M1 Air, ≈13 s on the client's 4 threads
/// (docs/spikes/V2-voucher-tools.md: ~2.7M hashes/s with sha2's portable code, 2^27 tries on
/// average; 26 would be half that).
pub const DEFAULT_DIFFICULTY: u32 = 27;
/// A challenge's lifetime: long enough for a slow machine's solve, short enough that the spent
/// nonces the server keeps stay few.
pub const CHALLENGE_TTL_MS: u64 = 10 * 60_000;
/// Vouchers per client IP in [`PER_IP_WINDOW_MS`].
pub const DEFAULT_PER_IP: usize = 2;
pub const PER_IP_WINDOW_MS: u64 = 24 * 3_600_000;
/// Vouchers handed out by the whole server in [`HOUR_MS`] (sliding), whoever asks: a cap on how
/// fast the stock can be drained from many addresses.
pub const DEFAULT_PER_HOUR: usize = 6;
pub const HOUR_MS: u64 = 3_600_000;

const MAC_DOMAIN: &[u8] = b"bosphorus/voucher/challenge/v1";

/// `GET /challenge`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Challenge {
    /// 16 random bytes, hex.
    pub nonce: String,
    pub expires_ms: u64,
    pub difficulty: u32,
    /// HMAC-SHA256 over the other fields under the server's key, hex.
    pub mac: String,
}

impl Challenge {
    pub fn new(key: &[u8], now_ms: u64, difficulty: u32) -> Self {
        let nonce = hex::encode(rand::random::<[u8; 16]>());
        let expires_ms = now_ms.saturating_add(CHALLENGE_TTL_MS);
        let mac = hex::encode(mac(key, &nonce, expires_ms, difficulty).finalize().into_bytes());
        Self { nonce, expires_ms, difficulty, mac }
    }

    /// The server issued it (constant-time comparison).
    pub fn authentic(&self, key: &[u8]) -> bool {
        hex::decode(&self.mac).is_ok_and(|tag| mac(key, &self.nonce, self.expires_ms, self.difficulty).verify_slice(&tag).is_ok())
    }

    pub fn nonce_bytes(&self) -> Option<Vec<u8>> {
        hex::decode(&self.nonce).ok()
    }
}

fn mac(key: &[u8], nonce: &str, expires_ms: u64, difficulty: u32) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(MAC_DOMAIN);
    mac.update(&(nonce.len() as u64).to_be_bytes());
    mac.update(nonce.as_bytes());
    mac.update(&expires_ms.to_be_bytes());
    mac.update(&difficulty.to_be_bytes());
    mac
}

/// `POST /voucher`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VoucherRequest {
    pub challenge: Challenge,
    /// The wallet's sealing public key (ML-KEM-768 encapsulation key), hex.
    pub sealing_key: String,
    pub solution: u64,
}

/// The answer to a granted [`VoucherRequest`]: what the wallet needs to register the voucher.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoucherResponse {
    /// The GMS sealed to the request's sealing key (`GroupKeyHolder::seal_for`), hex.
    pub sealed_gms: String,
    /// The shared account's derivation id, hex (32 bytes).
    pub derivation_id: String,
    /// The shared account (base58, as in `Private/<id>`).
    pub account: String,
    pub amount: u128,
    /// The block of the mint tx: the wallet scans from there.
    pub mint_block: u64,
}

/// `GET /stock`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StockLeft {
    pub left: usize,
}

/// Any refusal's body.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ErrorBody {
    /// [`Refusal::code`].
    pub error: String,
    pub message: String,
}

/// One minted voucher, a line of the stock file (mode 600). `gms` is the secret.
#[derive(Clone, Serialize, Deserialize)]
pub struct StockRecord {
    /// The group master secret, hex (32 bytes).
    pub gms: String,
    pub derivation_id: String,
    pub account: String,
    pub amount: u128,
    pub mint_block: u64,
}

impl std::fmt::Debug for StockRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StockRecord").field("gms", &"<redacted>").field("account", &self.account).field("amount", &self.amount).field("mint_block", &self.mint_block).finish()
    }
}

/// One handed-out voucher, a line of the ledger. The nonce stays spent across a restart.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LedgerRecord {
    pub account: String,
    pub at_ms: u64,
    pub nonce: String,
    pub expires_ms: u64,
}

// ---- proof of work ----------------------------------------------------------------------------

fn prefix(nonce: &[u8], sealing_key: &[u8]) -> Sha256 {
    let mut h = Sha256::new();
    h.update(nonce);
    h.update(sealing_key);
    h
}

fn zero_bits(hash: &[u8]) -> u32 {
    let mut bits = 0;
    for b in hash {
        if *b != 0 {
            return bits + b.leading_zeros();
        }
        bits += 8;
    }
    bits
}

/// `sha256(nonce ‖ sealing_key ‖ solution as 8 bytes LE)` has at least `difficulty` leading zero bits.
pub fn pow_ok(nonce: &[u8], sealing_key: &[u8], solution: u64, difficulty: u32) -> bool {
    let mut h = prefix(nonce, sealing_key);
    h.update(solution.to_le_bytes());
    zero_bits(&h.finalize()) >= difficulty
}

/// Searches solutions from 0 on one thread until one passes or `stop` is set. 2^difficulty tries
/// on average; the prefix is hashed once.
pub fn solve(nonce: &[u8], sealing_key: &[u8], difficulty: u32, stop: &AtomicBool) -> Option<u64> {
    search(&prefix(nonce, sealing_key), difficulty, 0, 1, stop)
}

/// [`solve`] on `threads` threads (thread `i` tries `i`, `i + threads`, …); the first solution
/// found stops the others.
pub fn solve_on(nonce: &[u8], sealing_key: &[u8], difficulty: u32, threads: u64, stop: &AtomicBool) -> Option<u64> {
    let base = prefix(nonce, sealing_key);
    let done = AtomicBool::new(false);
    let found = std::sync::Mutex::new(None);
    std::thread::scope(|s| {
        for i in 0..threads.max(1) {
            let (base, done, found) = (&base, &done, &found);
            s.spawn(move || {
                let either = StopEither(stop, done);
                if let Some(solution) = search(base, difficulty, i, threads.max(1), &either) {
                    done.store(true, Ordering::Relaxed);
                    found.lock().expect("not poisoned").get_or_insert(solution);
                }
            });
        }
    });
    found.into_inner().expect("not poisoned")
}

struct StopEither<'a>(&'a AtomicBool, &'a AtomicBool);

trait Stop {
    fn stopped(&self) -> bool;
}

impl Stop for AtomicBool {
    fn stopped(&self) -> bool {
        self.load(Ordering::Relaxed)
    }
}

impl Stop for StopEither<'_> {
    fn stopped(&self) -> bool {
        self.0.stopped() || self.1.stopped()
    }
}

fn search(base: &Sha256, difficulty: u32, start: u64, step: u64, stop: &impl Stop) -> Option<u64> {
    let mut solution = start;
    let mut n = 0u32;
    loop {
        n = n.wrapping_add(1);
        if n & 0xffff == 0 && stop.stopped() {
            return None;
        }
        let mut h = base.clone();
        h.update(solution.to_le_bytes());
        if zero_bits(&h.finalize()) >= difficulty {
            return Some(solution);
        }
        solution = solution.checked_add(step)?;
    }
}

/// Hashes per second of [`solve`]'s loop over `tries` tries (no solution expected).
pub fn hash_rate(sealing_key_len: usize, tries: u64) -> f64 {
    let key = vec![7u8; sealing_key_len];
    let started = std::time::Instant::now();
    let mut found = 0;
    let base = prefix(&[1; 16], &key);
    for solution in 0..tries {
        let mut h = base.clone();
        h.update(solution.to_le_bytes());
        found += u64::from(zero_bits(&h.finalize()) >= 64);
    }
    std::hint::black_box(found);
    tries as f64 / started.elapsed().as_secs_f64()
}

// ---- stock and ledger files -------------------------------------------------------------------

/// The complete lines of a JSON-lines file; a trailing line without its newline is one being
/// written and doesn't count. A missing file has none.
fn read_lines<T: for<'de> Deserialize<'de>>(path: &Path) -> io::Result<(Vec<T>, usize)> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((vec![], 0)),
        Err(e) => return Err(e),
    };
    let complete = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let mut out = vec![];
    for (i, line) in bytes[..complete].split(|b| *b == b'\n').enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        out.push(serde_json::from_slice(line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{} line {}: {e}", path.display(), i + 1)))?);
    }
    Ok((out, complete))
}

pub fn read_stock(path: &Path) -> io::Result<Vec<StockRecord>> {
    Ok(read_lines(path)?.0)
}

pub fn read_ledger(path: &Path) -> io::Result<Vec<LedgerRecord>> {
    Ok(read_lines(path)?.0)
}

/// Appends `value` as one line to a mode-600 file and fsyncs it before returning.
pub fn append_line<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    let mut file = OpenOptions::new().create(true).append(true).mode(0o600).open(path)?;
    file.write_all(&line)?;
    file.sync_all()
}

// ---- the server ---------------------------------------------------------------------------------

/// Why a request got no voucher.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    BadRequest(String),
    BadMac,
    Expired,
    Replayed,
    BadSolution,
    BadKey(String),
    RateLimited,
    Busy,
    Empty,
    Io(String),
}

impl Refusal {
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadRequest(_) => "bad_request",
            Self::BadMac => "bad_mac",
            Self::Expired => "expired",
            Self::Replayed => "replayed",
            Self::BadSolution => "bad_solution",
            Self::BadKey(_) => "bad_key",
            Self::RateLimited => "rate_limited",
            Self::Busy => "busy",
            Self::Empty => "empty",
            Self::Io(_) => "server_error",
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::BadRequest(_) | Self::BadKey(_) => 400,
            Self::BadMac | Self::BadSolution => 403,
            Self::Expired => 410,
            Self::Replayed => 409,
            Self::RateLimited | Self::Busy => 429,
            Self::Empty => 503,
            Self::Io(_) => 500,
        }
    }

    pub fn body(&self) -> ErrorBody {
        let message = match self {
            Self::BadRequest(m) => format!("bad request: {m}"),
            Self::BadMac => "this challenge wasn't issued by this server".into(),
            Self::Expired => "the challenge expired: fetch a new one".into(),
            Self::Replayed => "this challenge was already used: fetch a new one".into(),
            Self::BadSolution => "the solution doesn't solve the challenge for this sealing key".into(),
            Self::BadKey(m) => format!("bad sealing key: {m}"),
            Self::RateLimited => "too many vouchers for this address today: try again tomorrow".into(),
            Self::Busy => "too many vouchers handed out in the last hour: try again in a while".into(),
            Self::Empty => "no vouchers left: try again later".into(),
            Self::Io(_) => "the server couldn't record the voucher: try again later".into(),
        };
        ErrorBody { error: self.code().into(), message }
    }
}

/// The server's state: the stock file is reread on each claim (so it can be topped up while it
/// runs), the ledger is loaded once and appended to. Spent nonces and the hourly count come back
/// from the ledger on a restart; the per-IP counts don't (no IPs on disk).
pub struct Dispenser {
    key: Vec<u8>,
    pub difficulty: u32,
    pub per_ip: usize,
    pub per_hour: usize,
    stock: PathBuf,
    ledger: PathBuf,
    handed: HashSet<String>,
    spent: HashMap<String, u64>,
    by_ip: HashMap<IpAddr, Vec<u64>>,
    granted: Vec<u64>,
}

impl Dispenser {
    /// Loads the ledger, dropping a last line a crash cut short (its voucher was never answered).
    pub fn open(key: Vec<u8>, difficulty: u32, per_ip: usize, per_hour: usize, stock: PathBuf, ledger: PathBuf) -> io::Result<Self> {
        let (records, complete) = read_lines::<LedgerRecord>(&ledger)?;
        if ledger.exists() && std::fs::metadata(&ledger)?.len() > complete as u64 {
            File::options().write(true).open(&ledger)?.set_len(complete as u64)?;
        }
        let handed = records.iter().map(|r| r.account.clone()).collect();
        let granted = records.iter().map(|r| r.at_ms).collect();
        let spent = records.into_iter().map(|r| (r.nonce, r.expires_ms)).collect();
        let dispenser = Self { key, difficulty, per_ip, per_hour, stock, ledger, handed, spent, by_ip: HashMap::new(), granted };
        dispenser.left()?;
        Ok(dispenser)
    }

    pub fn challenge(&self, now_ms: u64) -> Challenge {
        Challenge::new(&self.key, now_ms, self.difficulty)
    }

    /// Stock records not handed out yet.
    pub fn left(&self) -> io::Result<usize> {
        Ok(read_stock(&self.stock)?.iter().filter(|r| !self.handed.contains(&r.account)).count())
    }

    /// Checks `request` and hands out the next voucher: `seal` seals its GMS to the request's
    /// sealing key (an error means the key is unusable, and nothing is handed out). The ledger
    /// line is on disk before this returns the voucher.
    pub fn claim(&mut self, request: &VoucherRequest, ip: IpAddr, now_ms: u64, seal: impl FnOnce(&StockRecord, &[u8]) -> Result<Vec<u8>, String>) -> Result<VoucherResponse, Refusal> {
        let c = &request.challenge;
        let nonce = c.nonce_bytes().filter(|n| n.len() == 16).ok_or_else(|| Refusal::BadRequest("nonce: 16 bytes, hex".into()))?;
        let key = hex::decode(&request.sealing_key).map_err(|_| Refusal::BadRequest("sealing_key: hex".into()))?;
        if !c.authentic(&self.key) {
            return Err(Refusal::BadMac);
        }
        if now_ms > c.expires_ms {
            return Err(Refusal::Expired);
        }
        self.spent.retain(|_, expires| *expires >= now_ms);
        if self.spent.contains_key(&c.nonce) {
            return Err(Refusal::Replayed);
        }
        if !pow_ok(&nonce, &key, request.solution, c.difficulty) {
            return Err(Refusal::BadSolution);
        }
        // One solved challenge, one try, whatever follows.
        self.spent.insert(c.nonce.clone(), c.expires_ms);
        let times = self.by_ip.entry(ip).or_default();
        times.retain(|t| now_ms.saturating_sub(*t) < PER_IP_WINDOW_MS);
        if times.len() >= self.per_ip {
            return Err(Refusal::RateLimited);
        }
        self.granted.retain(|t| now_ms.saturating_sub(*t) < HOUR_MS);
        if self.granted.len() >= self.per_hour {
            return Err(Refusal::Busy);
        }
        let stock = read_stock(&self.stock).map_err(|e| Refusal::Io(e.to_string()))?;
        let record = stock.into_iter().find(|r| !self.handed.contains(&r.account)).ok_or(Refusal::Empty)?;
        let sealed = seal(&record, &key).map_err(Refusal::BadKey)?;
        let line = LedgerRecord { account: record.account.clone(), at_ms: now_ms, nonce: c.nonce.clone(), expires_ms: c.expires_ms };
        append_line(&self.ledger, &line).map_err(|e| Refusal::Io(e.to_string()))?;
        self.handed.insert(record.account.clone());
        self.by_ip.entry(ip).or_default().push(now_ms);
        self.granted.push(now_ms);
        Ok(VoucherResponse { sealed_gms: hex::encode(sealed), derivation_id: record.derivation_id, account: record.account, amount: record.amount, mint_block: record.mint_block })
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    const KEY: &[u8] = b"test hmac key, 32 bytes or so...";
    const DIFF: u32 = 8;
    const NOW: u64 = 1_000_000;

    struct Setup {
        dir: PathBuf,
    }

    impl Setup {
        fn new(name: &str, vouchers: usize) -> Self {
            let dir = std::env::temp_dir().join(format!("bos-voucher-test-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            for i in 0..vouchers {
                let r = StockRecord { gms: hex::encode([i as u8; 32]), derivation_id: hex::encode([9; 32]), account: format!("acct{i}"), amount: 40_000_000, mint_block: 100 + i as u64 };
                append_line(&dir.join("stock.jsonl"), &r).unwrap();
            }
            Self { dir }
        }

        fn open(&self, per_ip: usize) -> Dispenser {
            self.open_capped(per_ip, 100)
        }

        fn open_capped(&self, per_ip: usize, per_hour: usize) -> Dispenser {
            Dispenser::open(KEY.to_vec(), DIFF, per_ip, per_hour, self.dir.join("stock.jsonl"), self.dir.join("ledger.jsonl")).unwrap()
        }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn request(d: &Dispenser, sealing_key: &[u8]) -> VoucherRequest {
        request_at(d, sealing_key, NOW)
    }

    fn request_at(d: &Dispenser, sealing_key: &[u8], now_ms: u64) -> VoucherRequest {
        let challenge = d.challenge(now_ms);
        let solution = solve(&challenge.nonce_bytes().unwrap(), sealing_key, challenge.difficulty, &AtomicBool::new(false)).unwrap();
        VoucherRequest { challenge, sealing_key: hex::encode(sealing_key), solution }
    }

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, last])
    }

    fn seal(r: &StockRecord, key: &[u8]) -> Result<Vec<u8>, String> {
        Ok([r.gms.as_bytes(), key].concat())
    }

    #[test]
    fn grants_one_and_records_it() {
        let s = Setup::new("grant", 2);
        let mut d = s.open(2);
        let got = d.claim(&request(&d, b"key A"), ip(1), NOW, seal).unwrap();
        assert_eq!(got.account, "acct0");
        assert_eq!(d.left().unwrap(), 1);
        assert_eq!(std::fs::metadata(s.dir.join("ledger.jsonl")).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn bad_mac() {
        let s = Setup::new("mac", 2);
        let mut d = s.open(2);
        let mut r = request(&d, b"key A");
        r.challenge.difficulty = 1;
        assert_eq!(d.claim(&r, ip(1), NOW, seal), Err(Refusal::BadMac));
        let other = Challenge::new(b"another server's key", NOW, DIFF);
        let r = VoucherRequest { solution: solve(&other.nonce_bytes().unwrap(), b"key A", DIFF, &AtomicBool::new(false)).unwrap(), challenge: other, sealing_key: hex::encode(b"key A") };
        assert_eq!(d.claim(&r, ip(1), NOW, seal), Err(Refusal::BadMac));
        assert_eq!(d.left().unwrap(), 2);
    }

    #[test]
    fn expired() {
        let s = Setup::new("expired", 2);
        let mut d = s.open(2);
        let r = request(&d, b"key A");
        assert_eq!(d.claim(&r, ip(1), NOW + CHALLENGE_TTL_MS + 1, seal), Err(Refusal::Expired));
    }

    #[test]
    fn replayed_nonce() {
        let s = Setup::new("replay", 3);
        let mut d = s.open(5);
        let r = request(&d, b"key A");
        d.claim(&r, ip(1), NOW, seal).unwrap();
        assert_eq!(d.claim(&r, ip(2), NOW + 1, seal), Err(Refusal::Replayed));
        // Also after a restart: the ledger keeps the nonce until it expires.
        let mut d = s.open(5);
        assert_eq!(d.claim(&r, ip(2), NOW + 1, seal), Err(Refusal::Replayed));
        assert_eq!(d.left().unwrap(), 2);
    }

    #[test]
    fn solution_for_another_key() {
        let s = Setup::new("otherkey", 2);
        let mut d = s.open(2);
        let mut r = request(&d, b"key A");
        r.sealing_key = hex::encode(b"key B");
        // A solution for A passes for B only by chance (2^-8 here): find a challenge where it doesn't.
        while pow_ok(&r.challenge.nonce_bytes().unwrap(), b"key B", r.solution, DIFF) {
            r = request(&d, b"key A");
            r.sealing_key = hex::encode(b"key B");
        }
        assert_eq!(d.claim(&r, ip(1), NOW, seal), Err(Refusal::BadSolution));
        assert_eq!(d.left().unwrap(), 2);
    }

    #[test]
    fn per_ip_limit() {
        let s = Setup::new("perip", 4);
        let mut d = s.open(2);
        d.claim(&request(&d, b"k1"), ip(1), NOW, seal).unwrap();
        d.claim(&request(&d, b"k2"), ip(1), NOW, seal).unwrap();
        assert_eq!(d.claim(&request(&d, b"k3"), ip(1), NOW, seal), Err(Refusal::RateLimited));
        d.claim(&request(&d, b"k4"), ip(2), NOW, seal).unwrap();
        assert_eq!(d.left().unwrap(), 1);
        // A day later the address may claim again.
        d.claim(&request_at(&d, b"k5", NOW + PER_IP_WINDOW_MS), ip(1), NOW + PER_IP_WINDOW_MS, seal).unwrap();
    }

    #[test]
    fn hourly_cap() {
        let s = Setup::new("hourly", 4);
        let mut d = s.open_capped(5, 2);
        d.claim(&request(&d, b"k1"), ip(1), NOW, seal).unwrap();
        d.claim(&request(&d, b"k2"), ip(2), NOW + 1, seal).unwrap();
        // A third address within the hour is refused, and nothing is handed out.
        assert_eq!(d.claim(&request(&d, b"k3"), ip(3), NOW + 2, seal), Err(Refusal::Busy));
        assert_eq!(d.left().unwrap(), 2);
        // An hour after the first grant there's room for one more.
        d.claim(&request_at(&d, b"k4", NOW + HOUR_MS), ip(3), NOW + HOUR_MS, seal).unwrap();
        assert_eq!(d.claim(&request_at(&d, b"k5", NOW + HOUR_MS), ip(4), NOW + HOUR_MS, seal), Err(Refusal::Busy));
        // A restart keeps the count (it's in the ledger).
        let mut d = s.open_capped(5, 2);
        assert_eq!(d.claim(&request_at(&d, b"k6", NOW + HOUR_MS), ip(5), NOW + HOUR_MS, seal), Err(Refusal::Busy));
    }

    #[test]
    fn empty_stock() {
        let s = Setup::new("empty", 1);
        let mut d = s.open(5);
        d.claim(&request(&d, b"k1"), ip(1), NOW, seal).unwrap();
        assert_eq!(d.claim(&request(&d, b"k2"), ip(2), NOW, seal), Err(Refusal::Empty));
    }

    #[test]
    fn unusable_key_hands_out_nothing() {
        let s = Setup::new("badkey", 1);
        let mut d = s.open(5);
        assert_eq!(d.claim(&request(&d, b"k1"), ip(1), NOW, |_, _| Err("not ML-KEM".into())), Err(Refusal::BadKey("not ML-KEM".into())));
        assert_eq!(d.left().unwrap(), 1);
    }

    #[test]
    fn restart_does_not_reissue() {
        let s = Setup::new("restart", 2);
        let mut d = s.open(5);
        let first = d.claim(&request(&d, b"k1"), ip(1), NOW, seal).unwrap();
        drop(d);
        // A crash mid-append leaves a cut line: dropped, and appends go on after it.
        let mut f = OpenOptions::new().append(true).open(s.dir.join("ledger.jsonl")).unwrap();
        f.write_all(br#"{"account":"acc"#).unwrap();
        let mut d = s.open(5);
        assert_eq!(d.left().unwrap(), 1);
        let second = d.claim(&request(&d, b"k2"), ip(2), NOW, seal).unwrap();
        assert_ne!(first.account, second.account);
        let mut d = s.open(5);
        assert_eq!(d.claim(&request(&d, b"k3"), ip(3), NOW, seal), Err(Refusal::Empty));
    }
}
