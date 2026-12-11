//! `bos voucher`: gas vouchers (docs/plan/voucher-plan.md). `mint` proves on this machine (build
//! with `--features prove` for the GPU); `serve` and `stock` need no wallet and never touch the
//! chain; `redeem` is the app's flow, for testing a server.

use std::{
    net::{IpAddr, SocketAddr},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};

use anyhow::{Context as _, Result, bail};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bosphorus_client::{Client, Holder, now_ms, voucher};
use bosphorus_voucher::{DEFAULT_DIFFICULTY, DEFAULT_PER_HOUR, DEFAULT_PER_IP, Dispenser, Refusal, StockLeft, VoucherRequest};
use clap::Subcommand;

const TESTNET: &str = "https://testnet.lez.logos.co";

#[derive(Subcommand)]
pub enum VoucherCmd {
    /// Mint vouchers one at a time from a public payer and append their records to `--out`
    /// (secret: each holds a GMS; mode 600). The wallet keeps no group afterwards.
    Mint {
        #[arg(long, default_value_t = 1)]
        count: u32,
        #[arg(long, default_value_t = 40_000_000)]
        amount: u128,
        #[arg(long)]
        payer: Holder,
        #[arg(long)]
        out: PathBuf,
    },
    /// The voucher server. Env: `VOUCHER_HMAC_KEY` (hex, ≥ 32 bytes; required),
    /// `VOUCHER_DIFFICULTY` (leading zero bits), `VOUCHER_PER_IP` (vouchers per address per 24 h),
    /// `VOUCHER_PER_HOUR` (vouchers for everyone per sliding hour).
    Serve {
        #[arg(long)]
        stock: PathBuf,
        #[arg(long)]
        ledger: PathBuf,
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: SocketAddr,
    },
    /// Minted, handed out and left.
    Stock {
        #[arg(long)]
        stock: PathBuf,
        #[arg(long)]
        ledger: PathBuf,
    },
    /// The app's flow into the wallet at `LEE_WALLET_HOME_DIR` (created if missing, its recovery
    /// phrase in `recovery-phrase` there, mode 600): sealing key, challenge, proof of work,
    /// unseal, register from the mint block, sync.
    Redeem {
        #[arg(long)]
        url: String,
        /// For a new wallet.
        #[arg(long, default_value = TESTNET)]
        sequencer: String,
    },
    /// Whether `voucher` (a shared account of the wallet at `LEE_WALLET_HOME_DIR`) would pay the
    /// next private fee: its note against a private op's fee at the current base fees, with a margin.
    Payer {
        #[arg(long)]
        voucher: Holder,
    },
}

pub async fn run(cmd: VoucherCmd) -> Result<()> {
    match cmd {
        VoucherCmd::Mint { count, amount, payer, out } => mint(count, amount, payer, &out).await,
        VoucherCmd::Serve { stock, ledger, bind } => serve(stock, ledger, bind).await,
        VoucherCmd::Stock { stock, ledger } => {
            // Read-only: the server may be appending.
            let handed: std::collections::HashSet<_> = bosphorus_voucher::read_ledger(&ledger)?.into_iter().map(|r| r.account).collect();
            let stock = bosphorus_voucher::read_stock(&stock)?;
            let left = stock.iter().filter(|r| !handed.contains(&r.account)).count();
            println!("minted {}, handed out {}, left {left}", stock.len(), handed.len());
            Ok(())
        }
        VoucherCmd::Redeem { url, sequencer } => redeem(&url, &sequencer).await,
        VoucherCmd::Payer { voucher } => {
            let mut client = Client::from_env().context("opening the wallet (is LEE_WALLET_HOME_DIR set?)")?;
            client.sync().await?;
            let note = client.native(voucher).await?;
            let (fee, needs) = (client.private_op_fee().await?, client.voucher_threshold().await?);
            let pays = client.voucher_pays(Some(voucher.id())).await?;
            println!("{voucher}: note {note}, private op fee {fee}, pays from {needs}: {}", if pays { "pays" } else { "doesn't pay (the wallet picks)" });
            Ok(())
        }
    }
}

async fn mint(count: u32, amount: u128, payer: Holder, out: &Path) -> Result<()> {
    let Holder::Public(payer) = payer else { bail!("--payer: a public account") };
    let (_, gpu) = bosphorus_client::proving::info();
    if !gpu && std::env::var_os("RISC0_DEV_MODE").is_none() {
        bail!("no GPU prover in this build (a CPU proof takes 7–12 min): build bos with `--features prove`");
    }
    if out.exists() {
        std::fs::set_permissions(out, std::fs::Permissions::from_mode(0o600))?;
    }
    let mut client = Client::from_env().context("opening the wallet (is LEE_WALLET_HOME_DIR set?)")?;
    for i in 1..=count {
        let before = client.native_balance(payer).await?;
        let started = Instant::now();
        let minted = client.voucher_mint(payer, amount, |record| Ok(bosphorus_voucher::append_line(out, record)?)).await?;
        let after = client.native_balance(payer).await?;
        println!(
            "voucher {i}/{count}: Private/{} holds {amount}, mint tx {} in block {}, fee {}, proof {:.1} s, wall {:.1} s; payer {before} -> {after}",
            minted.record.account,
            minted.hash,
            minted.record.mint_block,
            minted.fee,
            minted.proving_ms.unwrap_or(0) as f64 / 1000.0,
            started.elapsed().as_secs_f64(),
        );
    }
    println!("records appended to {}", out.display());
    Ok(())
}

struct Server {
    dispenser: Mutex<Dispenser>,
}

type Shared = State<Arc<Server>>;

fn env_or<T: std::str::FromStr>(name: &str, default: T) -> Result<T> {
    match std::env::var(name) {
        Ok(v) => v.trim().parse().map_err(|_| anyhow::anyhow!("{name}: bad value")),
        Err(_) => Ok(default),
    }
}

async fn serve(stock: PathBuf, ledger: PathBuf, bind: SocketAddr) -> Result<()> {
    let key = hex::decode(std::env::var("VOUCHER_HMAC_KEY").context("VOUCHER_HMAC_KEY is not set")?.trim()).context("VOUCHER_HMAC_KEY: hex")?;
    anyhow::ensure!(key.len() >= 32, "VOUCHER_HMAC_KEY: at least 32 bytes");
    let difficulty = env_or("VOUCHER_DIFFICULTY", DEFAULT_DIFFICULTY)?;
    let per_ip = env_or("VOUCHER_PER_IP", DEFAULT_PER_IP)?;
    let per_hour = env_or("VOUCHER_PER_HOUR", DEFAULT_PER_HOUR)?;
    let dispenser = Dispenser::open(key, difficulty, per_ip, per_hour, stock.clone(), ledger.clone()).with_context(|| format!("opening {} and {}", stock.display(), ledger.display()))?;
    eprintln!("voucher server on {bind}: {} left, difficulty {difficulty}, {per_ip} per address per 24 h, {per_hour} per hour in all", dispenser.left()?);
    let state = Arc::new(Server { dispenser: Mutex::new(dispenser) });
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/challenge", get(challenge))
        .route("/stock", get(stock_left))
        .route("/voucher", post(claim))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(bind).await?;
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

fn refuse(r: &Refusal) -> Response {
    let status = StatusCode::from_u16(r.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(r.body())).into_response()
}

fn now() -> u64 {
    now_ms().unwrap_or(0)
}

async fn challenge(State(s): Shared) -> Response {
    let c = s.dispenser.lock().expect("not poisoned").challenge(now());
    Json(c).into_response()
}

async fn stock_left(State(s): Shared) -> Response {
    match s.dispenser.lock().expect("not poisoned").left() {
        Ok(left) => Json(StockLeft { left }).into_response(),
        Err(e) => refuse(&Refusal::Io(e.to_string())),
    }
}

/// The client's address: the peer's, or behind the local proxy (Caddy) the last
/// `X-Forwarded-For` entry, the one the proxy added.
fn client_ip(peer: SocketAddr, headers: &HeaderMap) -> IpAddr {
    if peer.ip().is_loopback()
        && let Some(forwarded) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
        && let Some(ip) = forwarded.rsplit(',').next().and_then(|v| v.trim().parse().ok())
    {
        return ip;
    }
    peer.ip()
}

async fn claim(State(s): Shared, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, body: Bytes) -> Response {
    let request: VoucherRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return refuse(&Refusal::BadRequest(e.to_string())),
    };
    let ip = client_ip(peer, &headers);
    let result = s.dispenser.lock().expect("not poisoned").claim(&request, ip, now(), voucher::seal);
    match result {
        Ok(granted) => {
            eprintln!("{} granted Private/{}", now(), granted.account);
            Json(granted).into_response()
        }
        Err(r) => {
            eprintln!("{} refused: {}", now(), r.code());
            refuse(&r)
        }
    }
}

async fn redeem(url: &str, sequencer: &str) -> Result<()> {
    let home = PathBuf::from(std::env::var_os("LEE_WALLET_HOME_DIR").context("LEE_WALLET_HOME_DIR is not set")?);
    if !home.join("storage.json").exists() {
        let phrase = bosphorus_client::funds::create_wallet(&home, sequencer, None, None).await?.context("no recovery phrase")?;
        let path = home.join("recovery-phrase");
        std::fs::write(&path, phrase.as_bytes())?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        println!("new wallet in {} (recovery phrase in {})", home.display(), path.display());
    }
    let mut client = Client::open(&home)?;
    println!("wallet synced to block {}; voucher stock at {url}: {}", client.synced_block(), voucher::stock_left(url).await?);
    let r = client.voucher_redeem(url).await?;
    println!(
        "voucher Private/{} (minted in block {}): note {}; solved in {:.1} s, registered in {:.1} s, synced in {:.1} s (to block {})",
        r.account,
        r.mint_block,
        r.native,
        r.solve_ms as f64 / 1000.0,
        r.register_ms as f64 / 1000.0,
        r.sync_ms as f64 / 1000.0,
        client.synced_block(),
    );
    Ok(())
}
