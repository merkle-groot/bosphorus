//! `token`: a fungible token for LEZ v0.4, shaped like the native token (design §2.1).
//!
//! One program instance per asset; the instance's header address is the token's identity.
//! Balances are this program's actor state on the holder's own account, `u128 LE` with the native
//! codec (`0` ⇒ empty state), so private accounts hold them with no extra work.
//!
//! The first three message variants are borsh-identical to `lee_core::native_token::Message`, so a
//! caller moves the native token and any instance with the same bytes: `Transfer` debits the
//! authorised receiver and credits `to` by an async `Credit`, which only this program may send.

use borsh::{BorshDeserialize, BorshSerialize};
use lee_core::{
    account::{AccountId, Actor},
    program::{PdaSeed, SyncMessage},
};
use risc0_zkvm::sha::{Impl, Sha256 as _};

pub use lee_core::native_token::{decode_balance, encode_balance};

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum Message {
    /// At `(from, token)`, which must be authorised: a signer, a private account with its `ask`,
    /// or a PDA of the sender's program (`pda_seeds`).
    Transfer { to: AccountId, amount: u128 },
    /// At `(to, token)`, from this program only.
    Credit(u128),
    /// Replies the receiver's state to its sender, as the native token does.
    ReadState,
    /// At `(instance, token)`: the instance's own header account, which must sign, so only whoever
    /// created the header can initialise it (no front-running). Writes the config.
    Init { mint_authority: AccountId, decimals: u8 },
    /// At `(authority, token)`, which must be authorised; the config checks it's the mint authority.
    Mint { to: AccountId, amount: u128 },
    /// At the config, from this program: write once, from the instance's header.
    InitConfig(Config),
    /// At the config, from this program: `authority` mints `amount` to `to`.
    MintBy { authority: AccountId, to: AccountId, amount: u128 },
}

/// Lives in `(config_id(instance), token)`.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Config {
    pub mint_authority: AccountId,
    pub decimals: u8,
    pub total_supply: u128,
}

pub fn config_seed() -> PdaSeed {
    let digest = Impl::hash_bytes(b"/bosphorus/v1/token/config");
    PdaSeed::new(digest.as_bytes().try_into().expect("sha256 is 32 bytes"))
}

pub fn config_id(token: &AccountId) -> AccountId {
    AccountId::for_public_pda(token, &config_seed())
}

/// A transfer of `asset` (a token instance or the native token: same bytes) out of `from`, which
/// the sender authorises by `seed` (one of its PDAs) or by attaching its grant over `from`.
pub fn transfer(asset: AccountId, from: AccountId, to: AccountId, amount: u128, seed: Option<PdaSeed>) -> SyncMessage {
    let message = SyncMessage::new(Actor::new(from, asset), &Message::Transfer { to, amount });
    match seed {
        Some(seed) => message.with_pda_seeds([seed]),
        None => message.with_grants([Actor::new(from, asset)]),
    }
}
