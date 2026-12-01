//! Essential pool tests (E10: screened deposits, Privacy Pools on LEZ), in-process with the real
//! guests. Money safety: a lot pays out at most its deposit, only on its holder's order, only
//! under an accepted root, and only its depositor takes it back. Privacy: a withdrawal publishes
//! no label, record or holder. Admission: a deposit from a private account isn't screenable.
//!
//! Dev-mode proofs: `RISC0_DEV_MODE=1 cargo test -p bosphorus-methods --test pool`.
//! Real proofs, timed: `cargo test -p bosphorus-methods --features prove --test pool -- --ignored
//! --nocapture real_proofs_pool`.

mod common;

use std::time::Instant;

use bosphorus_methods::{POOL_ELF, TOKEN_ELF};
use bosphorus_pool::{
    Admission, Approved, DepositRecord, Label, Lot, Lots, MAX_APPROVE, Message, Removal, Shard, Spend, admitted,
    approved_id, approved_seed, config_id, config_seed, decode_lots, deposit_label, encode_lots, escrow_id, escrow_seed,
    record_id, record_seed, sha256,
};
use common::{
    Chain, addr, key,
    private::{Keys, PrivateAccount, PrivateTx},
    world::init_token,
};
use lee::{AccountId, Actor, Authority, PrivacyPreservingTransaction};
use lee_core::{NullifierWitness, PrivateWitness, native_token::encode_balance};

const ALICE: u8 = 2;
const MALLORY: u8 = 4;
const ASP: u8 = 21;
const RECIPIENT: u8 = 30;

struct World {
    chain: Chain,
    token: AccountId,
    pool: AccountId,
    /// Holds every lot here; starts with 5,000 TKN of its own (a private source).
    holder: PrivateAccount,
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// A token minted to alice and mallory, and a pool whose ASP is `ASP`.
fn world() -> World {
    assert!(
        std::env::var("RISC0_DEV_MODE").is_ok_and(|v| v == "1" || v == "true"),
        "run with RISC0_DEV_MODE=1 (real proofs: `--ignored real_proofs_pool`)"
    );
    setup()
}

fn setup() -> World {
    let mut chain = Chain::new();
    let token = chain.deploy(TOKEN_ELF, &key(10));
    init_token(&mut chain, token, &key(10), &[addr(&key(ALICE)), addr(&key(MALLORY))], 1_000_000);
    let pool = chain.deploy(POOL_ELF, &key(20));
    let actors = [Actor::new(chain.pda(pool, config_seed()), pool), Actor::new(chain.pda(pool, approved_seed()), pool)];
    chain.send(Actor::new(pool, pool), &actors, &[&key(20)], Message::Init { asp: addr(&key(ASP)) }).unwrap();
    chain.pda(pool, escrow_seed(&token));
    let holder = chain.private_account(Keys::new(60), &[(token, encode_balance(5_000))]);
    World { chain, token, pool, holder }
}

/// A tx refused while proving (the simulation runs the public part too) or at settlement.
fn refused(chain: &mut Chain, tx: anyhow::Result<PrivacyPreservingTransaction>) -> bool {
    tx.and_then(|tx| chain.settle(&tx)).is_err()
}

/// The approved set holding `labels`, added in this order.
fn set_of(labels: &[Label]) -> Approved {
    let mut set = Approved::default();
    set.approve(sha256, labels).unwrap();
    set
}

/// The public signer actors of a tx: the actors whose grants a signature gave.
fn public_signers(tx: &PrivacyPreservingTransaction) -> Vec<Actor> {
    let context = &tx.message().public_context;
    context
        .actors
        .iter()
        .filter(|(a, authority)| **authority == Authority::Signer && context.authorized_accounts.contains(&a.account_id))
        .map(|(a, _)| *a)
        .collect()
}

/// What the ASP reads from a settled deposit tx: the records it declares, against its signers.
fn admissions(w: &World, tx: &PrivacyPreservingTransaction) -> Vec<Admission> {
    let signers = public_signers(tx);
    let mut found = vec![];
    for actor in tx.message().public_context.actors.keys().filter(|a| a.program_account_id == w.pool) {
        let Ok(Shard::Record(deposit)) = borsh::from_slice(&w.chain.state_of(actor.account_id, w.pool)) else { continue };
        let admitted = admitted(&deposit, &signers);
        found.push(Admission { record: actor.account_id, deposit, admitted });
    }
    found
}

impl World {
    fn balance(&self, of: AccountId) -> u128 {
        bosphorus_token::decode_balance(&self.chain.state_of(of, self.token)).unwrap()
    }

    fn p(&self, account: AccountId) -> Actor {
        Actor::new(account, self.pool)
    }

    fn t(&self, account: AccountId) -> Actor {
        Actor::new(account, self.token)
    }

    /// The holder's witness, granting its pool actor (and its balance) at the root, or without
    /// `ask`.
    fn witness(&self, ask: bool) -> PrivateWitness {
        let programs = [self.pool, self.token];
        self.holder.witness(&self.chain, ask.then_some(&programs[..]))
    }

    fn prove(&self, root: Actor, public: Vec<Actor>, signers: &[&common::Key], witness: PrivateWitness, message: Message) -> anyhow::Result<PrivacyPreservingTransaction> {
        let programs = [(self.pool, POOL_ELF), (self.token, TOKEN_ELF)];
        let tx = PrivateTx { root, public, signers, witnesses: vec![witness], programs: &programs };
        self.chain.prove(tx, message)
    }

    fn escrow(&self) -> AccountId {
        escrow_id(&self.pool, &self.token)
    }

    fn lots(&self) -> Lots {
        decode_lots(&self.holder.state_of(self.pool)).unwrap()
    }

    fn record(&self, label: &Label) -> DepositRecord {
        match borsh::from_slice(&self.chain.state_of(record_id(&self.pool, label), self.pool)).unwrap() {
            Shard::Record(record) => record,
            other => panic!("{other:?}"),
        }
    }

    fn approved(&self) -> Approved {
        match borsh::from_slice(&self.chain.state_of(approved_id(&self.pool), self.pool)).unwrap() {
            Shard::Approved(approved) => approved,
            other => panic!("{other:?}"),
        }
    }

    /// The holder's next version, with these lots (and `token` balance, if given).
    fn advance(&mut self, tx: &PrivacyPreservingTransaction, lots: Lots, token: Option<u128>) {
        let (pool, t) = (self.pool, self.token);
        self.holder.advance(tx, |a| {
            a.data.set_actor_state(pool, encode_lots(lots).into());
            if let Some(balance) = token {
                a.data.set_actor_state(t, encode_balance(balance));
            }
        });
    }

    /// A public account deposits `amount` into the holder.
    fn deposit(&mut self, from: u8, amount: u128, nonce: u8) -> (Label, PrivacyPreservingTransaction) {
        let (pool, token, depositor) = (self.pool, self.token, addr(&key(from)));
        let label = deposit_label(&pool, &token, &depositor, &[nonce; 32]);
        let record = self.chain.pda(pool, record_seed(&label));
        let public = vec![self.p(record), self.t(depositor), self.t(self.escrow())];
        // The holder's blinded address: a public root's message is published.
        let message = Message::Deposit { asset: token, amount, nonce: [nonce; 32], holder: self.holder.payout() };
        let tx = self.prove(self.p(depositor), public, &[&key(from)], self.witness(false), message).unwrap();
        self.chain.settle(&tx).unwrap();
        let mut lots = self.lots();
        lots.credit(Lot { asset: *token.value(), label, amount }).unwrap();
        self.advance(&tx, lots, None);
        (label, tx)
    }

    fn asp_call(&mut self, message: Message, signer: u8) -> anyhow::Result<u64> {
        let pool = self.pool;
        let actors = [self.p(addr(&key(signer))), self.p(approved_id(&pool))];
        self.chain.send(self.p(config_id(&pool)), &actors, &[&key(signer)], message)
    }

    /// Returns the cycles the approval took.
    fn approve(&mut self, labels: &[Label]) -> u64 {
        let mut set = self.approved();
        set.approve(sha256, labels).unwrap();
        self.asp_call(Message::Approve { labels: labels.to_vec(), root: set.root }, ASP).unwrap()
    }

    fn remove(&mut self, labels: &[Label]) -> u64 {
        let mut set = self.approved();
        let mut removals = vec![];
        for label in labels {
            let removal = Removal { label: *label, path: set.path(sha256, set.index_of(label).unwrap()).unwrap() };
            set.remove(sha256, &removal).unwrap();
            removals.push(removal);
        }
        self.asp_call(Message::Remove { removals, root: set.root }, ASP).unwrap()
    }

    /// Spends lots under the root of `set` (a label outside it gets the path of its first leaf).
    fn withdraw_ix(&self, spends: &[(Label, u128)], set: &Approved, to: AccountId) -> Message {
        let spends = spends
            .iter()
            .map(|(label, amount)| {
                let index = set.index_of(label).unwrap_or(0);
                Spend { label: *label, amount: *amount, path: Some(set.path(sha256, index).unwrap()) }
            })
            .collect();
        Message::Withdraw { asset: self.token, spends, root: set.root, to }
    }

    fn prove_withdraw(&self, message: Message, ask: bool) -> anyhow::Result<PrivacyPreservingTransaction> {
        let Message::Withdraw { to, .. } = message else { unreachable!() };
        let public = vec![self.p(config_id(&self.pool)), self.t(self.escrow()), self.t(to)];
        self.prove(self.p(self.holder.keys.id()), public, &[], self.witness(ask), message)
    }

    /// Withdraws under the root of `set`, then checks nothing published links it to the deposits.
    fn withdraw_under(&mut self, spends: &[(Label, u128)], set: &Approved, to: AccountId) -> PrivacyPreservingTransaction {
        let tx = self.prove_withdraw(self.withdraw_ix(spends, set, to), true).unwrap();
        self.chain.settle(&tx).unwrap();
        let mut lots = self.lots();
        for (label, amount) in spends {
            lots.debit(self.token.value(), label, *amount).unwrap();
        }
        self.advance(&tx, lots, None);
        self.assert_unlinked(&tx, &spends.iter().map(|(l, _)| *l).collect::<Vec<_>>());
        tx
    }

    fn withdraw(&mut self, spends: &[(Label, u128)], to: AccountId) -> PrivacyPreservingTransaction {
        self.withdraw_under(spends, &self.approved(), to)
    }

    fn prove_ragequit(&self, from: u8, label: Label, amount: u128) -> anyhow::Result<PrivacyPreservingTransaction> {
        let (pool, token, depositor) = (self.pool, self.token, addr(&key(from)));
        let public = vec![self.p(depositor), self.p(record_id(&pool, &label)), self.t(self.escrow()), self.t(depositor)];
        let message = Message::Ragequit { asset: token, label, amount, depositor };
        self.prove(self.p(self.holder.keys.id()), public, &[&key(from)], self.witness(true), message)
    }

    /// The byte scan: the serialised tx and every public account it touched hold nothing that
    /// names the holder, nor any of `labels` or their records.
    fn assert_unlinked(&self, tx: &PrivacyPreservingTransaction, labels: &[Label]) {
        let mut published = vec![("tx".to_string(), borsh::to_vec(tx).unwrap())];
        for actor in tx.message().public_context.actors.keys() {
            let account = self.chain.state.get_account_by_id(actor.account_id);
            published.push((format!("public account {}", actor.account_id), borsh::to_vec(&account).unwrap()));
        }
        let mut secrets = self.holder.keys.identifying_bytes();
        for label in labels {
            secrets.push(("label", label.to_vec()));
            secrets.push(("record", record_id(&self.pool, label).as_ref().to_vec()));
        }
        for (what, data) in &published {
            for (secret, needle) in &secrets {
                assert!(!contains(data, needle), "{secret} found in {what}");
            }
        }
    }
}

/// Alice deposits publicly into a private holder; once approved, the holder withdraws in two
/// parts to a fresh public account. The deposit is admitted; neither withdrawal names it.
#[test]
fn an_approved_deposit_withdraws_unlinked() {
    let mut w = world();
    let (label, tx) = w.deposit(ALICE, 1_000, 1);
    w.assert_unlinked(&tx, &[]);
    let expected = DepositRecord { label, asset: w.token, depositor: addr(&key(ALICE)), amount: 1_000, exited: false };
    assert_eq!(w.record(&label), expected);
    assert_eq!(w.balance(w.escrow()), 1_000);
    let found = admissions(&w, &tx);
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].record, &found[0].deposit, found[0].admitted), (record_id(&w.pool, &label), &expected, Ok(())));

    w.approve(&[label]);
    let to = addr(&key(RECIPIENT));
    w.withdraw(&[(label, 600)], to);
    assert_eq!((w.balance(to), w.balance(w.escrow())), (600, 400));
    w.withdraw(&[(label, 400)], to);
    assert_eq!((w.balance(to), w.balance(w.escrow())), (1_000, 0));
    assert_eq!(w.lots(), Lots::default());
}

/// A withdrawal needs every label under a root the config accepts: never before an approval, never
/// with an unapproved lot mixed in, from an older root only until a removal, and never a removed label.
#[test]
fn only_approved_labels_under_accepted_roots_withdraw() {
    let mut w = world();
    let (a, _) = w.deposit(ALICE, 1_000, 1);
    let (b, _) = w.deposit(MALLORY, 500, 2);
    let (c, _) = w.deposit(ALICE, 300, 3);
    let to = addr(&key(RECIPIENT));

    let tx = w.prove_withdraw(w.withdraw_ix(&[(a, 100)], &set_of(&[a]), to), true);
    assert!(refused(&mut w.chain, tx), "withdrew under a root the ASP never published");
    assert!(w.asp_call(Message::Approve { labels: vec![a], root: set_of(&[a]).root }, MALLORY).is_err(), "not the ASP");
    assert!(w.asp_call(Message::Approve { labels: vec![a], root: set_of(&[b]).root }, ASP).is_err(), "root not the list's");

    w.approve(&[a]);
    for spends in [vec![(b, 100)], vec![(a, 100), (b, 100)]] {
        assert!(w.prove_withdraw(w.withdraw_ix(&spends, &set_of(&[a]), to), true).is_err(), "b has no path under the root");
    }
    // Roots now [a], [a, b]: the older one still works (approvals only add labels).
    w.approve(&[b]);
    w.withdraw_under(&[(a, 100)], &set_of(&[a]), to);
    // Roots [a], [a, b], [a, b, c]; removing c leaves only [a, b, (c removed)].
    w.approve(&[c]);
    w.remove(&[c]);
    let tx = w.prove_withdraw(w.withdraw_ix(&[(a, 100)], &set_of(&[a]), to), true);
    assert!(refused(&mut w.chain, tx), "an older root survived a removal");
    let tx = w.prove_withdraw(w.withdraw_ix(&[(c, 100)], &set_of(&[a, b, c]), to), true);
    assert!(refused(&mut w.chain, tx), "a removed label withdrew");
    w.withdraw(&[(a, 900), (b, 500)], to);
    assert_eq!(w.balance(to), 1_500);
}

/// A lot pays out at most what was deposited, only with its holder's authorisation, and a forged
/// plaintext doesn't settle.
#[test]
fn lots_pay_out_at_most_their_deposit() {
    let mut w = world();
    let (a, _) = w.deposit(ALICE, 1_000, 1);
    let (b, _) = w.deposit(MALLORY, 1_000, 2);
    w.approve(&[a, b]);
    let (set, to) = (w.approved(), addr(&key(RECIPIENT)));
    for spends in [vec![(a, 1_001)], vec![(a, 600), (a, 401)]] {
        assert!(w.prove_withdraw(w.withdraw_ix(&spends, &set, to), true).is_err(), "more than the lot: {spends:?}");
    }
    assert!(w.prove_withdraw(w.withdraw_ix(&[(a, 1)], &set, to), false).is_err(), "holder didn't authorise");

    // Claiming 2,000 in lot a (the escrow holds 2,000): the proof binds a commitment that isn't on
    // chain ("Unrecognized commitment set digest").
    let (pool, token) = (w.pool, w.token);
    let mut forged = w.witness(true);
    let NullifierWitness::Update { account, .. } = &mut forged.nullifier else { unreachable!() };
    let lots = Lots(vec![Lot { asset: *token.value(), label: a, amount: 2_000 }, Lot { asset: *token.value(), label: b, amount: 1_000 }]);
    account.data.set_actor_state(pool, encode_lots(lots).into());
    let message = w.withdraw_ix(&[(a, 2_000)], &set, to);
    let public = vec![w.p(config_id(&pool)), w.t(w.escrow()), w.t(to)];
    let settled = w.prove(w.p(w.holder.keys.id()), public, &[], forged, message).and_then(|tx| w.chain.settle(&tx));
    assert!(settled.is_err(), "an inflated lot was withdrawn");

    w.withdraw(&[(a, 1_000), (b, 1_000)], to);
    assert_eq!((w.balance(to), w.balance(w.escrow())), (2_000, 0));
}

/// Ragequit: only the depositor takes a lot back, exactly what is left, once; after that the lot
/// can't be withdrawn, approved or not.
#[test]
fn only_the_depositor_takes_a_lot_back() {
    let mut w = world();
    let (a, _) = w.deposit(ALICE, 1_000, 1);
    w.approve(&[a]);
    let to = addr(&key(RECIPIENT));
    w.withdraw(&[(a, 300)], to);

    let tx = w.prove_ragequit(MALLORY, a, 700);
    assert!(refused(&mut w.chain, tx), "mallory isn't the depositor (checked on the public record)");
    assert!(w.prove_ragequit(ALICE, a, 1_000).is_err(), "more than is left");
    let before = w.balance(addr(&key(ALICE)));
    let tx = w.prove_ragequit(ALICE, a, 700).unwrap();
    w.chain.settle(&tx).unwrap();
    w.advance(&tx, Lots::default(), None);
    assert_eq!(w.balance(addr(&key(ALICE))), before + 700);
    assert!(w.record(&a).exited);
    assert_eq!(w.balance(w.escrow()), 0);

    assert!(w.prove_ragequit(ALICE, a, 700).is_err(), "the lot is gone");
    assert!(w.prove_withdraw(w.withdraw_ix(&[(a, 1)], &w.approved(), to), true).is_err(), "withdrew a ragequit lot");
}

/// A deposit from a private account lands but isn't admitted (no public debit shows where it came
/// from); the depositor takes it back.
#[test]
fn a_private_source_isnt_admitted() {
    let mut w = world();
    let (pool, token, holder) = (w.pool, w.token, w.holder.keys.id());
    let label = deposit_label(&pool, &token, &holder, &[9; 32]);
    let record = w.chain.pda(pool, record_seed(&label));
    let public = vec![w.p(record), w.t(w.escrow())];
    let message = Message::Deposit { asset: token, amount: 2_000, nonce: [9; 32], holder };
    let tx = w.prove(w.p(holder), public.clone(), &[], w.witness(true), message).unwrap();
    w.chain.settle(&tx).unwrap();
    let found = admissions(&w, &tx);
    assert_eq!(found.len(), 1);
    assert!(found[0].admitted.is_err(), "a private source was admitted");
    w.advance(&tx, Lots(vec![Lot { asset: *token.value(), label, amount: 2_000 }]), Some(3_000));

    let message = Message::Ragequit { asset: token, label, amount: 2_000, depositor: holder };
    let tx = w.prove(w.p(holder), public, &[], w.witness(true), message).unwrap();
    w.chain.settle(&tx).unwrap();
    w.advance(&tx, Lots::default(), Some(5_000));
    assert_eq!(w.balance(w.escrow()), 0);
}

/// E10's cost: proving time and tx size of a deposit, and of a withdrawal spending one lot and two
/// (Merkle paths of depth 11, a full approved set's), with real proofs.
#[test]
#[ignore = "real proofs: about a minute per op on a GPU"]
fn real_proofs_pool() {
    assert!(std::env::var("RISC0_DEV_MODE").is_err(), "unset RISC0_DEV_MODE for real proofs");
    let mut w = setup();
    let mut timings = vec![];
    let mut timed = |name: &str, f: &mut dyn FnMut() -> PrivacyPreservingTransaction| {
        let started = Instant::now();
        let tx = f();
        timings.push((name.to_string(), started.elapsed(), borsh::to_vec(&tx).unwrap().len()));
    };
    let mut a = [0; 32];
    timed("deposit", &mut || {
        let (label, tx) = w.deposit(ALICE, 1_000, 1);
        a = label;
        tx
    });
    let b = w.deposit(MALLORY, 1_000, 2).0;
    // 2,046 more labels, MAX_APPROVE per tx: the set ends at MAX_LABELS (paths have the full depth
    // either way: the tree's depth is fixed).
    let filler: Vec<Label> = (0u16..2046).map(|i| { let mut l = [0xF0; 32]; l[..2].copy_from_slice(&i.to_le_bytes()); l }).collect();
    let mut costs = vec![];
    for chunk in filler.chunks(MAX_APPROVE) {
        let cycles = w.approve(chunk);
        if [MAX_APPROVE, 1024, 2046].contains(&w.approved().leaves.len()) {
            costs.push((format!("approve {} (set after: {})", chunk.len(), w.approved().leaves.len()), cycles));
        }
    }
    costs.push(("approve 2 (set after: 2048)".into(), w.approve(&[a, b])));
    costs.push(("remove 1 (set of 2048)".into(), w.remove(&filler[100..101])));
    costs.push(("remove 8 (set of 2048)".into(), w.remove(&filler[200..208])));
    let to = addr(&key(RECIPIENT));
    timed("withdraw (1 lot)", &mut || w.withdraw(&[(a, 600)], to));
    timed("withdraw (2 lots)", &mut || w.withdraw(&[(a, 400), (b, 1_000)], to));
    assert_eq!(w.balance(to), 2_000);
    println!("\n| pool op | proving + settling | tx bytes |\n|---|---:|---:|");
    for (op, time, bytes) in &timings {
        println!("| {op} | {:.1} s | {bytes} |", time.as_secs_f64());
    }
    println!("\n| ASP op | cycles (gas) |\n|---|---:|");
    for (op, cycles) in &costs {
        println!("| {op} | {cycles} |");
    }
}

