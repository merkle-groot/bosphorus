//! `pool`: screened deposits, Privacy Pools on LEZ v0.4 (E10).
//!
//! A public account deposits into a per-asset escrow; the deposit's label goes, with the amount,
//! into a lot on the holder's private account (this program's actor state there), and a public
//! record names the depositor. The ASP approves labels into a Merkle tree kept on chain. A
//! withdrawal burns lots and proves, inside the private tx, that each label is under an accepted
//! root, so the payout names no deposit. The depositor can always take a lot back publicly (`Ragequit`).
//!
//! Screened markets (`design/screened-markets.md`): a registered lending instance pays a market's
//! outflows into the holder's one *market lot* of the asset (`Pay`); it spends without a Merkle
//! path, since only this program writes its actor state and only a registered market credits it.
//!
//! Shared by the guest and clients: messages, actor state layouts and PDA seeds. The lot and tree
//! logic is in `bosphorus_provenance`.

use borsh::{BorshDeserialize, BorshSerialize};
pub use bosphorus_provenance::{
    Approved, DEPTH, Hash, Label, Lot, Lots, MAX_APPROVE, MAX_LABELS, MAX_LOTS, MAX_REMOVE, MAX_ROOTS, MAX_SPENDS,
    MerklePath, REMOVED, Removal,
};
use lee_core::{
    account::{AccountId, Actor},
    program::{PdaSeed, SyncMessage},
};
use risc0_zkvm::sha::{Impl, Sha256 as _};

/// Where each message runs is in its doc. "Signs" means the receiver is authorised: a signer, a
/// private account with its `ask`, or a PDA; "with X's grant" means the tx's root holds a grant
/// over `(X, pool)`, which a public signature or a private account's `ask` gives.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum Message {
    /// At `(instance, pool)`: this program's own header account, which must sign, so only the
    /// header's key can initialise. Writes the config and the approved list.
    Init { asp: AccountId },
    /// At the config, with the ASP's grant. Adds up to `MAX_APPROVE` labels to the approved set;
    /// `root` is the set's root after, which the approved list computes. Older roots stay accepted.
    Approve { labels: Vec<Label>, root: Hash },
    /// At the config, with the ASP's grant. Removes up to `MAX_REMOVE` labels, each with its path
    /// in the tree as it stands after the ones before; only `root` stays accepted, so a removed
    /// label stops working at once.
    Remove { removals: Vec<Removal>, root: Hash },
    /// At `(depositor, pool)`, which signs, with the depositor's grant over its `asset` balance.
    /// Moves `amount` into the escrow, writes the public record and credits a lot to `holder` (a
    /// private account, for any privacy). The ASP admits only deposits whose depositor's balance
    /// moved publicly (E10, [`admitted`]).
    Deposit { asset: AccountId, amount: u128, nonce: [u8; 32], holder: AccountId },
    /// At `(holder, pool)`, which signs: burns `spends` from its lots and pays their sum to `to`;
    /// each label must be under `root`, one of the accepted roots, except the market lot's (no
    /// path). `root` is unchecked when every spend is the market lot's.
    Withdraw { asset: AccountId, spends: Vec<Spend>, root: Hash, to: AccountId },
    /// At `(holder, pool)`, which signs, with the depositor's grant. The depositor takes back what
    /// is left of its lot, exactly `amount`, publicly and whether or not approved.
    Ragequit { asset: AccountId, label: Label, amount: u128, depositor: AccountId },
    /// At the config, with the ASP's grant. Lets `lending` (an instance id) pay into market lots,
    /// or stops it.
    SetMarket { lending: AccountId, registered: bool },
    /// At the config, from a registered lending instance, which has moved `amount` of `asset` from
    /// its vault into the escrow in the same tx: merges it into `holder`'s market lot of `asset`.
    Pay { asset: AccountId, amount: u128, holder: AccountId },
    /// The messages below come from this program only.
    /// At the config, from the header: write once.
    InitConfig(Config),
    /// At the approved list, from the header: write once (empty).
    InitApproved,
    /// At the approved list: add, then the root must be `root`.
    ApproveLabels { labels: Vec<Label>, root: Hash },
    /// At the approved list: remove, then the root must be `root`.
    RemoveLabels { removals: Vec<Removal>, root: Hash },
    /// At the config (read only): `root` is accepted.
    CheckRoot { root: Hash },
    /// At a record: write once.
    Record(DepositRecord),
    /// At a record: `depositor` takes the lot back, for this asset, and hasn't before.
    Exit { depositor: AccountId, asset: AccountId },
    /// At a holder: a new lot.
    Credit(Lot),
    /// At a holder: into its market lot.
    Merge(Lot),
}

impl Message {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Init { .. } => "init",
            Self::Approve { .. } => "approve",
            Self::Remove { .. } => "remove",
            Self::Deposit { .. } => "deposit",
            Self::Withdraw { .. } => "withdraw",
            Self::Ragequit { .. } => "ragequit",
            Self::SetMarket { .. } => "set_market",
            Self::Pay { .. } => "pay",
            _ => "internal",
        }
    }
}

/// One lot spent by a withdrawal: never published (a private tx's instruction stays in the proof).
/// `path` is `None` only for the market lot ([`market_label`]).
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Spend {
    pub label: Label,
    pub amount: u128,
    pub path: Option<MerklePath>,
}

/// Lives in `PDA(pool, config_seed())`.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Config {
    pub asp: AccountId,
    /// Accepted roots of the approved set, oldest first (`bosphorus_provenance::push_root`).
    pub roots: Vec<Hash>,
    /// Lending instances that may pay into market lots (`Pay`), at most [`MAX_MARKETS`].
    pub markets: Vec<AccountId>,
}

pub const MAX_MARKETS: usize = 8;

/// Lives in `PDA(pool, record_seed(label))`: public, so the ASP can screen the depositor.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct DepositRecord {
    pub label: Label,
    pub asset: AccountId,
    pub depositor: AccountId,
    pub amount: u128,
    /// Ragequit: the lot went back to the depositor.
    pub exited: bool,
}

/// This program's actor state on every pool account. The tag stops one kind passing as another. A
/// holder's empty state means no lots.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum Shard {
    Config(Config),
    Approved(Approved),
    Record(DepositRecord),
    Lots(Lots),
}

// ---- seeds and accounts ----------------------------------------------------------------------

pub fn sha256(bytes: &[u8]) -> Hash {
    Impl::hash_bytes(bytes).as_bytes().try_into().expect("sha256 is 32 bytes")
}

fn seed(domain: &[u8], parts: &[&[u8]]) -> PdaSeed {
    PdaSeed::new(sha256(&[domain, &parts.concat()].concat()))
}

pub fn config_seed() -> PdaSeed {
    seed(b"/bosphorus/v1/pool/config", &[])
}

pub fn approved_seed() -> PdaSeed {
    seed(b"/bosphorus/v1/pool/approved", &[])
}

pub fn escrow_seed(asset: &AccountId) -> PdaSeed {
    seed(b"/bosphorus/v1/pool/escrow/", &[asset.as_ref()])
}

pub fn record_seed(label: &Label) -> PdaSeed {
    seed(b"/bosphorus/v1/pool/record/", &[label])
}

/// `SHA256("/bosphorus/v1/pool/label/" ‖ pool ‖ asset ‖ depositor ‖ nonce)`.
pub fn deposit_label(pool: &AccountId, asset: &AccountId, depositor: &AccountId, nonce: &[u8; 32]) -> Label {
    sha256(&[b"/bosphorus/v1/pool/label/".as_slice(), pool.as_ref(), asset.as_ref(), depositor.as_ref(), nonce].concat())
}

/// The holder's one market lot of `asset`: `SHA256("/bosphorus/v1/pool/market/" ‖ asset)`. No
/// deposit has it (deposit labels hash another domain), so it has no record and no ragequit.
pub fn market_label(asset: &AccountId) -> Label {
    sha256(&[b"/bosphorus/v1/pool/market/".as_slice(), asset.as_ref()].concat())
}

pub fn config_id(pool: &AccountId) -> AccountId {
    AccountId::for_public_pda(pool, &config_seed())
}

pub fn approved_id(pool: &AccountId) -> AccountId {
    AccountId::for_public_pda(pool, &approved_seed())
}

pub fn escrow_id(pool: &AccountId, asset: &AccountId) -> AccountId {
    AccountId::for_public_pda(pool, &escrow_seed(asset))
}

pub fn record_id(pool: &AccountId, label: &Label) -> AccountId {
    AccountId::for_public_pda(pool, &record_seed(label))
}

/// A transfer of `asset` (native or a token instance: same message bytes). `seed` authorises a
/// debit from one of the sender's PDAs; without it the sender attaches its grant over `from`.
pub fn transfer(asset: AccountId, from: AccountId, to: AccountId, amount: u128, seed: Option<PdaSeed>) -> SyncMessage {
    bosphorus_token::transfer(asset, from, to, amount, seed)
}

/// E10's admission rule. The program can't tell a public depositor from a private one, so only the
/// published tx shows where a deposit came from: the depositor's balance must have moved publicly,
/// i.e. the tx declares `(depositor, asset)` a public signer actor. A deposit from a private
/// account debits inside the proof, so it isn't admitted.
pub fn admitted(deposit: &DepositRecord, public_signers: &[Actor]) -> Result<(), &'static str> {
    if public_signers.contains(&Actor::new(deposit.depositor, deposit.asset)) {
        Ok(())
    } else {
        Err("the depositor's balance didn't move publicly: a private source")
    }
}

/// A deposit found on chain, and whether the ASP may screen it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    pub record: AccountId,
    pub deposit: DepositRecord,
    /// `Err` says why the deposit can't be screened; the ASP never approves it (Ragequit stays open).
    pub admitted: Result<(), &'static str>,
}

/// A holder's lots (an empty state holds none).
pub fn decode_lots(data: &[u8]) -> Result<Lots, String> {
    if data.is_empty() {
        return Ok(Lots::default());
    }
    match borsh::from_slice(data) {
        Ok(Shard::Lots(lots)) => Ok(lots),
        Ok(_) => Err("not a holder's lots".into()),
        Err(e) => Err(format!("not a pool account: {e}")),
    }
}

/// Canonical: no lots is an empty state.
pub fn encode_lots(lots: Lots) -> Vec<u8> {
    if lots.0.is_empty() { vec![] } else { borsh::to_vec(&Shard::Lots(lots)).expect("borsh serialization is infallible") }
}
