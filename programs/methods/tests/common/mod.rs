//! In-process chain for the essential tests: a `V03State`, real guests, signed public txs.

#![allow(dead_code, unused_imports, reason = "each test binary uses a different subset")]

pub mod private;
pub mod world;

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
};

use anyhow::{Context as _, Result};
use borsh::BorshSerialize;
use lee::{
    AccountId, Actor, Authority, PublicAccountEvidence, PublicTransaction, V03State, ValidatedStateDiff,
    program::Program,
    public_transaction::{Message, WitnessSet},
    signature::{PublicAccountSecret, Signer, initial_key, public_account_id},
};
use lee_core::{
    program::{PROGRAM_LOADER_ACCOUNT_ID, PdaSeed, ProgramHeader},
    signing_key::KeyType,
};
use program_loader_core::{LoaderActorState as _, Message as LoaderMessage, ProgramSegment};

pub type Key = PublicAccountSecret;

pub fn key(tag: u8) -> Key {
    PublicAccountSecret::new([tag; 32])
}

pub fn addr(key: &Key) -> AccountId {
    public_account_id(key)
}

#[derive(Clone)]
pub struct Chain {
    pub state: V03State,
    /// Block timestamp (ms) for the next tx.
    pub now: u64,
    block: u64,
    /// What admits a fresh public account the tests use: the keys of `key(0..64)`, and the PDAs
    /// registered with [`Chain::pda`].
    known: HashMap<AccountId, PublicAccountEvidence>,
}

impl Chain {
    pub fn new() -> Self {
        let known = (0..64).map(key).map(|k| (addr(&k), PublicAccountEvidence::Key(initial_key(&k)))).collect();
        Self { state: V03State::new(), now: 1_000_000, block: 1, known }
    }

    /// `PDA(program, seed)`, which txs then declare with its evidence while it's fresh.
    pub fn pda(&mut self, program: AccountId, seed: PdaSeed) -> AccountId {
        let id = AccountId::for_public_pda(&program, &seed);
        self.known.insert(id, PublicAccountEvidence::Pda { program, seed });
        id
    }

    /// Deploys `elf` the way a real deploy does: segments once, then an immutable header signed by
    /// `owner`, whose address becomes the program instance's id.
    pub fn deploy(&mut self, elf: &'static [u8], owner: &Key) -> AccountId {
        let user_elf = Program::new(Cow::Borrowed(elf)).unwrap().user_elf().unwrap();
        let chunks: Vec<&[u8]> = user_elf.chunks(program_loader_core::MAX_SEGMENT_DATA_LEN).collect();
        let keys: Vec<Key> = (0..chunks.len())
            .map(|i| {
                let mut bytes = *owner.value();
                bytes[0] ^= 0xFF;
                bytes[1] = bytes[1].wrapping_add(u8::try_from(i).unwrap());
                PublicAccountSecret::new(bytes)
            })
            .collect();
        let ids: Vec<AccountId> = keys.iter().map(addr).collect();
        // Linked tail to head.
        for i in (0..chunks.len()).rev() {
            let write = LoaderMessage::WriteSegment { bytecode: chunks[i].to_vec(), next_segment: ids.get(i + 1).copied() };
            let to = Actor::new(ids[i], PROGRAM_LOADER_ACCOUNT_ID);
            self.send(to, &[], &[&keys[i]], write).expect("write segment");
        }
        self.instance(ids[0], owner)
    }

    /// Another instance on segments that are already uploaded (S5).
    pub fn instance(&mut self, first_segment: AccountId, owner: &Key) -> AccountId {
        self.instance_with(first_segment, owner, true)
    }

    /// An instance whose header is mutable unless `immutable` (it could be pointed at new bytecode).
    pub fn instance_with(&mut self, first_segment: AccountId, owner: &Key, immutable: bool) -> AccountId {
        let header = Actor::new(addr(owner), PROGRAM_LOADER_ACCOUNT_ID);
        self.send(header, &[], &[owner], LoaderMessage::CreateHeader { first_segment, immutable }).expect("create header");
        addr(owner)
    }

    pub fn header(&self, at: AccountId) -> ProgramHeader {
        ProgramHeader::from_loader_actor_state(&self.state_of(at, PROGRAM_LOADER_ACCOUNT_ID)).expect("a header")
    }

    /// A public tx sending `message` to `to`. `actors` are the other public actors it reaches
    /// (`to` is declared too); each one on a signer's account is declared a signer, so the root
    /// holds its grant. Fresh accounts get their evidence from [`Chain::known`]. Fee-exempt (fees
    /// are charged by the sequencer, not `V03State`). Commits only on success, and returns the
    /// charged cycles (the sequencer's gas, S1).
    pub fn send<M: BorshSerialize>(&mut self, to: Actor, actors: &[Actor], signers: &[&Key], message: M) -> Result<u64> {
        let signer_ids: Vec<AccountId> = signers.iter().map(|k| addr(k)).collect();
        let mut declared = vec![to];
        for actor in actors {
            if !declared.contains(actor) {
                declared.push(*actor);
            }
        }
        let public_actors: Vec<(Actor, Authority)> = declared
            .iter()
            .map(|a| (*a, if signer_ids.contains(&a.account_id) { Authority::Signer } else { Authority::None }))
            .collect();
        let nonces: BTreeMap<AccountId, _> = signer_ids.iter().map(|id| (*id, self.state.get_account_by_id(*id).nonce)).collect();
        let evidence = self.evidence(&declared, &signer_ids);
        let message = Message::new(to, Program::serialize_message(message)?, public_actors, nonces.clone(), None, evidence);
        let signers: Vec<Signer> = signers
            .iter()
            .map(|k| Signer::new(k, nonces[&addr(k)], KeyType::Schnorr, KeyType::Schnorr))
            .collect();
        let witness_set = WitnessSet::sign(&message, &self.state.zone(), &signers);
        let tx = PublicTransaction::new(message, witness_set);
        let (diff, charge) = ValidatedStateDiff::from_public_transaction_with_cycle_budget(
            &tx,
            &self.state,
            self.block,
            self.now,
            lee::program::DEFAULT_PUBLIC_CYCLE_BUDGET,
        )
        .context("tx failed")?;
        drop(self.state.apply_state_diff(diff));
        self.block += 1;
        Ok(charge.cycles)
    }

    /// Evidence admitting the fresh accounts among `actors` that the tests know (signers bring
    /// their own).
    pub fn evidence(&self, actors: &[Actor], signers: &[AccountId]) -> Vec<PublicAccountEvidence> {
        let mut evidence = vec![];
        let mut seen = vec![];
        for actor in actors {
            let id = actor.account_id;
            if seen.contains(&id) || signers.contains(&id) || self.state.get_account_by_id_ref(id).is_some() {
                continue;
            }
            seen.push(id);
            if let Some(e) = self.known.get(&id) {
                evidence.push(e.clone());
            }
        }
        evidence
    }

    /// The block the next tx lands in.
    pub fn block(&self) -> u64 {
        self.block
    }

    /// The block id for the next tx.
    pub fn next_block(&mut self) -> u64 {
        self.block += 1;
        self.block - 1
    }

    /// `program`'s actor state on `account`.
    pub fn state_of(&self, account: AccountId, program: AccountId) -> Vec<u8> {
        self.state.get_account_by_id(account).data.actor_state(program).to_vec()
    }
}
