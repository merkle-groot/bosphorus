//! One tx as the v0.4 wallet takes it: the actors it reaches (`AccountMention`s), which one the
//! message goes to (the root), and the programs a private one proves.
//!
//! A mention of a public account signs when it authorises and this wallet holds the key; a mention
//! of one of this wallet's private accounts proves with its `ask` when it authorises, and the root
//! then holds the grant over that actor. Payouts to this wallet's private accounts go to a fresh
//! blinded address, opened by the account's witness, so the published tx never names the account.

use lee::{AccountId, program::Program};
use lee_core::program::PdaSeed;
use wallet::{AccountIdentity, AccountMention};

use crate::Holder;

#[derive(Clone)]
pub struct Tx {
    pub(crate) mentions: Vec<AccountMention>,
    pub(crate) root: usize,
    /// Every program a message of this tx reaches, with the bytecode this client proves it with.
    pub(crate) programs: Vec<(AccountId, &'static [u8])>,
}

impl Tx {
    /// A tx whose message goes to `holder`'s actor under `program`, authorised by it.
    pub fn root(holder: Holder, program: AccountId) -> Self {
        let mut tx = Self { mentions: vec![], root: 0, programs: vec![] };
        tx.sign(holder, program);
        tx
    }

    /// A tx whose message goes to the public, non-signing actor `(id, program)` (a config, a feed).
    pub fn root_at(id: AccountId, program: AccountId) -> Self {
        let mut tx = Self { mentions: vec![], root: 0, programs: vec![] };
        tx.read(id, program);
        tx
    }

    /// [`Self::root_at`] for a PDA that may not exist yet: its evidence goes with the tx.
    pub fn root_at_pda(owner: AccountId, seed: PdaSeed, program: AccountId) -> Self {
        let mut tx = Self { mentions: vec![], root: 0, programs: vec![] };
        tx.pda(owner, seed, program);
        tx
    }

    /// `holder`'s actor under `program`, authorising: a public signer, or a private account with
    /// its `ask` whose grant over this actor the root holds.
    pub fn sign(&mut self, holder: Holder, program: AccountId) -> &mut Self {
        let identity = match holder {
            Holder::Public(id) => AccountIdentity::Public(id),
            Holder::Private(id) => AccountIdentity::PrivateOwned(id),
        };
        self.mentions.push(identity.select_program_actor_state(program));
        self
    }

    /// A public actor the tx reaches without its authorisation.
    pub fn read(&mut self, id: AccountId, program: AccountId) -> &mut Self {
        self.mentions.push(AccountIdentity::PublicNoSign(id).select_program_actor_state(program));
        self
    }

    /// `PDA(owner, seed)`'s actor under `program`, admitted by its evidence while it is fresh.
    pub fn pda(&mut self, owner: AccountId, seed: PdaSeed, program: AccountId) -> &mut Self {
        let identity = AccountIdentity::PublicPda { program: owner, seed };
        self.mentions.push(identity.select_program_actor_state(program).without_authorization());
        self
    }

    /// One of this wallet's private accounts, updated but not authorising (it receives).
    pub fn receive(&mut self, id: AccountId, program: AccountId) -> &mut Self {
        self.mentions.push(AccountIdentity::PrivateOwned(id).select_program_actor_state(program).without_authorization());
        self
    }

    /// The address to pay `to` at under `program`: a public account as is; one of this wallet's
    /// private accounts under a fresh blinded address its witness opens (a canonical one would be
    /// published in the payout's message).
    pub fn pay_to(&mut self, to: Holder, program: AccountId) -> AccountId {
        match to {
            Holder::Public(id) => {
                self.read(id, program);
                id
            }
            Holder::Private(id) => {
                let opening: [u8; 32] = rand::random();
                let mut mention = AccountIdentity::PrivateOwned(id).select_program_actor_state(program).without_authorization();
                mention.address_openings.insert(opening);
                self.mentions.push(mention);
                id.blinded(&opening)
            }
        }
    }

    /// A program a message reaches (the native token needs none).
    pub fn program(&mut self, id: AccountId, elf: &'static [u8]) -> &mut Self {
        if id != lee::native_token::NATIVE_TOKEN_PROGRAM_ID && !self.programs.iter().any(|(p, _)| *p == id) {
            self.programs.push((id, elf));
        }
        self
    }

    /// This wallet's private accounts in the tx, once each.
    pub fn private(&self) -> Vec<AccountId> {
        let mut ids = vec![];
        for m in &self.mentions {
            if let AccountIdentity::PrivateOwned(id) = m.identity
                && !ids.contains(&id)
            {
                ids.push(id);
            }
        }
        ids
    }

    pub fn is_private(&self) -> bool {
        !self.private().is_empty()
    }

    pub(crate) fn serialize<M: borsh::BorshSerialize>(message: M) -> anyhow::Result<Vec<u8>> {
        Ok(Program::serialize_message(message)?)
    }
}
