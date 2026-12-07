//! Private accounts for in-process tests: keys, funding, and proving/settling a privacy-preserving
//! tx against `V03State`. Proofs are real unless `RISC0_DEV_MODE=1`.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
};

use anyhow::Result;
use borsh::BorshSerialize;
use lee::{
    Account, AccountId, Actor, ActorState, Authority, Placement, PrivacyPreservingTransaction, PublicExecutionContext,
    RootCall, SenderPresentation, TransactionEntry, execute_and_prove,
    privacy_preserving_transaction::{
        Message, WitnessSet,
        circuit::{ProgramCatalog, Simulation},
    },
    program::Program,
    signature::Signer,
    test_utils::no_seal,
};
use lee_core::{
    AuthorizationSecretKey, Commitment, Nullifier, NullifierPublicKey, NullifierSecretKey,
    NullifierWitness, PrivateWitness, ProvingInput, RegularKey, WitnessKind, encryption::ViewingPublicKey,
    signing_key::KeyType,
};

use super::{Chain, Key, addr};

#[derive(Clone)]
pub struct Keys {
    ask: AuthorizationSecretKey,
    d: [u8; 32],
    z: [u8; 32],
}

impl Keys {
    pub fn new(seed: u8) -> Self {
        Self { ask: AuthorizationSecretKey([seed; 32]), d: [seed + 1; 32], z: [seed + 2; 32] }
    }

    pub fn nsk(&self) -> NullifierSecretKey {
        (&self.ask).into()
    }

    pub fn npk(&self) -> NullifierPublicKey {
        NullifierPublicKey::from(&self.nsk())
    }

    pub fn vpk(&self) -> ViewingPublicKey {
        ViewingPublicKey::from_seed(&self.d, &self.z)
    }

    pub fn id(&self) -> AccountId {
        AccountId::for_regular_private_account(&self.npk(), &self.vpk())
    }

    /// Byte strings that would identify this owner if they showed up on chain.
    pub fn identifying_bytes(&self) -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("owner account id", self.id().as_ref().to_vec()),
            ("nullifier public key", self.npk().0.to_vec()),
            ("nullifier secret key", self.nsk().to_vec()),
            ("authorisation key", self.ask.0.to_vec()),
            ("viewing key seed", self.d.to_vec()),
            ("viewing public key (first 32 bytes)", self.vpk().to_bytes()[..32].to_vec()),
        ]
    }
}

/// A private account as its owner tracks it: the keys and the current plaintext.
#[derive(Clone)]
pub struct PrivateAccount {
    pub keys: Keys,
    pub account: Account,
}

impl PrivateAccount {
    /// Spend witness with `ask`, granting its actors under `signer_programs` at the root, or
    /// (`None`) with the nullifier key only: updatable but not authorised.
    pub fn witness(&self, chain: &Chain, signer_programs: Option<&[AccountId]>) -> PrivateWitness {
        let commitment = Commitment::new(&self.keys.id(), &self.account);
        let kind = match signer_programs {
            Some(_) => RegularKey::Authorized(self.keys.ask),
            None => RegularKey::Nullifying(self.keys.nsk()),
        };
        PrivateWitness {
            vpk: self.keys.vpk(),
            random_seed: [7; 32],
            kind: WitnessKind::Regular(kind),
            nullifier: NullifierWitness::Update {
                account: self.account.clone(),
                membership_proof: chain.state.get_proof_for_commitment(&commitment).expect("commitment in state"),
            },
            address_openings: BTreeSet::from([self.opening()]),
            signer_programs: signer_programs.unwrap_or_default().iter().copied().collect(),
        }
    }

    /// The blinding factor this version of the account opens: fresh per version, so payouts to
    /// it don't link.
    pub fn opening(&self) -> [u8; 32] {
        let mut factor = self.keys.d;
        for (i, b) in self.account.nonce.0.to_le_bytes().into_iter().enumerate() {
            factor[i] ^= b;
        }
        factor[31] ^= 0xA5;
        factor
    }

    /// Where to pay this account without naming it: its blinded address, which its witness opens.
    pub fn payout(&self) -> AccountId {
        self.keys.id().blinded(&self.opening())
    }

    /// After a tx the owner knows its new plaintext: `update` the actor states, bump the nonce. The
    /// tx must carry the matching commitment, so this also checks what the circuit paid out.
    pub fn advance(&mut self, tx: &PrivacyPreservingTransaction, update: impl FnOnce(&mut Account)) {
        let mut next = self.account.clone();
        update(&mut next);
        next.nonce = next.nonce.private_account_nonce_increment(&self.keys.nsk());
        let commitment = Commitment::new(&self.keys.id(), &next);
        assert!(tx.message().execution.commitments().contains(&commitment), "the owner's new private state isn't what we expected");
        self.account = next;
    }

    /// `program`'s actor state here.
    pub fn state_of(&self, program: AccountId) -> Vec<u8> {
        self.account.data.actor_state(program).to_vec()
    }
}

/// A blinding factor for `actor` in the tx at `block`: fresh per tx, so its aliases don't link.
fn blinding(block: u64, actor: &Actor) -> [u8; 32] {
    let mut factor = [0u8; 32];
    for (i, b) in [actor.account_id.value().as_slice(), actor.program_account_id.value().as_slice(), &block.to_le_bytes()].concat().into_iter().enumerate() {
        factor[i % 32] = factor[i % 32].wrapping_mul(31).wrapping_add(b);
    }
    factor
}

/// A private tx: its root, the public actors it reaches, the public signers, and the private
/// accounts it spends.
pub struct PrivateTx<'a> {
    pub root: Actor,
    pub public: Vec<Actor>,
    pub signers: &'a [&'a Key],
    pub witnesses: Vec<PrivateWitness>,
    /// The programs it runs: every program a message reaches.
    pub programs: &'a [(AccountId, &'static [u8])],
}

impl Chain {
    /// A private account that exists from genesis with these actor states (e.g. token balances).
    pub fn private_account(&mut self, keys: Keys, states: &[(AccountId, ActorState)]) -> PrivateAccount {
        let id = keys.id();
        // Not the default account: an update of that spends the initialization nullifier.
        let mut account = Account { nonce: lee_core::account::Nonce(1), ..Account::default() };
        for (program, data) in states {
            account = account.with_actor_state(*program, data.clone());
        }
        self.state = self
            .state
            .clone()
            .with_private_accounts([(Commitment::new(&id, &account), Nullifier::for_account_initialization(&id, &keys.nsk()))]);
        PrivateAccount { keys, account }
    }

    /// Proves `tx` sending `message` to its root. Async messages to the tx's own private accounts
    /// are delivered in it (promoted). A private sender crossing to the public side is presented
    /// under a blinded alias, fresh per tx and actor: its own address would publish the account.
    pub fn prove<M: BorshSerialize>(&self, tx: PrivateTx<'_>, message: M) -> Result<PrivacyPreservingTransaction> {
        let signer_ids: Vec<AccountId> = tx.signers.iter().map(|k| addr(k)).collect();
        let mut public: Vec<Actor> = vec![];
        let privates: BTreeSet<AccountId> = tx.witnesses.iter().map(PrivateWitness::account_id).collect();
        // Each private account, and every address its witness opens.
        let reached: BTreeSet<AccountId> = tx
            .witnesses
            .iter()
            .flat_map(|w| {
                let id = w.account_id();
                std::iter::once(id).chain(w.address_openings.iter().map(move |f| id.blinded(f)))
            })
            .collect();
        if !privates.contains(&tx.root.account_id) {
            public.push(tx.root);
        }
        for actor in tx.public {
            if !public.contains(&actor) {
                public.push(actor);
            }
        }
        let actors: Vec<(Actor, Authority)> = public
            .iter()
            .map(|a| (*a, if signer_ids.contains(&a.account_id) { Authority::Signer } else { Authority::None }))
            .collect();
        let states: HashMap<Actor, ActorState> =
            public.iter().map(|a| (*a, self.state.get_account_by_id(a.account_id).data.actor_state(a.program_account_id).clone())).collect();
        let load = |elf: &'static [u8]| Program::new(Cow::Borrowed(elf)).expect("a valid guest");
        let programs: ProgramCatalog = tx.programs.iter().map(|(id, elf)| (*id, load(elf))).collect();
        let input = ProvingInput {
            root: TransactionEntry::Sync(RootCall { to: tx.root, message: Program::serialize_message(message)? }),
            claims: vec![],
            fee: None,
            public_context: PublicExecutionContext::new(actors, signer_ids.iter().copied()),
            private_witnesses: tx.witnesses,
            dummy_inputs: vec![],
            ciphertext_padding: None,
            recoveries: vec![],
            private_promotions: BTreeSet::new(),
        };
        // Real proofs (`--features prove`) on our schedule, as the wallet's.
        #[cfg(feature = "prove")]
        bosphorus_prover::install();
        let (output, proof) = execute_and_prove(
            input,
            &Simulation { public_actor_states: states, admitted_accounts: None },
            &programs,
            |actor: Actor| SenderPresentation::Blinded(blinding(self.block(), &actor)),
            |_: Placement, body: &lee::MessageBody| reached.contains(&body.to.account_id),
            no_seal,
        )?;
        let nonces: BTreeMap<AccountId, _> = signer_ids.iter().map(|id| (*id, self.state.get_account_by_id(*id).nonce)).collect();
        let message = Message { admission_evidence: self.evidence(&public, &signer_ids), ..Message::from_circuit_output(nonces.clone(), output) };
        let signers: Vec<Signer> = tx
            .signers
            .iter()
            .map(|k| Signer::new(k, nonces[&addr(k)], KeyType::Schnorr, KeyType::Schnorr))
            .collect();
        let witness_set = WitnessSet::sign(&message, proof, &self.state.zone(), &signers);
        Ok(PrivacyPreservingTransaction::new(message, witness_set))
    }

    /// Settles as the sequencer would: the public part re-runs against current state.
    pub fn settle(&mut self, tx: &PrivacyPreservingTransaction) -> Result<()> {
        let block = self.next_block();
        self.state.transition_from_privacy_preserving_transaction(tx, block, self.now)?;
        Ok(())
    }
}
