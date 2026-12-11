//! V1 gas-voucher spike (docs/plan/voucher-plan.md, docs/spikes/V1-gas-voucher.md).
//!
//! A voucher is a regular private account shared through a group (GMS + derivation id). The
//! minter funds it, seals the GMS to a recipient's sealing key; the recipient unseals it,
//! registers the account and names it the wallet's private fee payer (`FeeParams.payer`).
//!
//! Secrets (the GMS, the sealing secret key, recovery phrases) only go to mode-600 files; stdout
//! gets ids, balances, hashes and timings.

use std::{os::unix::fs::PermissionsExt as _, path::{Path, PathBuf}, time::Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use bosphorus_client::{Client, Holder, lending::{ClaimConfig, On, parse_market_id}};
use clap::{Parser, Subcommand};
use key_protocol::key_management::{
    group_key_holder::{GroupKeyHolder, SealingPublicKey},
    secret_holders::ViewingSecretKey,
};
use lee::AccountId;
use serde::{Deserialize, Serialize};
use wallet::{
    WalletSequencerClient as _,
    AccountIdentity, ExecutionFailureKind, FeeParams,
    account::{AccountIdWithPrivacy, Label},
    program_facades::{CreditDelivery, native_token_transfer::NativeTokenTransfer},
};

const SEQUENCER: &str = "https://testnet.lez.logos.co";
const FAUCET: &str = "C1bKwgDBAqbprm1feJG61LJeSqFV16DBpts7E3PRJjNC";
const LENDING: &str = "8JZQ6TiRuVbSsHJQq3GiCh7qvtUJoeQ3uc9MTXsu2w8h";

#[derive(Parser)]
struct Args {
    /// Wallet directory (`wallet_config.json`, `storage.json`).
    #[arg(long, global = true)]
    wallet: Option<PathBuf>,
    /// Simulate and print the fee report instead of sending.
    #[arg(long, global = true)]
    dry_run: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// New group + shared account in the minter's wallet, funded from `payer`.
    Mint {
        #[arg(long)]
        payer: AccountId,
        #[arg(long)]
        amount: u128,
        /// Stock record (secret, mode 600).
        #[arg(long)]
        out: PathBuf,
        /// Leave the credit pending and receive it in a second tx (the plan's two-step mint).
        #[arg(long)]
        deferred: bool,
    },
    /// Receive the pending native credits of a shared account in the minter's wallet.
    Receive {
        #[arg(long)]
        account: AccountId,
    },
    /// A fresh app-style wallet with one Private account; phrase to `phrase` (mode 600).
    NewWallet {
        #[arg(long)]
        phrase: PathBuf,
    },
    /// Give the wallet a sealing key; its public half goes to `out` (hex).
    SealingKey {
        #[arg(long)]
        out: PathBuf,
    },
    /// Minter side: seal the stock record's GMS to `key` (hex file), write it to `out` (hex).
    Seal {
        #[arg(long)]
        stock: PathBuf,
        #[arg(long)]
        key: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Recipient side: unseal, insert the group, register the shared account, sync.
    Redeem {
        #[arg(long)]
        sealed: PathBuf,
        /// The handed-out record's public part: derivation id and account (`stock` file).
        #[arg(long)]
        stock: PathBuf,
    },
    /// Starter WBTC claim to `user` (Private), fee paid by `voucher`.
    Claim {
        #[arg(long)]
        user: AccountId,
        #[arg(long)]
        voucher: Option<AccountId>,
        #[arg(long)]
        asset: AccountId,
    },
    /// supply_collateral of `user`'s whole balance of the market's collateral, fee paid by `voucher`.
    Collateral {
        #[arg(long)]
        user: AccountId,
        #[arg(long)]
        voucher: Option<AccountId>,
        #[arg(long)]
        market: String,
    },
    /// `bos tx-report`'s byte scan, for shared accounts too: each account's id, npk and vpk.
    Scan {
        #[arg(long)]
        tx: String,
        ids: Vec<AccountId>,
    },
    /// Sync and print the native (and optionally one token's) balance of each account.
    Balances {
        #[arg(long)]
        token: Option<AccountId>,
        ids: Vec<Holder>,
    },
}

/// One minted voucher. `gms` is secret.
#[derive(Serialize, Deserialize)]
struct Stock {
    group: String,
    gms: GroupKeyHolder,
    derivation_id: String,
    account: String,
    amount: u128,
    mint_txs: Vec<String>,
}

fn write_secret(path: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn read_stock(path: &Path) -> Result<Stock> {
    Ok(serde_json::from_slice(&std::fs::read(path).with_context(|| format!("reading {}", path.display()))?)?)
}

/// Runs a send; a dry run prints its report and ends the command.
fn dry<T>(r: Result<T, ExecutionFailureKind>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(ExecutionFailureKind::DryRun(report)) => {
            println!("{report}");
            Ok(None)
        }
        Err(e) => Err(anyhow!("{e}")),
    }
}

async fn show(client: &Client, holder: Holder, token: Option<AccountId>) -> Result<()> {
    let native = client.native(holder).await?;
    match token {
        Some(t) => println!("{holder}: native {native}, token {}", client.token_balance(t, holder).await?),
        None => println!("{holder}: native {native}"),
    }
    Ok(())
}

fn voucher_pays(client: &mut Client, voucher: Option<AccountId>, dry_run: bool) {
    client.wallet.set_fee_params(FeeParams { payer: voucher.map(AccountIdWithPrivacy::Private), ..FeeParams::default() });
    client.wallet.set_dry_run(dry_run);
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let home = || args.wallet.clone().context("--wallet");
    match args.cmd {
        Cmd::NewWallet { phrase } => {
            let home = home()?;
            let words = bosphorus_client::funds::create_wallet(&home, SEQUENCER, None, None).await?.context("no phrase")?;
            write_secret(&phrase, words.as_bytes())?;
            let mut client = Client::open(&home)?;
            let user = client.new_account(true)?;
            println!("wallet {} synced from {}; user {user}", home.display(), client.synced_block());
        }
        Cmd::SealingKey { out } => {
            let mut client = Client::open(&home()?)?;
            if client.wallet.storage().key_chain().sealing_secret_key().is_some() {
                bail!("the wallet already has a sealing key");
            }
            let (d, r): ([u8; 32], [u8; 32]) = (rand::random(), rand::random());
            let public = lee_core::encryption::ViewingPublicKey::from_seed(&d, &r).to_bytes().to_vec();
            client.wallet.set_sealing_secret_key(ViewingSecretKey::new(d, r));
            client.wallet.store_persistent_data()?;
            std::fs::write(&out, hex::encode(&public))?;
            println!("sealing public key ({} bytes) in {}", public.len(), out.display());
        }
        Cmd::Seal { stock, key, out } => {
            let stock = read_stock(&stock)?;
            let key = SealingPublicKey::from_bytes(hex::decode(std::fs::read_to_string(&key)?.trim())?);
            let sealed = stock.gms.seal_for(&key);
            write_secret(&out, hex::encode(&sealed).as_bytes())?;
            println!("sealed GMS ({} bytes) for voucher Private/{} in {}", sealed.len(), stock.account, out.display());
        }
        Cmd::Mint { payer, amount, out, deferred } => {
            let mut client = Client::open(&home()?)?;
            let label = format!("voucher-{}", hex::encode(rand::random::<[u8; 4]>()));
            let derivation_id: [u8; 32] = rand::random();
            let holder = GroupKeyHolder::new();
            client.wallet.insert_group_key_holder(Label::from(label.as_str()), holder.clone(), true);
            client.wallet.store_persistent_data()?;
            let started = Instant::now();
            let info = client.wallet.create_shared_regular_account(Label::from(label.as_str()), derivation_id).await?;
            let account = info.account_id;
            println!("group {label}: shared account Private/{account} (registered in {:.1} s)", started.elapsed().as_secs_f64());
            let mut stock = Stock { group: label, gms: holder, derivation_id: hex::encode(derivation_id), account: account.to_string(), amount, mint_txs: vec![] };
            write_secret(&out, &serde_json::to_vec_pretty(&stock)?)?;
            show(&client, Holder::Public(payer), None).await?;
            client.wallet.set_fee_params(FeeParams { payer: Some(AccountIdWithPrivacy::Public(payer)), ..FeeParams::default() });
            client.wallet.set_dry_run(args.dry_run);
            let recipient = client.wallet.resolve_private_account(account).context("shared account not resolvable")?;
            let delivery = if deferred { CreditDelivery::DeferredPrivate } else { CreditDelivery::Automatic };
            let started = Instant::now();
            let sent = NativeTokenTransfer(&client.wallet).transfer(AccountIdentity::Public(payer), recipient, amount, delivery).await;
            let Some((hash, _)) = dry(sent)? else { return Ok(()) };
            println!("mint tx {hash} proved and sent in {:.1} s", started.elapsed().as_secs_f64());
            let (_, block) = client.wallet.poll_transaction(hash).await?;
            let receipt = client.wallet.client_owned().get_transaction_receipt(hash).await?;
            println!("included in block {block}; receipt {receipt:?}");
            stock.mint_txs.push(hash.to_string());
            write_secret(&out, &serde_json::to_vec_pretty(&stock)?)?;
            client.sync_to(block).await?;
            client.wallet.store_persistent_data()?;
            show(&client, Holder::Public(payer), None).await?;
            show(&client, Holder::Private(account), None).await?;
        }
        Cmd::Receive { account } => {
            let mut client = Client::open(&home()?)?;
            client.wallet.set_dry_run(args.dry_run);
            let pending: Vec<_> = client.wallet.owned_pending_messages().await?.into_iter().filter(|m| m.recipient.account_id() == account).collect();
            println!("{} pending message(s) for Private/{account}: {:?}", pending.len(), pending.iter().map(|m| (m.position, m.native_credit())).collect::<Vec<_>>());
            let message = pending.into_iter().next().context("nothing pending")?;
            let started = Instant::now();
            let Some((hash, _)) = dry(client.wallet.receive_pending_message(message).await)? else { return Ok(()) };
            println!("receive tx {hash} proved and sent in {:.1} s", started.elapsed().as_secs_f64());
            let (_, block) = client.wallet.poll_transaction(hash).await?;
            let receipt = client.wallet.client_owned().get_transaction_receipt(hash).await?;
            println!("included in block {block}; receipt {receipt:?}");
            client.sync_to(block).await?;
            client.wallet.store_persistent_data()?;
            show(&client, Holder::Private(account), None).await?;
        }
        Cmd::Redeem { sealed, stock } => {
            let stock = read_stock(&stock)?;
            let derivation_id: [u8; 32] = hex::decode(&stock.derivation_id)?.try_into().map_err(|_| anyhow!("derivation id: 32 bytes"))?;
            let mut client = Client::open(&home()?)?;
            let key = client.wallet.storage().key_chain().sealing_secret_key().context("no sealing key")?.clone();
            let holder = GroupKeyHolder::unseal(&hex::decode(std::fs::read_to_string(&sealed)?.trim())?, &key).map_err(|e| anyhow!("unseal: {e:?}"))?;
            let label = Label::from("voucher");
            client.wallet.insert_group_key_holder(label.clone(), holder, false);
            client.wallet.store_persistent_data()?;
            let started = Instant::now();
            let info = client.wallet.create_shared_regular_account(label, derivation_id).await?;
            println!("registered Private/{} in {:.1} s (expected {})", info.account_id, started.elapsed().as_secs_f64(), stock.account);
            let started = Instant::now();
            let block = client.sync().await?;
            println!("synced to {block} in {:.1} s", started.elapsed().as_secs_f64());
            show(&client, Holder::Private(info.account_id), None).await?;
        }
        Cmd::Claim { user, voucher, asset } => {
            let mut client = Client::open(&home()?)?;
            client.sync().await?;
            show(&client, Holder::Private(user), Some(asset)).await?;
            if let Some(v) = voucher {
                show(&client, Holder::Private(v), None).await?;
            }
            voucher_pays(&mut client, voucher, args.dry_run);
            let faucet: AccountId = FAUCET.parse().map_err(|e| anyhow!("{e:?}"))?;
            let started = Instant::now();
            match client.faucet_claim(faucet, asset, Holder::Private(user), Holder::Private(user), None).await {
                Ok(hash) => println!("claim tx {hash} done in {:.1} s", started.elapsed().as_secs_f64()),
                Err(e) if args.dry_run => println!("{e}"),
                Err(e) => return Err(e),
            }
            show(&client, Holder::Private(user), Some(asset)).await?;
            if let Some(v) = voucher {
                show(&client, Holder::Private(v), None).await?;
            }
        }
        Cmd::Collateral { user, voucher, market } => {
            let mut client = Client::open(&home()?)?;
            client.sync().await?;
            let lending: AccountId = LENDING.parse().map_err(|e| anyhow!("{e:?}"))?;
            let market = parse_market_id(&market)?;
            let coll = client.market(lending, &market).await?.params.collateral_asset;
            let assets = client.token_balance(coll, Holder::Private(user)).await?;
            show(&client, Holder::Private(user), Some(coll)).await?;
            if let Some(v) = voucher {
                show(&client, Holder::Private(v), None).await?;
            }
            voucher_pays(&mut client, voucher, args.dry_run);
            let on = On { lending, market, claims: ClaimConfig::private(), payer: None };
            let owner = client.owner(Holder::Private(user), &market, 0)?;
            let position = on.position(&owner);
            let started = Instant::now();
            match client.supply_collateral(&on, Holder::Private(user), position, assets).await {
                Ok(()) => println!("supply_collateral {assets} to position {position} done in {:.1} s", started.elapsed().as_secs_f64()),
                Err(e) if args.dry_run => println!("{e}"),
                Err(e) => return Err(e),
            }
            show(&client, Holder::Private(user), Some(coll)).await?;
            if let Some(v) = voucher {
                show(&client, Holder::Private(v), None).await?;
            }
            println!("position {position}: {:?}", client.position(lending, position).await?);
        }
        Cmd::Scan { tx, ids } => {
            let client = Client::open(&home()?)?;
            let hash = tx.parse().map_err(|e| anyhow!("bad tx hash: {e:?}"))?;
            let (tx, block) = client.wallet.get_transaction(hash).await?.context("tx not found")?;
            let bytes = borsh::to_vec(&tx)?;
            println!("tx {hash}: block {block}, {} bytes", bytes.len());
            let contains = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
            for id in ids {
                let identity = client.wallet.resolve_private_account(id).context("not a private account of this wallet")?;
                let managed = client.wallet.storage().key_chain().managed_private_account(id).context("no keys")?;
                let npk = managed.keys.generate_nullifier_public_key();
                let vpk = managed.vpk.to_bytes();
                let kind = if matches!(identity, AccountIdentity::PrivateShared { .. }) { "shared" } else { "owned" };
                for (what, needle) in [("account id", id.as_ref().to_vec()), ("npk", npk.0.to_vec()), ("vpk[..32]", vpk[..32].to_vec())] {
                    println!("  {kind} {id} {what}: {}", if contains(&needle) { "FOUND" } else { "absent" });
                }
            }
        }
        Cmd::Balances { token, ids } => {
            let mut client = Client::open(&home()?)?;
            client.sync().await?;
            for id in ids {
                show(&client, id, token).await?;
            }
        }
    }
    Ok(())
}
