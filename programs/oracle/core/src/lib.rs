//! `oracle`: push price feeds (design §2.2).
//!
//! A feed is this program's actor state on a PDA of the publisher and name. A consumer can't read
//! another program's state on v0.4, so `lending` sends the feed a [`Message::Check`] with its claim:
//! the feed asserts it and the tx fails otherwise (`inspect` did this on v0.3.1). Any program
//! answering `Check` this way can serve as an oracle.

use borsh::{BorshDeserialize, BorshSerialize};
pub use bosphorus_core::U256;
use bosphorus_core::Interval;
use lee_core::{account::AccountId, program::PdaSeed};
use risc0_zkvm::sha::{Impl, Sha256 as _};

/// `Publish` sets the window `[timestamp, timestamp + PUBLISH_WINDOW_MS)`: a publisher can't
/// post-date a price, and a delayed publish expires. 10 min outlasts all but the longest testnet
/// stalls (findings F3); a late publish still carries its own timestamp, so lending sees its real age.
pub const PUBLISH_WINDOW_MS: u64 = 10 * 60_000;
pub const MAX_NAME_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub enum Message {
    /// At `(publisher, oracle)`, which signs and is fixed for the feed's lifetime.
    CreateFeed { name: String },
    /// At the feed. The publisher signs (the tx declares `(publisher, oracle)` a signer).
    /// `timestamp` is in ms and must be newer than the last one.
    Publish { price: U256, timestamp: u64 },
    /// At the feed, from anyone: the price is inside `claim` and no older than `max_age` at
    /// `window_end` (`bosphorus_core::claims::check_price`).
    Check { claim: Interval<U256>, max_age: u64, window_end: u64 },
    /// At the feed, from this program: write once.
    Create { publisher: AccountId },
}

/// The feed's actor state. Fixed size (80 bytes borsh).
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct Feed {
    /// Loan-asset base units per collateral-asset base unit × 1e36 (`bosphorus_core::scale_price`).
    pub price: U256,
    /// ms; 0 until the first publish.
    pub updated_at: u64,
    pub round: u64,
    pub publisher: AccountId,
}

/// `SHA256("/bosphorus/v1/oracle/feed/" ‖ publisher ‖ name)`. Keying by publisher stops anyone
/// squatting a feed name with their own publisher.
pub fn feed_seed(publisher: &AccountId, name: &str) -> PdaSeed {
    let mut bytes = b"/bosphorus/v1/oracle/feed/".to_vec();
    bytes.extend_from_slice(publisher.as_ref());
    bytes.extend_from_slice(name.as_bytes());
    PdaSeed::new(Impl::hash_bytes(&bytes).as_bytes().try_into().expect("sha256 is 32 bytes"))
}

pub fn feed_id(oracle: &AccountId, publisher: &AccountId, name: &str) -> AccountId {
    AccountId::for_public_pda(oracle, &feed_seed(publisher, name))
}
