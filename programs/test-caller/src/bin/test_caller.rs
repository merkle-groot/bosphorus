//! Sends `token` a transfer of `amount` from `from` to `to`, claiming `from` is `PDA(self, seed)`.
//! The runtime authorises the debit only if that's true.

use bosphorus_token::transfer;
use lee_core::{
    account::AccountId,
    program::{PdaSeed, ReceiveInput, Response},
};

lee_core::actor_entrypoint!(handle);

fn handle(_input: &ReceiveInput, (token, seed, amount, from, to): (AccountId, [u8; 32], u128, AccountId, AccountId)) -> Response {
    Response::keep_state().send(transfer(token, from, to, amount, Some(PdaSeed::new(seed))))
}
