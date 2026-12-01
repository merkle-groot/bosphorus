//! The wallet's own funds, for an app with a wallet of its own (the Basecamp module): create or
//! restore it, add accounts, move native LEZ and tokens, sync private state.
//!
//! Every transfer is built by [`Client::transfer_tx`]: native LEZ and our tokens take the same
//! message, and a private recipient is paid at a blinded address.

use std::path::Path;

use anyhow::{Context as _, Result, anyhow, bail};
use bip39::Mnemonic;
use common::{HashType, transaction::LeeTransaction};
use lee::{AccountId, native_token::NATIVE_TOKEN_PROGRAM_ID};
use sequencer_service_rpc::RpcClient as _;
use wallet::WalletCore;

use crate::{Client, Holder, now_ms};

/// A transfer handed to the sequencer ([`Client::send_transfer`], or a pool op).
pub struct TransferSent {
    pub hash: HashType,
    /// This wallet's private accounts in it: the wallet syncs past it once it lands.
    pub(crate) private: Vec<AccountId>,
    pub(crate) label: &'static str,
    pub(crate) started_ms: u64,
    pub submitted_ms: u64,
    pub(crate) proving_ms: Option<u64>,
}

/// The storage password. An empty one leaves the storage unencrypted, as on v0.3.1; the file's
/// 0600 mode is what protects it.
pub(crate) const PASSWORD: &str = "";

/// Creates `wallet_config.json` and `storage.json` in `home` for `sequencer`. A new wallet
/// (`mnemonic: None`) starts its history at the chain's tip, since nothing before it can be its
/// own, and returns its recovery phrase; a restored one scans from `sync_from` (default the first
/// block).
pub async fn create_wallet(home: &Path, sequencer: &str, mnemonic: Option<&str>, sync_from: Option<u64>) -> Result<Option<String>> {
    let (config_path, storage_path) = (home.join("wallet_config.json"), home.join("storage.json"));
    if storage_path.exists() {
        bail!("{} already holds a wallet", home.display());
    }
    std::fs::create_dir_all(home).with_context(|| format!("creating {}", home.display()))?;
    restrict(home, 0o700)?;
    // The testnet settings `scripts/testnet/wallet_config.json` uses: poll every 5 s, up to 30 min.
    let config = serde_json::json!({
        "sequencer": { "sequencer_addr": sequencer },
        "seq_poll_timeout": "5s",
        "seq_tx_poll_max_blocks": 360,
        "seq_poll_max_retries": 1,
        "seq_block_poll_max_amount": 100,
        "gas_limit": crate::APP_GAS_LIMIT,
    });
    std::fs::write(&config_path, serde_json::to_vec_pretty(&config)?)?;
    restrict(&config_path, 0o600)?;
    let (mut wallet, created) = WalletCore::new_init_storage(config_path, storage_path.clone(), None, PASSWORD)?;
    let phrase = match mnemonic {
        None => {
            wallet.start_at_chain_tip().await.context("reading the chain's tip")?;
            Some(created.to_string())
        }
        Some(words) => {
            let words = Mnemonic::parse(words.trim()).map_err(|e| anyhow!("recovery phrase: {e}"))?;
            wallet.restore_storage(&words);
            wallet.storage_mut().set_last_synced_block(sync_from.unwrap_or(1).saturating_sub(1));
            None
        }
    };
    wallet.store_persistent_data()?;
    restrict(&storage_path, 0o600)?;
    Ok(phrase)
}

fn restrict(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).with_context(|| format!("chmod {}", path.display()))
}

impl Client {
    /// A new account from the wallet's key tree, saved at once.
    pub fn new_account(&mut self, private: bool) -> Result<Holder> {
        let holder = if private {
            Holder::Private(self.wallet.create_new_account_private(None).0)
        } else {
            Holder::Public(self.wallet.create_new_account_public(None).0)
        };
        self.wallet.store_persistent_data()?;
        Ok(holder)
    }

    /// Native LEZ: a public balance from the sequencer, a private one from the wallet's notes.
    pub async fn native(&self, holder: Holder) -> Result<u128> {
        self.token_balance(NATIVE_TOKEN_PROGRAM_ID, holder).await
    }

    /// Moves native LEZ, or a token when `token` is given, and returns once it is sent; the
    /// caller waits for inclusion (no lock needed: [`TransferSent::hash`]) and then calls
    /// [`Self::finish_transfer`]. `from` is this wallet's; a private `to` must be too (paying
    /// someone else's private account needs their keys, not just an id). Public → public is a
    /// public tx; anything touching a private account is a private one (proven here).
    pub async fn send_transfer(&self, token: Option<AccountId>, from: Holder, to: Holder, amount: u128) -> Result<TransferSent> {
        let owned_private = |id| self.wallet.resolve_private_account(id).is_some();
        if let Holder::Private(id) = from
            && !owned_private(id)
        {
            bail!("{from} isn't a private account of this wallet");
        }
        if let Holder::Private(id) = to
            && !owned_private(id)
        {
            bail!("{to} isn't a private account of this wallet: sending to someone else's private account needs their keys");
        }
        let have = self.token_balance(token.unwrap_or(NATIVE_TOKEN_PROGRAM_ID), from).await?;
        if have < amount {
            bail!("{from} holds {have}, less than {amount}");
        }
        let started_ms = now_ms()?;
        let (tx, message) = Self::transfer_tx(token.unwrap_or(NATIVE_TOKEN_PROGRAM_ID), from, to, amount);
        let (hash, proving_ms) = self.submit(&tx, message, None).await?;
        let label = if token.is_some() { "token.transfer" } else { "native.transfer" };
        Ok(TransferSent { hash, private: tx.private(), label, started_ms, submitted_ms: now_ms()?, proving_ms })
    }

    /// Records a landed transfer: checks its receipt, logs the `[measure]` line, then syncs the
    /// wallet past it when it touched a private account.
    pub async fn finish_transfer(&mut self, sent: &TransferSent, _tx: &LeeTransaction, block: u64) -> Result<()> {
        let receipt = self.wallet.client_owned().get_transaction_receipt(sent.hash).await?;
        if let Some(receipt) = &receipt {
            anyhow::ensure!(receipt.success, "{} reverted in block {block} (it paid its fee, and changed nothing)", sent.label);
        }
        let fee = receipt.map(|r| r.fee.fee_base + u128::from(r.fee.tip));
        let kind = if sent.private.is_empty() { "public" } else { "private" };
        let _ = sent.started_ms;
        self.measure(sent.label, kind, sent.hash, sent.submitted_ms, sent.proving_ms, block, fee).await;
        if !sent.private.is_empty() {
            self.sync_to(block).await?;
        }
        Ok(())
    }

    /// Syncs this wallet's private accounts at least to `block`.
    pub async fn sync_to(&mut self, block: u64) -> Result<()> {
        if self.synced_block() < block {
            self.wallet.sync_to_block(block).await?;
        }
        Ok(())
    }

    /// Scans up to `max_blocks` new blocks for this wallet's private notes and returns the block
    /// synced to, so a long catch-up can be done in steps without holding the wallet throughout.
    pub async fn sync_step(&mut self, max_blocks: u64) -> Result<(u64, u64)> {
        let tip = self.wallet.get_last_block_id().await?;
        let to = tip.min(self.synced_block().saturating_add(max_blocks.max(1)));
        self.wallet.sync_to_block(to).await?;
        Ok((to, tip))
    }

    /// Scans new blocks for this wallet's private notes; returns the block synced to.
    pub async fn sync(&mut self) -> Result<u64> {
        self.wallet.sync_to_latest_block().await
    }

    /// The block private state is synced to.
    pub fn synced_block(&self) -> u64 {
        self.wallet.storage().last_synced_block()
    }
}
