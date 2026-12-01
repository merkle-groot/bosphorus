//! `faucet`: test tokens and gas for newcomers (onboarding). One instance per deployment; its
//! config lists a fixed drop per asset and a cooldown. A claim pays the drop to an account of the
//! claimer's choice, at most once per cooldown per (claimer, asset):
//! - a token drop is minted: the token's `mint_authority` is this instance's mint PDA, which the
//!   faucet authorises through `pda_seeds` on the `Mint` it sends;
//! - a native drop (gas) is paid out of this instance's native custody PDA, funded by plain native
//!   transfers.
//!
//! The claimer's last claim per asset is the faucet's actor state on the claimer's own account, so
//! a private claimer's record stays private. (Fresh accounts can always claim again; the cooldown
//! only stops casual repeats.)

use borsh::{BorshDeserialize, BorshSerialize};
use lee_core::{
    account::{AccountId, Actor},
    native_token::{self, NATIVE_TOKEN_PROGRAM_ID},
    program::{PdaSeed, SyncMessage},
};
use risc0_zkvm::sha::{Impl, Sha256 as _};

/// At most this many assets per faucet (keeps the config small).
pub const MAX_DROPS: usize = 8;
/// A claim's timestamp window, `[t, t + CLAIM_WINDOW_MS)`: the claim must land within it.
pub const CLAIM_WINDOW_MS: u64 = 10 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Drop {
    /// A token instance, or `NATIVE_TOKEN_PROGRAM_ID` for gas.
    pub asset: AccountId,
    pub amount: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum Message {
    /// At `(instance, faucet)`: this program's own header account, which must sign, so only
    /// whoever created the header can initialise it. Writes the config.
    Init { drops: Vec<Drop>, cooldown_ms: u64 },
    /// At `(claimer, faucet)`, which signs; its state is the claimer's [`Record`]. Pays the drop to
    /// `to`. `amount` and `cooldown_ms` are claims the config checks; `t` is the claimed time,
    /// checked by the window.
    Claim { asset: AccountId, amount: u128, cooldown_ms: u64, t: u64, to: AccountId },
    /// At the config, from the header: write once.
    InitConfig(Config),
    /// At the config, from this program: the claimed drop and cooldown are the configured ones.
    CheckDrop { asset: AccountId, amount: u128, cooldown_ms: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Config {
    pub drops: Vec<Drop>,
    pub cooldown_ms: u64,
}

impl Config {
    pub fn drop_of(&self, asset: &AccountId) -> Option<u128> {
        self.drops.iter().find(|d| d.asset == *asset).map(|d| d.amount)
    }
}

/// A claimer's last claim time (ms) per asset: the faucet's actor state on the claimer's account.
#[derive(Debug, Clone, Default, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Record {
    pub last: Vec<(AccountId, u64)>,
}

impl Record {
    pub fn last_claim(&self, asset: &AccountId) -> Option<u64> {
        self.last.iter().find(|(a, _)| a == asset).map(|(_, t)| *t)
    }

    /// When `asset` can next be claimed, given the cooldown (0: now).
    pub fn next_claim(&self, asset: &AccountId, cooldown_ms: u64) -> u64 {
        self.last_claim(asset).map_or(0, |t| t.saturating_add(cooldown_ms))
    }
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Impl::hash_bytes(bytes).as_bytes().try_into().expect("sha256 is 32 bytes")
}

fn seed(tag: &[u8]) -> PdaSeed {
    PdaSeed::new(sha256(tag))
}

pub fn config_seed() -> PdaSeed {
    seed(b"/bosphorus/v1/faucet/config")
}

pub fn mint_seed() -> PdaSeed {
    seed(b"/bosphorus/v1/faucet/mint")
}

pub fn custody_seed() -> PdaSeed {
    seed(b"/bosphorus/v1/faucet/custody")
}

pub fn config_id(faucet: &AccountId) -> AccountId {
    AccountId::for_public_pda(faucet, &config_seed())
}

/// The `mint_authority` to give a token this faucet drops.
pub fn mint_authority(faucet: &AccountId) -> AccountId {
    AccountId::for_public_pda(faucet, &mint_seed())
}

/// Holds the native drops; fund it with native transfers.
pub fn custody_id(faucet: &AccountId) -> AccountId {
    AccountId::for_public_pda(faucet, &custody_seed())
}

pub fn is_native(asset: &AccountId) -> bool {
    *asset == NATIVE_TOKEN_PROGRAM_ID
}

/// The message that pays a drop to `to`: a transfer out of the native custody, or a mint by the
/// mint PDA (the token's config checks it is the mint authority).
pub fn payout(faucet: &AccountId, asset: AccountId, to: AccountId, amount: u128) -> SyncMessage {
    if is_native(&asset) {
        return native_token::custody_transfer(custody_id(faucet), custody_seed(), to, amount);
    }
    let authority = Actor::new(mint_authority(faucet), asset);
    SyncMessage::new(authority, &bosphorus_token::Message::Mint { to, amount }).with_pda_seeds([mint_seed()])
}

/// The actors a claim reaches, root first: the claimer's record, the config, then the payout's
/// (the custody's and `to`'s native balances, or the mint PDA, the token's config and `to`).
pub fn claim_actors(faucet: &AccountId, asset: &AccountId, claimer: AccountId, to: AccountId) -> Vec<Actor> {
    let mut out = vec![Actor::new(claimer, *faucet), Actor::new(config_id(faucet), *faucet)];
    if is_native(asset) {
        out.push(Actor::native_balance(custody_id(faucet)));
    } else {
        out.push(Actor::new(mint_authority(faucet), *asset));
        out.push(Actor::new(bosphorus_token::config_id(asset), *asset));
    }
    out.push(Actor::new(to, *asset));
    out
}
