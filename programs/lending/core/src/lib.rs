//! `lending`: isolated Morpho-style markets on LEZ v0.4 (design §2.3, §5).
//!
//! Shared by the guest and clients: messages, events, actor state layouts and PDA seeds. The maths
//! is in `bosphorus_core`.
//!
//! An op runs first on the actor of whoever authorises it (the owner, payer or liquidator: its
//! lending actor, `(user, lending)`), which sees only its own state. So every market op carries the
//! full [`MarketParams`]: the market's PDA is derived from their hash, which authenticates them.
//! That root actor derives the deltas from the claims and sends them to the market and position
//! actors, which take them only from this program and check the claims against their own state
//! (the bounds pattern, constraints §6).
//!
//! A *screened* market (`params.pool` set, `design/screened-markets.md`) takes every inflow from
//! the payer's approved lots in that pool, in the same tx (the pool's `Withdraw` into the vault),
//! and pays every outflow into the recipient's market lot there (the pool's `Pay`).

use borsh::{BorshDeserialize, BorshSerialize};
pub use bosphorus_core::{
    Claimed, Health, Interval, IrmParams, Liquidation, LiquidationAmount, MarketOp, MarketState, Position, PositionOp,
    U256, Window,
};
use lee_core::{
    account::{AccountId, Actor},
    native_token::NATIVE_TOKEN_PROGRAM_ID,
    program::{PdaSeed, SyncMessage},
};
use risc0_zkvm::sha::{Impl, Sha256 as _};

pub type MarketId = [u8; 32];
pub type Salt = [u8; 32];

pub const MAX_LLTVS: usize = 32;
pub const MAX_IRMS: usize = 8;
pub const MAX_ASSETS: usize = 16;

/// Immutable per market; `market_id = SHA256(borsh(params))`.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct MarketParams {
    /// Token instance, or `0x00…00` for the native token.
    pub loan_asset: AccountId,
    pub collateral_asset: AccountId,
    /// The program answering `bosphorus_oracle::Message::Check` at `oracle_feed`.
    pub oracle_program: AccountId,
    pub oracle_feed: AccountId,
    pub irm: IrmParams,
    /// WAD.
    pub lltv: u128,
    /// ms. Checked against the end of each tx's validity window.
    pub max_price_age: u64,
    /// A screened market's pool instance (`bosphorus_pool`): inflows from its lots, outflows into them.
    pub pool: Option<AccountId>,
}

impl MarketParams {
    pub fn id(&self) -> MarketId {
        sha256(&borsh::to_vec(self).expect("borsh serialization is infallible"))
    }

    /// The instances `create_market` needs enabled: loan then collateral, without the native
    /// token (built in) and without repeats, then the pool if screened (it moves the vaults'
    /// tokens, so it's trusted like a token).
    pub fn checked_assets(&self) -> Vec<AccountId> {
        let mut assets = vec![];
        for asset in [Some(self.loan_asset), Some(self.collateral_asset), self.pool].into_iter().flatten() {
            if asset != NATIVE_TOKEN_PROGRAM_ID && !assets.contains(&asset) {
                assets.push(asset);
            }
        }
        assets
    }

    /// A screened market's pool accounts for `asset`: `[pool_config, escrow]`.
    pub fn pool_accounts(&self, asset: &AccountId) -> Option<[AccountId; 2]> {
        self.pool.map(|pool| [bosphorus_pool::config_id(&pool), bosphorus_pool::escrow_id(&pool, asset)])
    }
}

/// How a screened market's inflow is paid: lots of the payer's in the market's pool, summing to the
/// op's amount exactly, under `root` (`bosphorus_pool::Instruction::Withdraw`).
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Funding {
    pub spends: Vec<bosphorus_pool::Spend>,
    pub root: bosphorus_pool::Hash,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Config {
    pub admin: AccountId,
    /// Receives `pending_fee_shares` (`claim_fees`, Phase 3).
    pub fee_recipient: AccountId,
    pub enabled_lltvs: Vec<u128>,
    pub enabled_irms: Vec<IrmParams>,
    /// Asset instances (token or pool headers) markets may use; the native token is always
    /// allowed. A program can't read a header on v0.4, so the admin checks each instance's
    /// bytecode and immutability before enabling it (findings F1).
    pub enabled_assets: Vec<AccountId>,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Market {
    pub params: MarketParams,
    pub state: MarketState,
}

/// This program's actor state on every lending account. The tag stops one kind being passed off as
/// another (a market as a position, say).
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
#[allow(clippy::large_enum_variant, reason = "decoded once per apply; boxing changes nothing on chain")]
pub enum Shard {
    Config(Config),
    Market(Market),
    Position(Position),
}

/// The client's claims for a health check: the oracle price and the borrow ratio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct HealthClaim {
    pub price: Interval<U256>,
    pub rb: Interval<u128>,
    pub window: Window,
}

/// Where a position lives: a PDA of the owner and a salt, or held on the owner's own account (E9:
/// a lender keeps its shares in this program's actor state on its private account).
#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum Holding {
    Position(Salt),
    Held,
}

/// Where each message runs is in its doc. "Signs" means the receiver is authorised: a signer, a
/// private account with its `ask`, or a PDA. A user's op runs at its lending actor
/// `(user, lending)`, and needs the user's grants over what it pays with: `(user, asset)` for a
/// transfer, `(user, pool)` for a screened market's lots.
///
/// Screened markets: inflows need `funding` (exactly when screened); the payer spends its lots.
/// Outflows credit `to`'s market lot.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum Message {
    /// At `(instance, lending)`: this program's header account, which must sign, so only the
    /// header's key can initialise. Writes the config.
    Init { admin: AccountId, fee_recipient: AccountId },
    /// At the config, with the admin's grant.
    EnableLltv { lltv: u128 },
    /// At the config, with the admin's grant.
    EnableIrm { irm: IrmParams },
    /// At the config, with the admin's grant.
    SetFeeRecipient { fee_recipient: AccountId },
    /// At the config, with the admin's grant. Lets markets use this asset (or pool) instance.
    EnableAsset { asset: AccountId },
    /// At the config, with the admin's grant. The market accrues at the old fee first.
    SetFee { params: MarketParams, fee: u128, window: Window },
    /// At the config. Permissionless for enabled LLTVs, IRMs and assets.
    CreateMarket { params: MarketParams, window: Window },
    /// At `(payer, lending)`, which signs. On behalf of any `position`, or into the payer's own
    /// account (a lender may hold its shares there, E9).
    Supply { params: MarketParams, assets: u128, rs: Interval<u128>, window: Window, funding: Option<Funding>, position: AccountId },
    /// At `(owner, lending)`, which signs. Pays `to`.
    Withdraw { params: MarketParams, shares: u128, holding: Holding, rs: Interval<u128>, window: Window, to: AccountId },
    /// At `(payer, lending)`, which signs. On behalf of any `position`; the market isn't touched,
    /// so the client checks it exists.
    SupplyCollateral { params: MarketParams, assets: u128, funding: Option<Funding>, position: AccountId },
    /// At `(owner, lending)`, which signs. Without `health`, the position must hold no debt (so a
    /// dead oracle can't lock debt-free collateral). Pays `to`.
    WithdrawCollateral { params: MarketParams, assets: u128, holding: Holding, health: Option<HealthClaim>, to: AccountId },
    /// At `(owner, lending)`, which signs. Never held: the holder of a private account's keys can
    /// re-version it, so held debt couldn't be liquidated (Option 2 §2). Pays `to`.
    Borrow { params: MarketParams, assets: u128, salt: Salt, health: HealthClaim, to: AccountId },
    /// At `(payer, lending)`, which signs. On behalf of any `position`. Pays `⌈shares · rb.hi⌉`;
    /// the overpayment (the claim's width and projected interest) lowers the market's borrow
    /// assets, and once those reach zero it sits unowned in the loan vault.
    Repay { params: MarketParams, shares: u128, rb: Interval<u128>, window: Window, funding: Option<Funding>, position: AccountId },
    /// At `(liquidator, lending)`, which signs. Permissionless. `claimed` must be the position's
    /// exact contents; it must be unhealthy at `(price.hi, rb.lo)`. The liquidator pays the repaid
    /// assets and `to` receives the seized collateral.
    Liquidate {
        params: MarketParams,
        claimed: Claimed,
        amount: LiquidationAmount,
        price: Interval<U256>,
        rb: Interval<u128>,
        window: Window,
        funding: Option<Funding>,
        position: AccountId,
        to: AccountId,
    },
    /// At the config. Permissionless: moves `shares` of the market's pending fee shares into the
    /// fee recipient's (zero-salt) position.
    ClaimFees { params: MarketParams, recipient: AccountId, shares: u128 },
    /// The messages below come from this program only.
    /// At the config, from the header: write once.
    InitConfig(Config),
    /// At a market, from the config: write once.
    CreateMarketAt { params: MarketParams, t: u64 },
    /// At a market: accrue to `t`, check the op's claim, apply it.
    Market { market_id: MarketId, t: u64, op: MarketOp },
    /// At a position: belongs to `market_id` (or is empty), then apply.
    Position { market_id: MarketId, op: PositionOp },
}

impl Message {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Init { .. } => "init",
            Self::EnableLltv { .. } => "enable_lltv",
            Self::EnableIrm { .. } => "enable_irm",
            Self::SetFeeRecipient { .. } => "set_fee_recipient",
            Self::SetFee { .. } => "set_fee",
            Self::CreateMarket { .. } => "create_market",
            Self::Supply { .. } => "supply",
            Self::Withdraw { .. } => "withdraw",
            Self::SupplyCollateral { .. } => "supply_collateral",
            Self::WithdrawCollateral { health: None, .. } => "withdraw_collateral_no_price",
            Self::WithdrawCollateral { .. } => "withdraw_collateral",
            Self::Borrow { .. } => "borrow",
            Self::Repay { .. } => "repay",
            Self::Liquidate { .. } => "liquidate",
            Self::ClaimFees { .. } => "claim_fees",
            Self::EnableAsset { .. } => "enable_asset",
            Self::InitConfig(_) | Self::CreateMarketAt { .. } | Self::Market { .. } | Self::Position { .. } => "internal",
        }
    }
}

/// `ProgramEvent { selector: SHA256("lending::<Name>")[..8], data: borsh(event) }`. Never contains
/// an owner or a payout account. Emitted by the op's root actor, so a private user's are never
/// published (S6).
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum Event {
    MarketCreated { market_id: MarketId, params: MarketParams },
    Supply { market_id: MarketId, position: AccountId, assets: u128, shares: u128 },
    Withdraw { market_id: MarketId, position: AccountId, assets: u128, shares: u128 },
    SupplyCollateral { market_id: MarketId, position: AccountId, assets: u128 },
    WithdrawCollateral { market_id: MarketId, position: AccountId, assets: u128 },
    Borrow { market_id: MarketId, position: AccountId, assets: u128, shares: u128 },
    Repay { market_id: MarketId, position: AccountId, assets: u128, shares: u128 },
    /// The written-off assets are only known to the market's apply; `bad_shares` is the debt burnt.
    Liquidate { market_id: MarketId, position: AccountId, liquidation: Liquidation },
    FeesClaimed { market_id: MarketId, position: AccountId, shares: u128 },
}

impl Event {
    pub fn name(&self) -> &'static str {
        match self {
            Self::MarketCreated { .. } => "MarketCreated",
            Self::Supply { .. } => "Supply",
            Self::Withdraw { .. } => "Withdraw",
            Self::SupplyCollateral { .. } => "SupplyCollateral",
            Self::WithdrawCollateral { .. } => "WithdrawCollateral",
            Self::Borrow { .. } => "Borrow",
            Self::Repay { .. } => "Repay",
            Self::Liquidate { .. } => "Liquidate",
            Self::FeesClaimed { .. } => "FeesClaimed",
        }
    }

    pub fn selector(&self) -> [u8; 8] {
        let digest = sha256(format!("lending::{}", self.name()).as_bytes());
        digest[..8].try_into().expect("8 bytes")
    }
}

// ---- seeds and accounts ----------------------------------------------------------------------

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Impl::hash_bytes(bytes).as_bytes().try_into().expect("sha256 is 32 bytes")
}

fn seed(domain: &[u8], parts: &[&[u8]]) -> PdaSeed {
    let mut bytes = domain.to_vec();
    for part in parts {
        bytes.extend_from_slice(part);
    }
    PdaSeed::new(sha256(&bytes))
}

pub fn config_seed() -> PdaSeed {
    seed(b"/bosphorus/v1/lending/config", &[])
}

pub fn market_seed(market_id: &MarketId) -> PdaSeed {
    seed(b"/bosphorus/v1/lending/market/", &[market_id])
}

pub fn loan_vault_seed(market_id: &MarketId) -> PdaSeed {
    seed(b"/bosphorus/v1/lending/loan-vault/", &[market_id])
}

pub fn collateral_vault_seed(market_id: &MarketId) -> PdaSeed {
    seed(b"/bosphorus/v1/lending/coll-vault/", &[market_id])
}

/// Design §4: `SHA256("/bosphorus/v1/Position/" ‖ market_id ‖ owner ‖ salt)`. Public owners use a
/// zero salt; private owners must not (their root account id is computable by anyone who has
/// paid them).
pub fn position_seed(market_id: &MarketId, owner: &AccountId, salt: &Salt) -> PdaSeed {
    seed(b"/bosphorus/v1/Position/", &[market_id, owner.as_ref(), salt])
}

/// The accounts of one market under a `lending` instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarketAccounts {
    pub market: AccountId,
    pub loan_vault: AccountId,
    pub collateral_vault: AccountId,
}

impl MarketAccounts {
    pub fn new(lending: &AccountId, market_id: &MarketId) -> Self {
        Self {
            market: AccountId::for_public_pda(lending, &market_seed(market_id)),
            loan_vault: AccountId::for_public_pda(lending, &loan_vault_seed(market_id)),
            collateral_vault: AccountId::for_public_pda(lending, &collateral_vault_seed(market_id)),
        }
    }
}

pub fn config_id(lending: &AccountId) -> AccountId {
    AccountId::for_public_pda(lending, &config_seed())
}

pub fn position_id(lending: &AccountId, market_id: &MarketId, owner: &AccountId, salt: &Salt) -> AccountId {
    AccountId::for_public_pda(lending, &position_seed(market_id, owner, salt))
}

/// A screened inflow: the pool's `Withdraw` of `funding` from `payer`'s lots into `vault`, with the
/// payer's grant over its lots.
pub fn pool_withdraw(pool: AccountId, asset: AccountId, payer: AccountId, vault: AccountId, funding: Funding) -> SyncMessage {
    let holder = Actor::new(payer, pool);
    let Funding { spends, root } = funding;
    SyncMessage::new(holder, &bosphorus_pool::Message::Withdraw { asset, spends, root, to: vault }).with_grants([holder])
}

/// A screened outflow: `amount` from `vault` (authorised by `seed`) into the pool's escrow, and
/// the pool's `Pay` into `to`'s market lot.
pub fn pool_pay(pool: AccountId, asset: AccountId, vault: AccountId, seed: PdaSeed, to: AccountId, amount: u128) -> [SyncMessage; 2] {
    let escrow = bosphorus_pool::escrow_id(&pool, &asset);
    let config = Actor::new(bosphorus_pool::config_id(&pool), pool);
    [
        transfer(asset, vault, escrow, amount, Some(seed)),
        SyncMessage::new(config, &bosphorus_pool::Message::Pay { asset, amount, holder: to }),
    ]
}

/// A transfer of `asset` (native or a token instance: same message bytes, design §2.1). `seed`
/// authorises a debit from one of the sender's PDAs; without it the sender attaches its grant.
pub fn transfer(asset: AccountId, from: AccountId, to: AccountId, amount: u128, seed: Option<PdaSeed>) -> SyncMessage {
    bosphorus_token::transfer(asset, from, to, amount, seed)
}
