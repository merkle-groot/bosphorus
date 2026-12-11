//! Bosphorus client: deploys, tx builders and state readers on top of LEZ's `WalletCore`.
//!
//! Every tx helper waits for inclusion. Inclusion doesn't mean success (a failed public tx still
//! lands and pays, constraints §5), so callers check the resulting state.
//!
//! Each tx also logs one `[measure]` line to stderr (plan 5.3): submission time, proving time,
//! inclusion block and its timestamp, and the fee when the payer is known.

pub mod disclosure;
pub mod faucet;
pub mod funds;
pub mod lending;
pub mod pool;
pub mod proving;
pub mod tx;
pub mod voucher;

use std::{borrow::Cow, fmt, str::FromStr};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use borsh::BorshSerialize;
use common::{HashType, block::TransactionReceipt, transaction::LeeTransaction};
use lee::{AccountId, Actor, privacy_preserving_transaction::circuit::ProgramCatalog, program::Program};
use lee_core::program::{PROGRAM_LOADER_ACCOUNT_ID, ProgramHeader};
use program_loader_core::LoaderActorState as _;
use sequencer_service_rpc::{RpcClient as _, SequencerClient};
use wallet::{WalletCore, program_facades::program_loader::ProgramLoader};

pub use bosphorus_methods::{FAUCET_ELF, LENDING_ELF, ORACLE_ELF, POOL_ELF, TOKEN_ELF};
pub use bosphorus_oracle::{Feed, U256};
pub use bosphorus_token::Config as TokenConfig;
pub use tx::Tx;

/// Oracle publishes are stamped this far back, so a sequencer clock slightly behind ours still
/// accepts the window (lending ops do the same with `ClaimConfig::lag_ms`).
pub const PUBLISH_LAG_MS: u64 = 2_000;

/// The gas limit of the app's wallets. A payer must hold `gas_limit × base_fee` (4M at fee 8)
/// to send; the costliest user op measured ~165k gas (constraints §5). Deploys use `bos` and
/// LEZ's default.
pub const APP_GAS_LIMIT: u64 = 500_000;

/// The sequencer answered a tx with an error: it refused it, so it can't land.
#[derive(Debug)]
pub struct Rejected(pub String);

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the network refused the transaction: {}", self.0)
    }
}

impl std::error::Error for Rejected {}

/// A wallet send error as `anyhow`, keeping a refusal recognisable ([`Rejected`]): any other
/// failure after the tx was handed over (a timeout, a dropped connection) may still let it land.
pub fn send_error(e: wallet::ExecutionFailureKind) -> anyhow::Error {
    use wallet::ExecutionFailureKind as K;
    match e {
        K::SequencerClientError(message) | K::PrivateFeeBelowHead(message) => anyhow::Error::new(Rejected(message)),
        // Refused before sending: it can't land.
        K::SimulatedRevert(reason) => anyhow::Error::new(Rejected(format!("it would revert: {reason}"))),
        e => anyhow!("{e}"),
    }
}

pub fn now_ms() -> Result<u64> {
    Ok(u64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis())?)
}

/// A wallet account, written `Public/<id>` or `Private/<id>` as in the LEZ wallet CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    Public(AccountId),
    Private(AccountId),
}

impl Holder {
    pub fn id(self) -> AccountId {
        match self {
            Self::Public(id) | Self::Private(id) => id,
        }
    }

    pub fn is_private(self) -> bool {
        matches!(self, Self::Private(_))
    }
}

impl FromStr for Holder {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let (kind, id) = s.split_once('/').unwrap_or(("Public", s));
        let id = id.parse().map_err(|e| anyhow!("bad account id {id}: {e:?}"))?;
        match kind {
            "Public" => Ok(Self::Public(id)),
            "Private" => Ok(Self::Private(id)),
            _ => bail!("expected Public/<id> or Private/<id>, got {s}"),
        }
    }
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Public(id) => write!(f, "Public/{id}"),
            Self::Private(id) => write!(f, "Private/{id}"),
        }
    }
}

pub struct Client {
    pub wallet: WalletCore<SequencerClient>,
}

impl Client {
    /// Uses `LEE_WALLET_HOME_DIR`, like the `wallet` binary.
    pub fn from_env() -> Result<Self> {
        proving::install();
        Ok(Self { wallet: WalletCore::from_env()? })
    }

    /// The wallet in `home` (`wallet_config.json`, `storage.json`), without touching the
    /// environment: for library hosts, where setting `LEE_WALLET_HOME_DIR` would race other threads.
    pub fn open(home: &std::path::Path) -> Result<Self> {
        proving::install();
        let config_path = home.join("wallet_config.json");
        // A wallet whose config sets no gas limit gets the app's, not LEZ's 2M (a 16M reserve).
        let config: serde_json::Value = serde_json::from_slice(&std::fs::read(&config_path)?)?;
        let overrides = config.get("gas_limit").is_none().then(|| wallet::config::WalletConfigOverrides {
            gas_limit: Some(APP_GAS_LIMIT),
            ..Default::default()
        });
        Ok(Self { wallet: WalletCore::new_update_chain(config_path, home.join("storage.json"), overrides, funds::PASSWORD)? })
    }

    /// The programs `tx` reaches, each checked to run the bytecode this client proves it with
    /// (a private tx must be proven with exactly the deployed code).
    pub(crate) async fn catalog(&self, tx: &Tx) -> Result<ProgramCatalog> {
        let mut catalog = vec![];
        for (id, elf) in &tx.programs {
            catalog.push((*id, self.checked(*id, elf).await?));
        }
        Ok(catalog.into_iter().collect())
    }

    async fn checked(&self, id: AccountId, elf: &'static [u8]) -> Result<Program> {
        let program = Program::new(Cow::Borrowed(elf))?;
        ensure!(self.header(id).await?.image_id == program.id(), "{id} runs different bytecode than this client's build");
        Ok(program)
    }

    /// Sends `tx` with `message` to its root and returns once it is handed over: a public tx paid
    /// by `payer` (default: the first funded signer), or a private one proven here. A private tx's
    /// fee is paid inside the proof by one of its private accounts that holds native LEZ, else by
    /// its best-funded public signer: `payer`, if given, co-signs for that (publicly linked to the
    /// tx). Returns the hash and, for a private tx, the proving time.
    pub async fn submit<M: BorshSerialize>(&self, tx: &Tx, message: M, payer: Option<AccountId>) -> Result<(HashType, Option<u64>)> {
        let data = Tx::serialize(message)?;
        if !tx.is_private() {
            if let Some(payer) = payer {
                self.check_payer(payer).await?;
            }
            let hash = self.wallet.send_pub_tx_paid_by(tx.mentions.clone(), tx.root, data, payer).await.map_err(send_error)?;
            return Ok((hash, None));
        }
        let catalog = self.catalog(tx).await?;
        let mut mentions = tx.mentions.clone();
        if let Some(payer) = payer {
            mentions.push(wallet::AccountIdentity::Public(payer).balance());
        }
        let started = now_ms()?;
        let (hash, _) = self
            .wallet
            .send_privacy_preserving_tx(mentions, tx.root, data, &catalog)
            .await
            .map_err(send_error)?;
        let proving = now_ms()? - started;
        eprintln!("private tx {hash} proved and sent in {:.1} s", proving as f64 / 1000.0);
        Ok((hash, Some(proving)))
    }

    /// Waits for `hash` and checks its receipt: a tx that reverted is included and pays, but
    /// changed nothing. Returns the block it landed in and its receipt.
    pub async fn land_tx(&self, hash: HashType) -> Result<(LeeTransaction, u64, TransactionReceipt)> {
        let (tx, block) = self.wallet.poll_transaction(hash).await.context("tx not included")?;
        eprintln!("tx {hash} included in block {block}");
        let receipt = self.wallet.client_owned().get_transaction_receipt(hash).await?.unwrap_or(TransactionReceipt::EXEMPT);
        ensure!(receipt.success, "tx {hash} reverted in block {block} (it paid its fee, and changed nothing)");
        Ok((tx, block, receipt))
    }

    /// [`Self::submit`], then waits for it, checks it applied and logs the `[measure]` line.
    /// `label` names the op there.
    pub(crate) async fn send_tx<M: BorshSerialize>(&self, label: &str, tx: &Tx, message: M, payer: Option<AccountId>) -> Result<HashType> {
        let submitted = now_ms()?;
        let (hash, proving) = self.submit(tx, message, payer).await?;
        let (_, block, receipt) = self.land_tx(hash).await?;
        let kind = if proving.is_some() { "private" } else { "public" };
        self.measure(label, kind, hash, submitted, proving, block, Some(receipt.fee.fee_base + u128::from(receipt.fee.tip))).await;
        Ok(hash)
    }

    pub async fn native_balance(&self, account: AccountId) -> Result<u128> {
        Ok(self.wallet.get_account_balance(account).await?)
    }

    /// The `[measure]` line: `key=value` pairs, one tx per line (`scripts/measure-summary.sh`).
    #[allow(clippy::too_many_arguments, reason = "the fields of one log line")]
    pub(crate) async fn measure(
        &self,
        label: &str,
        kind: &str,
        hash: impl fmt::Display,
        submitted_ms: u64,
        proving_ms: Option<u64>,
        block: u64,
        fee: Option<u128>,
    ) {
        let block_ts = match self.wallet.client_owned().get_block(block).await {
            Ok(Some(b)) => Some(b.header.timestamp),
            _ => None,
        };
        let opt = |x: Option<String>| x.unwrap_or_else(|| "?".into());
        eprintln!(
            "[measure] op={label} kind={kind} tx={hash} submitted_ms={submitted_ms} proving_ms={} block={block} block_ts_ms={} inclusion_ms={} fee={}",
            opt(proving_ms.map(|p| p.to_string())),
            opt(block_ts.map(|t| t.to_string())),
            opt(block_ts.map(|t| (i128::from(t) - i128::from(submitted_ms)).to_string())),
            opt(fee.map(|f| f.to_string())),
        );
    }

    // ---- programs -------------------------------------------------------------------------

    pub async fn header(&self, program: AccountId) -> Result<ProgramHeader> {
        let account = self.wallet.get_account_view(Actor::new(program, PROGRAM_LOADER_ACCOUNT_ID)).await?.unwrap_or_default();
        ProgramHeader::from_loader_actor_state(account.data.actor_state(PROGRAM_LOADER_ACCOUNT_ID))
            .with_context(|| format!("{program} holds no program header"))
    }

    /// Uploads `elf` and creates an immutable header owned by a fresh wallet key. The header's
    /// address is the program's id.
    pub async fn deploy(&mut self, elf: &[u8], payer: AccountId) -> Result<AccountId> {
        let program = Program::new(Cow::Owned(elf.to_vec()))?;
        let segments = program.user_elf()?.len().div_ceil(program_loader_core::MAX_SEGMENT_DATA_LEN);
        let header = self.wallet.create_new_account_public(None).0;
        let segments: Vec<_> =
            std::iter::repeat_with(|| self.wallet.create_new_account_public(None).0).take(segments).collect();
        self.wallet.store_persistent_data()?;
        let before = self.native_balance(payer).await?;
        ProgramLoader(&self.wallet).deploy(header, &segments, elf.to_vec(), true, Some(payer)).await?;
        let fee = before.saturating_sub(self.native_balance(payer).await?);
        eprintln!("[measure] op=deploy kind=public elf_bytes={} txs={} fee={fee}", elf.len(), segments.len() + 1);
        Ok(header)
    }

    /// A new instance of `of`'s bytecode: one `CreateHeader` on its segments (S5).
    pub async fn instance(&mut self, of: AccountId, payer: AccountId) -> Result<AccountId> {
        let first = self.header(of).await?.program_first_segment;
        let header = self.wallet.create_new_account_public(None).0;
        self.wallet.store_persistent_data()?;
        let submitted = now_ms()?;
        let hash = ProgramLoader(&self.wallet)
            .create_header(header, first, true, Some(payer))
            .await
            .map_err(|e| anyhow!("{e:?}"))?;
        let (_, block, receipt) = self.land_tx(hash).await?;
        self.measure("loader.create_header", "public", hash, submitted, None, block, Some(receipt.fee.fee_base)).await;
        ensure!(self.header(header).await.is_ok(), "header {header} wasn't created");
        Ok(header)
    }

    /// Errors unless the sequencer's privacy circuit is the one this build proves with (otherwise
    /// every private tx fails verification there).
    pub async fn check_circuit(&self) -> Result<()> {
        let remote = self.wallet.get_program_ids().await?;
        let id = remote.get("privacy_preserving_circuit").context("sequencer reports no privacy circuit id")?;
        ensure!(*id == lee::PRIVACY_PRESERVING_CIRCUIT_ID, "privacy circuit differs: remote {}, local {}", hex_id(id), hex_id(&lee::PRIVACY_PRESERVING_CIRCUIT_ID));
        Ok(())
    }

    /// Timestamps and tx counts of blocks `from..=to` (plan 5.3: block times, stalls, fullness).
    pub async fn blocks(&self, from: u64, to: u64) -> Result<Vec<BlockInfo>> {
        let rpc = self.wallet.client_owned();
        let mut out = vec![];
        let mut start = from.max(1);
        while start <= to {
            let end = (start + 99).min(to);
            for block in wallet::get_block_range_split(&rpc, start, end).await? {
                let private = block.body.transactions.iter().filter(|tx| matches!(tx, LeeTransaction::PrivacyPreserving(_))).count();
                out.push(BlockInfo {
                    id: block.header.block_id,
                    timestamp_ms: block.header.timestamp,
                    public: block.body.transactions.len() - private,
                    private,
                });
            }
            start = end + 1;
        }
        Ok(out)
    }

    pub async fn last_block(&self) -> Result<u64> {
        Ok(self.wallet.client_owned().get_last_block_id().await?)
    }

    /// Errors unless the program at `id` runs `elf` (programs are immutable, so an instance
    /// deployed by an older build rejects newer messages).
    pub async fn check_program(&self, id: AccountId, elf: &'static [u8]) -> Result<()> {
        self.checked(id, elf).await.map(drop)
    }

    // ---- token ----------------------------------------------------------------------------

    /// `Init`, signed by the token's own header key (held by this wallet if it deployed it).
    pub async fn token_init(&self, token: AccountId, mint_authority: AccountId, decimals: u8, payer: AccountId) -> Result<()> {
        let mut tx = Tx::root(Holder::Public(token), token);
        tx.pda(token, bosphorus_token::config_seed(), token);
        let message = bosphorus_token::Message::Init { mint_authority, decimals };
        self.send_tx("token.init", &tx, message, Some(payer)).await?;
        let config = self.token_config(token).await?;
        ensure!(config.mint_authority == mint_authority && config.decimals == decimals, "init didn't apply: {config:?}");
        Ok(())
    }

    pub async fn token_mint(&self, token: AccountId, authority: AccountId, to: AccountId, amount: u128, payer: Option<AccountId>) -> Result<()> {
        let before = self.token_balance(token, Holder::Public(to)).await?;
        let mut tx = Tx::root(Holder::Public(authority), token);
        tx.read(bosphorus_token::config_id(&token), token).read(to, token);
        self.send_tx("token.mint", &tx, bosphorus_token::Message::Mint { to, amount }, payer).await?;
        let after = self.token_balance(token, Holder::Public(to)).await?;
        ensure!(after == before + amount, "mint didn't apply: balance {before} → {after}");
        Ok(())
    }

    /// A transfer of `token` (or native LEZ, `NATIVE_TOKEN_PROGRAM_ID`) from `from` to `to`, built
    /// but not sent: `(tx, message)`. A private `to` is paid at a blinded address.
    pub fn transfer_tx(token: AccountId, from: Holder, to: Holder, amount: u128) -> (Tx, bosphorus_token::Message) {
        let mut tx = Tx::root(from, token);
        let to = tx.pay_to(to, token);
        tx.program(token, TOKEN_ELF);
        (tx, bosphorus_token::Message::Transfer { to, amount })
    }

    pub async fn token_transfer(&self, token: AccountId, from: AccountId, to: AccountId, amount: u128, payer: Option<AccountId>) -> Result<HashType> {
        let before = self.token_balance(token, Holder::Public(to)).await?;
        let (tx, message) = Self::transfer_tx(token, Holder::Public(from), Holder::Public(to), amount);
        let hash = self.send_tx("token.transfer", &tx, message, payer).await?;
        let after = self.token_balance(token, Holder::Public(to)).await?;
        ensure!(after == before + amount, "transfer didn't apply: recipient {before} → {after}");
        Ok(hash)
    }

    /// Public → private transfer of a custom token, as a privacy-preserving tx. `to` must be a
    /// private account in this wallet.
    pub async fn token_shield(&mut self, token: AccountId, from: AccountId, to: AccountId, amount: u128, payer: Option<AccountId>) -> Result<HashType> {
        let (tx, message) = Self::transfer_tx(token, Holder::Public(from), Holder::Private(to), amount);
        let hash = self.send_tx("token.shield", &tx, message, payer).await?;
        self.sync().await?;
        Ok(hash)
    }

    /// `program`'s actor state on `holder`: public from the sequencer, private from the wallet's
    /// copy (as of its last sync).
    pub async fn actor_state(&self, holder: Holder, program: AccountId) -> Result<Vec<u8>> {
        let account = match holder {
            Holder::Public(id) => self.wallet.get_account_view(Actor::new(id, program)).await?.unwrap_or_default(),
            Holder::Private(id) => self.wallet.get_account_private(id).unwrap_or_default(),
        };
        Ok(account.data.actor_state(program).to_vec())
    }

    /// Public balances come from the sequencer; private ones from the wallet's decoded notes.
    pub async fn token_balance(&self, token: AccountId, holder: Holder) -> Result<u128> {
        bosphorus_token::decode_balance(&self.actor_state(holder, token).await?).map_err(|e| anyhow!("{e}"))
    }

    pub async fn token_config(&self, token: AccountId) -> Result<TokenConfig> {
        let state = self.actor_state(Holder::Public(bosphorus_token::config_id(&token)), token).await?;
        borsh::from_slice(&state).with_context(|| format!("token {token} isn't initialised"))
    }

    // ---- oracle ---------------------------------------------------------------------------

    pub async fn feed_create(&self, oracle: AccountId, publisher: AccountId, name: &str, payer: Option<AccountId>) -> Result<AccountId> {
        let feed = bosphorus_oracle::feed_id(&oracle, &publisher, name);
        let mut tx = Tx::root(Holder::Public(publisher), oracle);
        tx.pda(oracle, bosphorus_oracle::feed_seed(&publisher, name), oracle);
        self.send_tx("oracle.create_feed", &tx, bosphorus_oracle::Message::CreateFeed { name: name.into() }, payer).await?;
        self.feed(feed, oracle).await?;
        Ok(feed)
    }

    /// Publishes `price` (already scaled, see `bosphorus_core::scale_price`) stamped with now
    /// minus [`PUBLISH_LAG_MS`].
    pub async fn feed_publish(&self, oracle: AccountId, publisher: AccountId, name: &str, price: U256, payer: Option<AccountId>) -> Result<Feed> {
        let feed = bosphorus_oracle::feed_id(&oracle, &publisher, name);
        let timestamp = now_ms()?.saturating_sub(PUBLISH_LAG_MS);
        let mut tx = Tx::root_at(feed, oracle);
        tx.sign(Holder::Public(publisher), oracle);
        self.send_tx("oracle.publish", &tx, bosphorus_oracle::Message::Publish { price, timestamp }, payer).await?;
        let read = self.feed(feed, oracle).await?;
        ensure!(read.updated_at == timestamp && read.price == price, "publish didn't apply: {read:?}");
        Ok(read)
    }

    pub async fn feed(&self, feed: AccountId, oracle: AccountId) -> Result<Feed> {
        let state = self.actor_state(Holder::Public(feed), oracle).await?;
        borsh::from_slice(&state).with_context(|| format!("no feed at {feed}"))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BlockInfo {
    pub id: u64,
    pub timestamp_ms: u64,
    /// Includes the block's clock tx.
    pub public: usize,
    pub private: usize,
}

/// A program's image id, as risc0 prints a digest (each word little-endian, in hex).
pub fn hex_id(id: &[u32; 8]) -> String {
    id.iter().flat_map(|w| w.to_le_bytes()).map(|b| format!("{b:02x}")).collect()
}

/// The image id of a guest ELF.
pub fn image_id(elf: &'static [u8]) -> Result<[u32; 8]> {
    Ok(Program::new(Cow::Borrowed(elf))?.id())
}

pub fn feed_id(oracle: AccountId, publisher: AccountId, name: &str) -> AccountId {
    bosphorus_oracle::feed_id(&oracle, &publisher, name)
}
