//! The faucet (onboarding): test tokens and gas. A public claimer sends a public claim; a private
//! one proves a private claim, whose fee its private account pays (LEZ v0.4 charges private txs).

use anyhow::{Context as _, Result, bail};
use bosphorus_faucet::{Config as FaucetConfig, Drop, Message, Record, config_id, config_seed, custody_id, is_native, mint_seed};
use common::HashType;
use lee::AccountId;

pub use bosphorus_faucet::Config;
pub use bosphorus_methods::FAUCET_ELF;

use crate::{Client, Holder, PUBLISH_LAG_MS, TOKEN_ELF, Tx, funds::TransferSent, now_ms};

/// How far ahead a private claim's `t` goes. The faucet takes a claim only within
/// `[t, t + CLAIM_WINDOW_MS)` (10 min), which a CPU proof outlasts (11 and 15 min on the M1,
/// 2026-11-04): on a CPU the window opens 7 min after the proof starts and closes at 17. On a GPU
/// or in dev mode a claim lands within seconds to a minute of `t`. Unchanged program: `t` is the
/// client's. Sturdier, later: hold a proof that's early until `t` (the wallet's send hook).
pub const CPU_CLAIM_LEAD_MS: u64 = 7 * 60 * 1000;

fn private_claim_lead_ms() -> u64 {
    let dev = std::env::var("RISC0_DEV_MODE").is_ok_and(|v| !v.is_empty() && v != "0" && v.to_lowercase() != "false");
    if dev || crate::proving::info().1 { 0 } else { CPU_CLAIM_LEAD_MS }
}

impl Client {
    pub async fn faucet_config(&self, faucet: AccountId) -> Result<FaucetConfig> {
        let state = self.actor_state(Holder::Public(config_id(&faucet)), faucet).await?;
        borsh::from_slice(&state).with_context(|| format!("faucet {faucet} isn't initialised"))
    }

    /// The claimer's record: on chain for a public account, from the wallet's notes for a private one.
    pub async fn faucet_record(&self, faucet: AccountId, claimer: Holder) -> Result<Record> {
        let state = self.actor_state(claimer, faucet).await?;
        if state.is_empty() {
            return Ok(Record::default());
        }
        borsh::from_slice(&state).context("not a faucet record")
    }

    /// `Init`, signed by the faucet's own header key (held by this wallet if it deployed it).
    pub async fn faucet_init(&self, faucet: AccountId, drops: Vec<Drop>, cooldown_ms: u64, payer: AccountId) -> Result<()> {
        let mut tx = Tx::root(Holder::Public(faucet), faucet);
        tx.pda(faucet, config_seed(), faucet).program(faucet, FAUCET_ELF);
        self.send_tx("faucet.init", &tx, Message::Init { drops: drops.clone(), cooldown_ms }, Some(payer)).await?;
        let config = self.faucet_config(faucet).await?;
        anyhow::ensure!(config.drops == drops && config.cooldown_ms == cooldown_ms, "init didn't apply: {config:?}");
        Ok(())
    }

    /// A claim's tx: the claimer's record as root, the config, the payout's accounts. Returns it
    /// with the address to pay.
    fn claim_tx(faucet: AccountId, asset: AccountId, claimer: Holder, to: Holder) -> (Tx, AccountId) {
        let mut tx = Tx::root(claimer, faucet);
        tx.read(config_id(&faucet), faucet).program(faucet, FAUCET_ELF);
        if is_native(&asset) {
            tx.read(custody_id(&faucet), asset);
        } else {
            tx.pda(faucet, mint_seed(), asset).read(bosphorus_token::config_id(&asset), asset).program(asset, TOKEN_ELF);
        }
        let to = tx.pay_to(to, asset);
        (tx, to)
    }

    /// Sends a claim of `asset`'s drop for `claimer`, paid to `to`. A public claimer sends a
    /// public tx, its fee paid by `payer` (default: the claimer); a private one proves a private tx
    /// whose fee its private account pays. Errors before sending if the cooldown hasn't passed.
    pub async fn send_faucet_claim(&self, faucet: AccountId, asset: AccountId, claimer: Holder, to: Holder, payer: Option<AccountId>) -> Result<TransferSent> {
        let config = self.faucet_config(faucet).await?;
        let amount = config.drop_of(&asset).with_context(|| format!("the faucet doesn't drop {asset}"))?;
        let t = now_ms()?.saturating_sub(PUBLISH_LAG_MS) + if claimer.is_private() { private_claim_lead_ms() } else { 0 };
        let next = self.faucet_record(faucet, claimer).await?.next_claim(&asset, config.cooldown_ms);
        if t < next {
            bail!(crate::lending::Refusal::FaucetCooldown { asset, next_ms: next });
        }
        let (tx, to) = Self::claim_tx(faucet, asset, claimer, to);
        let message = Message::Claim { asset, amount, cooldown_ms: config.cooldown_ms, t, to };
        let started_ms = now_ms()?;
        let (hash, proving_ms) = self.submit(&tx, message, payer.filter(|_| !claimer.is_private())).await?;
        Ok(TransferSent { hash, private: tx.private(), label: "faucet.claim", started_ms, submitted_ms: now_ms()?, proving_ms })
    }

    /// [`Self::send_faucet_claim`], then waits for it and records it.
    pub async fn faucet_claim(&mut self, faucet: AccountId, asset: AccountId, claimer: Holder, to: Holder, payer: Option<AccountId>) -> Result<HashType> {
        let sent = self.send_faucet_claim(faucet, asset, claimer, to, payer).await?;
        let (tx, block) = self.wallet.poll_transaction(sent.hash).await?;
        eprintln!("tx {} included in block {block}", sent.hash);
        self.finish_transfer(&sent, &tx, block).await?;
        Ok(sent.hash)
    }
}
