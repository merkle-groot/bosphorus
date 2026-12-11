//! Gas vouchers (docs/plan/voucher-plan.md, docs/spikes/V1-gas-voucher.md): a shared private
//! account funded in advance, handed to a new wallet as its GMS sealed to the wallet's sealing key,
//! which then names it as the payer of its private fees.
//!
//! - Minting ([`Client::voucher_mint`]): one tx from a public payer, then the group leaves the
//!   minter's wallet once the caller has saved the stock record.
//! - Redeeming ([`request`], then [`Client::voucher_register`]; or both in [`Client::voucher_redeem`]):
//!   challenge, proof of work, unseal, register from the mint block, sync.
//! - Paying ([`Client::voucher_pays`]): the voucher pays while its note covers a private op's fee
//!   at the head, with [`FEE_MARGIN_PERCENT`] to spare.
//!
//! The GMS never leaves this module except in the stock record the minting caller saves.

use std::{sync::atomic::AtomicBool, time::Instant};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use bosphorus_voucher::{Challenge, ErrorBody, StockRecord, VoucherRequest, VoucherResponse};
use common::HashType;
use key_protocol::key_management::{
    group_key_holder::{GroupKeyHolder, SealingPublicKey},
    secret_holders::ViewingSecretKey,
};
use lee::AccountId;
use lee_core::encryption::ViewingPublicKey;
use wallet::{
    AccountIdentity, FeeParams,
    account::{AccountIdWithPrivacy, Label},
    program_facades::{CreditDelivery, native_token_transfer::NativeTokenTransfer},
};

use crate::{Client, Holder, Rejected, now_ms, send_error};

pub use bosphorus_voucher as protocol;

/// The serialized size of the largest onboarding op, a borrow (E13: 5,765,336 charged at base
/// fees 8/8, i.e. 310,903 bytes past the 409,764 verification gas). Its reserve at the headroom is
/// ≈9.37M at the floor.
pub const PRIVATE_OP_BYTES: u64 = 311_000;

/// How far above a borrow's fee at the head the voucher's note must be for it to pay, in percent.
/// The wallet reserves a note short of the headroom reserve whole, and refuses only a note below
/// the fee at the head. Between the quote and admission a full block can raise both base fees by
/// at most 1/8 (`next_base_fee`'s clamp; 8 → 9 at the floor), so 15% covers one such block during
/// the ~70 s proof; past that the sequencer answers `PrivateFeeBelowHead`, the wallet prices
/// again and proves again, and a note then short of the fee is refused before anything is sent.
pub const FEE_MARGIN_PERCENT: u128 = 115;

/// Threads [`request`] solves the proof of work on.
pub const SOLVE_THREADS: u64 = 4;

/// A minted voucher: its stock record (secret: it holds the GMS) and the mint tx.
pub struct Minted {
    pub record: StockRecord,
    pub hash: HashType,
    pub proving_ms: Option<u64>,
    pub fee: u128,
}

/// What [`Client::voucher_redeem`] did, with its timings.
pub struct Redeemed {
    pub account: AccountId,
    /// The voucher's note after the sync.
    pub native: u128,
    pub mint_block: u64,
    pub solve_ms: u64,
    pub register_ms: u64,
    pub sync_ms: u64,
}

/// The voucher server said no: `code` is its [`ErrorBody`]'s (`empty`, `rate_limited`, `busy`,
/// `expired`, …), or `http_<status>` if it answered without one.
#[derive(Debug)]
pub struct ServerRefused {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for ServerRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "voucher server: {} ({})", self.message, self.code)
    }
}

impl std::error::Error for ServerRefused {}

/// The voucher server couldn't be reached, or its answer didn't arrive whole.
#[derive(Debug)]
pub struct Unreachable(pub String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "can't reach the voucher server: {}", self.0)
    }
}

impl std::error::Error for Unreachable {}

fn unreachable(e: reqwest::Error) -> anyhow::Error {
    anyhow::Error::new(Unreachable(format!("{e:#}")))
}

fn base(url: &str) -> &str {
    url.trim_end_matches('/')
}

async fn refusal(response: reqwest::Response) -> anyhow::Error {
    let status = response.status();
    let refused = match response.json::<ErrorBody>().await {
        Ok(body) => ServerRefused { code: body.error, message: body.message },
        Err(_) => ServerRefused { code: format!("http_{}", status.as_u16()), message: format!("HTTP {status}") },
    };
    anyhow::Error::new(refused)
}

/// The voucher server's stock left (`GET /stock`).
pub async fn stock_left(url: &str) -> Result<usize> {
    let response = reqwest::get(format!("{}/stock", base(url))).await.map_err(unreachable)?;
    if !response.status().is_success() {
        return Err(refusal(response).await);
    }
    Ok(response.json::<protocol::StockLeft>().await.map_err(unreachable)?.left)
}

/// Asks the server at `url` for a voucher sealed to `sealing_key`: fetches a challenge, solves its
/// proof of work for that key, posts it. Needs no wallet (an app can do this without holding
/// one). Returns the answer and the solving time in ms.
pub async fn request(url: &str, sealing_key: &[u8]) -> Result<(VoucherResponse, u64)> {
    let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build()?;
    let response = http.get(format!("{}/challenge", base(url))).send().await.map_err(unreachable)?;
    if !response.status().is_success() {
        return Err(refusal(response).await);
    }
    let challenge: Challenge = response.json().await.map_err(unreachable)?;
    let nonce = challenge.nonce_bytes().context("the challenge's nonce isn't hex")?;
    let key = sealing_key.to_vec();
    let difficulty = challenge.difficulty;
    let started = Instant::now();
    let solution = tokio::task::spawn_blocking(move || bosphorus_voucher::solve_on(&nonce, &key, difficulty, SOLVE_THREADS, &AtomicBool::new(false)))
        .await?
        .context("no solution")?;
    let solve_ms = started.elapsed().as_millis() as u64;
    let body = VoucherRequest { challenge, sealing_key: hex::encode(sealing_key), solution };
    let response = http.post(format!("{}/voucher", base(url))).json(&body).send().await.map_err(unreachable)?;
    if !response.status().is_success() {
        return Err(refusal(response).await);
    }
    Ok((response.json().await.map_err(unreachable)?, solve_ms))
}

/// Server side: `record`'s GMS sealed to `sealing_key` (`GroupKeyHolder::seal_for`). An error
/// means the key isn't a usable ML-KEM-768 key.
pub fn seal(record: &StockRecord, sealing_key: &[u8]) -> Result<Vec<u8>, String> {
    let gms: [u8; 32] = hex::decode(&record.gms).ok().and_then(|g| g.try_into().ok()).ok_or("the stock record's GMS isn't 32 bytes of hex")?;
    ViewingPublicKey::from_bytes(sealing_key.to_vec()).map_err(|e| format!("{e}"))?;
    let key = SealingPublicKey::from_bytes(sealing_key.to_vec());
    // `seal_for` panics on a key of the right length that doesn't decode.
    std::panic::catch_unwind(|| GroupKeyHolder::from_gms(gms).seal_for(&key)).map_err(|_| "not an ML-KEM-768 encapsulation key".to_string())
}

fn derivation_id(hex_id: &str) -> Result<[u8; 32]> {
    hex::decode(hex_id).ok().and_then(|d| d.try_into().ok()).context("derivation id: 32 bytes of hex")
}

impl Client {
    /// The wallet's sealing public key (1,184 bytes), made and saved first if it has none.
    pub fn sealing_key(&mut self) -> Result<Vec<u8>> {
        if let Some(secret) = self.wallet.storage().key_chain().sealing_secret_key() {
            return Ok(ViewingPublicKey::from_seed(&secret.d, &secret.z).to_bytes().to_vec());
        }
        let (d, z): ([u8; 32], [u8; 32]) = (rand::random(), rand::random());
        self.wallet.set_sealing_secret_key(ViewingSecretKey::new(d, z));
        self.wallet.store_persistent_data()?;
        Ok(ViewingPublicKey::from_seed(&d, &z).to_bytes().to_vec())
    }

    /// Mints one voucher: a new group and shared account in this wallet, and one private tx in
    /// which public `payer` sends it `amount` (the account is the tx's own, so its note holds the
    /// amount at once). Then `save` gets the stock record, and once it returns Ok the group leaves
    /// this wallet, which can then neither follow nor spend the voucher.
    ///
    /// If the tx may have landed but something after it failed, the group stays (the error names
    /// it), so the GMS isn't lost. Proves here: build with the `prove` feature for the GPU.
    pub async fn voucher_mint(&mut self, payer: AccountId, amount: u128, save: impl FnOnce(&StockRecord) -> Result<()>) -> Result<Minted> {
        let label = Label::from(format!("voucher-{}", hex::encode(rand::random::<[u8; 4]>())).as_str());
        let derivation_id: [u8; 32] = rand::random();
        let holder = GroupKeyHolder::new();
        self.wallet.insert_group_key_holder(label.clone(), holder.clone(), true);
        // A new account: nothing to scan before the next block this wallet syncs.
        let from = self.synced_block() + 1;
        let account = match self.wallet.create_shared_regular_account_from(label.clone(), derivation_id, from).await {
            Ok(info) => info.account_id,
            Err(e) => {
                self.wallet.remove_group_key_holder(&label);
                self.wallet.store_persistent_data()?;
                return Err(e.context("registering the voucher account"));
            }
        };
        let forget = |client: &mut Self| -> Result<()> {
            client.wallet.remove_group_key_holder(&label);
            client.wallet.store_persistent_data()
        };
        // The public payer pays, so a funded private account of this wallet never does.
        self.wallet.set_fee_params(FeeParams { payer: Some(AccountIdWithPrivacy::Public(payer)), ..FeeParams::default() });
        let recipient = self.wallet.resolve_private_account(account).context("the voucher account doesn't resolve")?;
        let submitted = now_ms()?;
        let started = Instant::now();
        self.wallet.take_declared_fee();
        let sent = NativeTokenTransfer(&self.wallet).transfer(AccountIdentity::Public(payer), recipient, amount, CreditDelivery::Automatic).await;
        self.wallet.set_fee_params(FeeParams::default());
        let hash = match sent.map_err(send_error) {
            Ok((hash, _)) => hash,
            // Refused or never sent: no funds moved.
            Err(e) if e.is::<Rejected>() || self.wallet.take_declared_fee().is_none() => {
                forget(self)?;
                return Err(e.context("minting"));
            }
            Err(e) => return Err(e.context(format!("the mint tx may have been sent: group {label} stays in this wallet"))),
        };
        let proving_ms = Some(started.elapsed().as_millis() as u64);
        eprintln!("mint tx {hash} proved and sent in {:.1} s", started.elapsed().as_secs_f64());
        let kept = |e: anyhow::Error| e.context(format!("mint tx {hash}: group {label} stays in this wallet"));
        let (_, block, receipt) = self.land_tx(hash).await.map_err(kept)?;
        let fee = receipt.fee.fee_base + u128::from(receipt.fee.tip);
        self.measure("voucher.mint", "private", hash, submitted, proving_ms, block, Some(fee)).await;
        self.sync_to(block).await.map_err(kept)?;
        let note = self.native(Holder::Private(account)).await.map_err(kept)?;
        ensure!(note == amount, "mint tx {hash}: the voucher's note holds {note}, not {amount}; group {label} stays in this wallet");
        let record = StockRecord { gms: hex::encode(holder.dangerous_raw_gms()), derivation_id: hex::encode(derivation_id), account: account.to_string(), amount, mint_block: block };
        save(&record).map_err(|e| e.context(format!("saving the stock record: group {label} stays in this wallet")))?;
        forget(self)?;
        Ok(Minted { record, hash, proving_ms, fee })
    }

    /// Registers a voucher the server handed out: unseals its GMS with this wallet's sealing key,
    /// adds the group and the shared account, scanning only from the mint block (no rewind of the
    /// wallet's history). Doesn't sync past the wallet's cursor: call [`Self::sync`] next.
    pub async fn voucher_register(&mut self, voucher: &VoucherResponse) -> Result<AccountId> {
        let secret = self.wallet.storage().key_chain().sealing_secret_key().context("this wallet has no sealing key")?.clone();
        let sealed = hex::decode(&voucher.sealed_gms).context("sealed GMS: hex")?;
        let holder = GroupKeyHolder::unseal(&sealed, &secret).map_err(|e| anyhow!("unsealing the voucher: {e:?}"))?;
        let derivation_id = derivation_id(&voucher.derivation_id)?;
        let expected: AccountId = voucher.account.parse().map_err(|e| anyhow!("voucher account {}: {e:?}", voucher.account))?;
        let keys = holder.derive_regular_shared_account_keys(&derivation_id);
        ensure!(AccountId::from((&keys.generate_nullifier_public_key(), &keys.generate_viewing_public_key())) == expected, "the voucher's keys don't derive its account");
        let label = Label::from(format!("voucher-{}", &voucher.account[..8.min(voucher.account.len())]).as_str());
        if self.wallet.storage().key_chain().group_key_holder(&label).is_some() {
            bail!("this wallet already holds voucher {}", voucher.account);
        }
        self.wallet.insert_group_key_holder(label.clone(), holder, false);
        match self.wallet.create_shared_regular_account_from(label.clone(), derivation_id, voucher.mint_block).await {
            Ok(info) => Ok(info.account_id),
            Err(e) => {
                self.wallet.remove_group_key_holder(&label);
                self.wallet.store_persistent_data()?;
                Err(e.context("registering the voucher"))
            }
        }
    }

    /// The whole client flow: sealing key, challenge, proof of work, unseal, register from the
    /// mint block, sync to the tip.
    pub async fn voucher_redeem(&mut self, url: &str) -> Result<Redeemed> {
        let key = self.sealing_key()?;
        let (voucher, solve_ms) = request(url, &key).await?;
        let started = Instant::now();
        let account = self.voucher_register(&voucher).await?;
        let register_ms = started.elapsed().as_millis() as u64;
        let started = Instant::now();
        self.sync().await?;
        let sync_ms = started.elapsed().as_millis() as u64;
        let native = self.native(Holder::Private(account)).await?;
        Ok(Redeemed { account, native, mint_block: voucher.mint_block, solve_ms, register_ms, sync_ms })
    }

    /// The reserve a private op takes from its payer at the current base fees (the largest
    /// onboarding op's, [`PRIVATE_OP_BYTES`]): ≈9.37M at the floor.
    pub async fn private_op_reserve(&self) -> Result<u128> {
        self.wallet.private_headroom_reserve(0, PRIVATE_OP_BYTES).await
    }

    /// A private op's fee at the current base fees (the largest onboarding op's,
    /// [`PRIVATE_OP_BYTES`]): ≈5.77M at the floor. A payer's note below it can't pay.
    pub async fn private_op_fee(&self) -> Result<u128> {
        self.wallet.private_fee_at_head(0, PRIVATE_OP_BYTES).await
    }

    /// The note the voucher must hold to pay: [`Self::private_op_fee`] plus
    /// [`FEE_MARGIN_PERCENT`] (≈6.63M at the floor).
    pub async fn voucher_threshold(&self) -> Result<u128> {
        Ok((self.private_op_fee().await? * FEE_MARGIN_PERCENT).div_ceil(100))
    }

    /// Names `voucher` the payer of every fee while its note (pending refunds don't count: a
    /// private op's public part can fail) is at least [`Self::voucher_threshold`]; else, or with
    /// `None`, back to the wallet's own choice. Returns whether the voucher pays.
    pub async fn voucher_pays(&mut self, voucher: Option<AccountId>) -> Result<bool> {
        let pays = match voucher {
            Some(v) => self.native(Holder::Private(v)).await? >= self.voucher_threshold().await?,
            None => false,
        };
        let payer = voucher.filter(|_| pays).map(AccountIdWithPrivacy::Private);
        self.wallet.set_fee_params(FeeParams { payer, ..FeeParams::default() });
        Ok(pays)
    }
}
