//! The screened pool (E10, Privacy Pools on LEZ): deposits from a public account into one of this
//! wallet's private accounts, withdrawals that prove a deposit's label approved without naming it,
//! ragequit, the ASP's approvals, and the ASP's scan of deposits with their admission.
//!
//! Like transfers, each `send_pool_*` returns once the tx is handed over ([`TransferSent`]); the
//! caller waits for it and calls [`Client::finish_transfer`] (or [`Client::land`] does both).

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use bosphorus_pool::{
    Message, Removal, Shard, Spend, approved_id, approved_seed, config_id, config_seed, decode_lots, deposit_label, escrow_seed,
    record_id, record_seed, sha256,
};
use common::{HashType, transaction::LeeTransaction};
use lee::{AccountId, Actor, Authority};
use sequencer_service_rpc::RpcClient as _;
use sha2::{Digest as _, Sha256};

use crate::{Client, Holder, POOL_ELF, TOKEN_ELF, Tx, funds::TransferSent, now_ms};

pub use bosphorus_pool::{
    Admission, Approved, Config as PoolConfig, DepositRecord, Label, Lot, Lots, MAX_APPROVE, MAX_REMOVE, MAX_SPENDS, market_label,
};

/// Where a holder's lot stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LotState {
    /// Under the ASP's current root: withdrawable.
    Approved,
    /// Not approved (yet, or ever): only its depositor's ragequit takes it out.
    Pending,
    /// The market lot: what screened markets paid out (borrows, withdrawals). Spendable, no ragequit.
    Market,
}

impl LotState {
    pub fn name(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Pending => "pending",
            Self::Market => "market",
        }
    }
}

/// Labels and asset ids as hex.
pub fn hex32(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_label(s: &str) -> Result<Label> {
    let s = s.strip_prefix("0x").unwrap_or(s);
    ensure!(s.len() == 64, "a label is 32 bytes of hex");
    let mut out = [0; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16)?;
    }
    Ok(out)
}

/// Spends of `amount` of `asset` from `lots`: the market lot first (no path), then approved lots,
/// largest first, each with its path in `set`. Pending lots are never spent.
pub fn select_spends(lots: &Lots, set: &Approved, asset: AccountId, amount: u128) -> Result<Vec<Spend>> {
    ensure!(amount > 0, "zero amount");
    let market = market_label(&asset);
    let mut usable: Vec<Lot> =
        lots.0.iter().filter(|l| l.asset == *asset.value() && (l.label == market || set.contains(&l.label))).copied().collect();
    usable.sort_by_key(|l| (l.label != market, std::cmp::Reverse(l.amount)));
    let have: u128 = usable.iter().map(|l| l.amount).sum();
    let pending = lots.total(asset.value()) - have;
    ensure!(have >= amount, "{have} screened (and {pending} pending) of this asset, less than {amount}");
    let mut spends = vec![];
    let mut left = amount;
    for lot in usable {
        if left == 0 {
            break;
        }
        let take = left.min(lot.amount);
        let path = if lot.label == market { None } else { set.path(sha256, set.index_of(&lot.label).expect("approved")) };
        spends.push(Spend { label: lot.label, amount: take, path });
        left -= take;
    }
    ensure!(spends.len() <= MAX_SPENDS, "{amount} spans {} lots, more than {MAX_SPENDS} at once: do it in parts", spends.len());
    Ok(spends)
}

impl Client {
    // ---- reads ----------------------------------------------------------------------------

    async fn pool_shard(&self, pool: AccountId, account: AccountId) -> Result<Option<Shard>> {
        let data = self.actor_state(Holder::Public(account), pool).await?;
        if data.is_empty() {
            return Ok(None);
        }
        Ok(Some(borsh::from_slice(&data).with_context(|| format!("{account} isn't a pool account"))?))
    }

    pub async fn pool_config(&self, pool: AccountId) -> Result<PoolConfig> {
        match self.pool_shard(pool, config_id(&pool)).await? {
            Some(Shard::Config(config)) => Ok(config),
            _ => bail!("pool {pool} isn't initialised"),
        }
    }

    /// The ASP's approved set (its labels, tree and root).
    pub async fn pool_approved(&self, pool: AccountId) -> Result<Approved> {
        match self.pool_shard(pool, approved_id(&pool)).await? {
            Some(Shard::Approved(approved)) => Ok(approved),
            _ => bail!("pool {pool} isn't initialised"),
        }
    }

    pub async fn pool_record(&self, pool: AccountId, label: &Label) -> Result<Option<DepositRecord>> {
        match self.pool_shard(pool, record_id(&pool, label)).await? {
            None => Ok(None),
            Some(Shard::Record(record)) => Ok(Some(record)),
            Some(_) => bail!("not a deposit record"),
        }
    }

    /// A private holder's lots, from the wallet's copy (as of the last sync).
    pub fn pool_lots(&self, pool: AccountId, holder: AccountId) -> Result<Lots> {
        let account = self.wallet.get_account_private(holder).unwrap_or_default();
        decode_lots(account.data.actor_state(pool)).map_err(|e| anyhow!(e))
    }

    /// Any holder's lots: a private one's from the wallet's copy, a public one's from the chain.
    pub async fn lots_of(&self, pool: AccountId, holder: Holder) -> Result<Lots> {
        match holder {
            Holder::Private(id) => self.pool_lots(pool, id),
            Holder::Public(id) => match self.pool_shard(pool, id).await? {
                None => Ok(Lots::default()),
                Some(Shard::Lots(lots)) => Ok(lots),
                Some(_) => bail!("{id} isn't a lot holder"),
            },
        }
    }

    /// The holder's lots, each with whether it is approved now.
    pub async fn pool_lot_states(&self, pool: AccountId, holder: AccountId) -> Result<Vec<(Lot, LotState)>> {
        let lots = self.pool_lots(pool, holder)?;
        if lots.0.is_empty() {
            return Ok(vec![]);
        }
        let approved = self.pool_approved(pool).await?;
        let state = |lot: &Lot| {
            if lot.label == market_label(&AccountId::new(lot.asset)) {
                LotState::Market
            } else if approved.contains(&lot.label) {
                LotState::Approved
            } else {
                LotState::Pending
            }
        };
        Ok(lots.0.iter().map(|lot| (*lot, state(lot))).collect())
    }

    // ---- setup and the ASP ----------------------------------------------------------------

    /// `Init`, signed by the pool's own header key (held by this wallet if it deployed it).
    pub async fn pool_init(&self, pool: AccountId, asp: AccountId, payer: AccountId) -> Result<()> {
        let mut tx = Tx::root(Holder::Public(pool), pool);
        tx.pda(pool, config_seed(), pool).pda(pool, approved_seed(), pool).program(pool, POOL_ELF);
        self.send_tx("pool.init", &tx, Message::Init { asp }, Some(payer)).await?;
        ensure!(self.pool_config(pool).await?.asp == asp, "init didn't apply");
        Ok(())
    }

    /// Adds `labels` to the approved set (signed by the ASP), [`MAX_APPROVE`] per tx; each new root
    /// is accepted at once.
    pub async fn pool_approve(&self, pool: AccountId, asp: AccountId, labels: &[Label], payer: Option<AccountId>) -> Result<()> {
        let mut set = self.pool_approved(pool).await?;
        for chunk in labels.chunks(MAX_APPROVE) {
            set.approve(sha256, chunk).map_err(|e| anyhow!("{e}"))?;
            self.pool_set(pool, asp, Message::Approve { labels: chunk.to_vec(), root: set.root }, payer).await?;
        }
        Ok(())
    }

    /// Removes `labels`, [`MAX_REMOVE`] per tx; every older root stops being accepted.
    pub async fn pool_remove(&self, pool: AccountId, asp: AccountId, labels: &[Label], payer: Option<AccountId>) -> Result<()> {
        let mut set = self.pool_approved(pool).await?;
        for chunk in labels.chunks(MAX_REMOVE) {
            let mut removals = vec![];
            for label in chunk {
                let index = set.index_of(label).with_context(|| format!("{} isn't approved", hex32(label)))?;
                let removal = Removal { label: *label, path: set.path(sha256, index).expect("in the set") };
                set.remove(sha256, &removal).map_err(|e| anyhow!("{e}"))?;
                removals.push(removal);
            }
            self.pool_set(pool, asp, Message::Remove { removals, root: set.root }, payer).await?;
        }
        Ok(())
    }

    /// Lets a lending instance pay screened markets' outflows into market lots (or stops it).
    pub async fn pool_set_market(&self, pool: AccountId, asp: AccountId, lending: AccountId, registered: bool, payer: Option<AccountId>) -> Result<HashType> {
        let mut tx = Tx::root_at(config_id(&pool), pool);
        tx.sign(Holder::Public(asp), pool).program(pool, POOL_ELF);
        let hash = self.send_tx("pool.set_market", &tx, Message::SetMarket { lending, registered }, payer).await?;
        ensure!(self.pool_config(pool).await?.markets.contains(&lending) == registered, "set_market didn't apply");
        Ok(hash)
    }

    async fn pool_set(&self, pool: AccountId, asp: AccountId, message: Message, payer: Option<AccountId>) -> Result<HashType> {
        let (Message::Approve { root, .. } | Message::Remove { root, .. }) = message else { bail!("not an ASP message") };
        let mut tx = Tx::root_at(config_id(&pool), pool);
        tx.sign(Holder::Public(asp), pool).read(approved_id(&pool), pool).program(pool, POOL_ELF);
        let hash = self.send_tx(&format!("pool.{}", message.name()), &tx, message, payer).await?;
        ensure!(self.pool_config(pool).await?.roots.last() == Some(&root), "the ASP's update didn't apply (another update raced it?)");
        Ok(hash)
    }

    // ---- holders --------------------------------------------------------------------------

    /// Proves and sends a pool tx (or sends a public one).
    async fn send_pool(&self, label: &'static str, mut tx: Tx, pool: AccountId, asset: AccountId, message: Message) -> Result<TransferSent> {
        tx.program(pool, POOL_ELF).program(asset, TOKEN_ELF);
        let started_ms = now_ms()?;
        let (hash, proving_ms) = self.submit(&tx, message, None).await?;
        Ok(TransferSent { hash, private: tx.private(), label, started_ms, submitted_ms: now_ms()?, proving_ms })
    }

    fn owned_private(&self, id: AccountId) -> Result<()> {
        ensure!(self.wallet.resolve_private_account(id).is_some(), "Private/{id} isn't a private account of this wallet");
        Ok(())
    }

    /// A screened shield: `amount` of `asset` (a token, or the native token) from a public account
    /// into a lot on one of this wallet's private accounts, at its blinded address. Returns the
    /// deposit's label.
    pub async fn send_pool_deposit(&self, pool: AccountId, asset: AccountId, from: Holder, to: Holder, amount: u128) -> Result<(TransferSent, Label)> {
        let Holder::Public(depositor) = from else {
            bail!("a deposit from a private account can't be screened: the ASP admits only a public debit (E10); deposit from a public account")
        };
        let Holder::Private(holder) = to else { bail!("the lot goes to a private account (a public one would show its label when withdrawn)") };
        self.owned_private(holder)?;
        ensure!(amount > 0, "zero amount");
        let have = self.token_balance(asset, from).await?;
        ensure!(have >= amount, "{from} holds {have}, less than {amount}");
        // Labels are public; the nonce only has to be unique for this depositor.
        let nonce: [u8; 32] = Sha256::digest([&now_ms()?.to_le_bytes()[..], holder.as_ref(), &amount.to_le_bytes()].concat()).into();
        let label = deposit_label(&pool, &asset, &depositor, &nonce);
        let mut tx = Tx::root(from, pool);
        tx.pda(pool, record_seed(&label), pool).sign(from, asset).pda(pool, escrow_seed(&asset), asset);
        let holder = tx.pay_to(to, pool);
        let message = Message::Deposit { asset, amount, nonce, holder };
        Ok((self.send_pool("pool.deposit", tx, pool, asset, message).await?, label))
    }

    /// Withdraws `amount` of `asset` from the holder's approved lots, largest first, to `to` (a
    /// public account, or one of this wallet's private ones). Nothing published names the lots.
    pub async fn send_pool_withdraw(&self, pool: AccountId, asset: AccountId, holder: AccountId, amount: u128, to: Holder) -> Result<TransferSent> {
        self.owned_private(holder)?;
        if let Holder::Private(id) = to {
            self.owned_private(id)?;
        }
        ensure!(amount > 0, "zero amount");
        let set = self.pool_approved(pool).await?;
        let current = set.root;
        ensure!(self.pool_config(pool).await?.roots.contains(&current), "the approved list changed while it was read: try again");
        let spends = select_spends(&self.pool_lots(pool, holder)?, &set, asset, amount).with_context(|| format!("Private/{holder}"))?;
        let mut tx = Tx::root(Holder::Private(holder), pool);
        tx.read(config_id(&pool), pool).pda(pool, escrow_seed(&asset), asset);
        let to = tx.pay_to(to, asset);
        self.send_pool("pool.withdraw", tx, pool, asset, Message::Withdraw { asset, spends, root: current, to }).await
    }

    /// Takes a lot back to its depositor (whose key this wallet must hold): all that is left,
    /// publicly, approved or not.
    pub async fn send_pool_ragequit(&self, pool: AccountId, holder: AccountId, label: Label) -> Result<TransferSent> {
        self.owned_private(holder)?;
        let lot = self.pool_lots(pool, holder)?.0.into_iter().find(|l| l.label == label).with_context(|| format!("Private/{holder} holds no lot {}", hex32(&label)))?;
        let record = self.pool_record(pool, &label).await?.context("no deposit record for this label")?;
        ensure!(!record.exited, "already taken back");
        let asset = record.asset;
        let depositor = if self.wallet.resolve_private_account(record.depositor).is_some() {
            Holder::Private(record.depositor)
        } else {
            ensure!(
                self.wallet.storage().key_chain().pub_account_secret(record.depositor).is_some(),
                "the depositor {} isn't an account of this wallet",
                record.depositor
            );
            Holder::Public(record.depositor)
        };
        let mut tx = Tx::root(Holder::Private(holder), pool);
        if depositor.id() != holder {
            tx.sign(depositor, pool);
        }
        tx.read(record_id(&pool, &label), pool).pda(pool, escrow_seed(&asset), asset);
        tx.pay_to(depositor, asset);
        let message = Message::Ragequit { asset, label, amount: lot.amount, depositor: record.depositor };
        self.send_pool("pool.ragequit", tx, pool, asset, message).await
    }

    /// Waits for a sent tx and records it (the CLI's path; the app waits its own way).
    pub async fn land(&mut self, sent: TransferSent) -> Result<HashType> {
        let (tx, block) = self.wallet.poll_transaction(sent.hash).await.context("tx not included (a check failed at settlement?)")?;
        eprintln!("tx {} included in block {block}", sent.hash);
        self.finish_transfer(&sent, &tx, block).await?;
        Ok(sent.hash)
    }
}

/// A deposit the ASP found, with its admission.
#[derive(Debug, Clone)]
pub struct Found {
    pub admission: Admission,
    pub tx: HashType,
    pub block: u64,
    pub timestamp_ms: u64,
}

/// The ASP's scan: the deposit records every settled tx declares, each with E10's admission rule
/// applied to the tx's public signers (the depositor's balance must have moved publicly).
pub struct AspScanner {
    pub pool: AccountId,
    pub next_block: u64,
}

impl AspScanner {
    pub fn new(pool: AccountId, from_block: u64) -> Self {
        Self { pool, next_block: from_block.max(1) }
    }

    /// Scans up to the chain head; returns the deposits found in this call.
    pub async fn scan(&mut self, client: &Client) -> Result<Vec<Found>> {
        const CHUNK: u64 = 100;
        let rpc = client.wallet.client_owned();
        let last = rpc.get_last_block_id().await?;
        let mut found = vec![];
        while self.next_block <= last {
            let end = (self.next_block + CHUNK - 1).min(last);
            for block in wallet::get_block_range_split(&rpc, self.next_block, end).await? {
                for tx in &block.body.transactions {
                    let context = match tx {
                        LeeTransaction::Public(tx) => &tx.message().public_context,
                        LeeTransaction::PrivacyPreserving(tx) => &tx.message().public_context,
                    };
                    let signers: Vec<Actor> = context
                        .actors
                        .iter()
                        .filter(|(a, authority)| **authority == Authority::Signer && context.authorized_accounts.contains(&a.account_id))
                        .map(|(a, _)| *a)
                        .collect();
                    for actor in context.actors.keys().filter(|a| a.program_account_id == self.pool) {
                        let Ok(Some(Shard::Record(deposit))) = client.pool_shard(self.pool, actor.account_id).await else { continue };
                        // Seen once: the tx that wrote it names it first.
                        if record_id(&self.pool, &deposit.label) != actor.account_id || found.iter().any(|f: &Found| f.admission.record == actor.account_id) {
                            continue;
                        }
                        let admitted = bosphorus_pool::admitted(&deposit, &signers);
                        let admission = Admission { record: actor.account_id, deposit, admitted };
                        found.push(Found { admission, tx: tx.hash(), block: block.header.block_id, timestamp_ms: block.header.timestamp });
                    }
                }
            }
            self.next_block = end + 1;
        }
        Ok(found)
    }
}
