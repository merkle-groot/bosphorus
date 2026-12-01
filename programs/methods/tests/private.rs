//! Essential private-mode tests (plan Phase 4), in-process with the real guests:
//! a private owner opens a salted position, borrows to its private account, repays from it and
//! withdraws the collateral back to it; no published byte identifies the owner or the salt.
//!
//! E9: a private lender holds its supply shares in its own private account, leaving no public position.
//!
//! Dev-mode proofs: `RISC0_DEV_MODE=1 cargo test -p bosphorus-methods --test private`.
//! Real proofs, timed (plan 4.4):
//! `cargo test -p bosphorus-methods --test private -- --ignored --nocapture real_proofs`.

mod common;

use std::time::Instant;

use bosphorus_core::claims;
use bosphorus_lending::{Holding, Interval, MarketId, Message, Position, Salt, Shard, U256, position_id, position_seed};
use bosphorus_methods::{LENDING_ELF, ORACLE_ELF, TOKEN_ELF};
use common::{
    private::{Keys, PrivateAccount, PrivateTx},
    world::{ALICE, BOB, MALLORY, World, setup},
};
use lee::{AccountId, Actor, ActorState, PrivacyPreservingTransaction};
use lee_core::{
    NullifierWitness, PrivateWitness, RegularKey, WitnessKind, native_token::encode_balance,
};

const SALT: Salt = [0x5A; 32];
const COLLATERAL: u128 = 1_000_000;
const BORROWED: u128 = 1_000_000;

struct Private {
    w: World,
    owner: PrivateAccount,
    position: AccountId,
    /// (op, proving time, tx bytes) for the real-proof run.
    timings: Vec<(&'static str, std::time::Duration, usize)>,
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn require_dev_mode() {
    assert!(
        std::env::var("RISC0_DEV_MODE").is_ok_and(|v| v == "1" || v == "true"),
        "run with RISC0_DEV_MODE=1 (real proofs take minutes each: use `--ignored real_proofs`)"
    );
}

/// Bob lends 2,000,000 TKB publicly; the private owner holds 1,000,000 TKA and 100,000 TKB.
fn private_world() -> Private {
    let mut w = setup();
    w.supply(BOB, w.position_of(BOB), 2_000_000).unwrap();
    let states = [(w.tka, encode_balance(COLLATERAL)), (w.tkb, encode_balance(100_000))];
    let owner = w.chain.private_account(Keys::new(60), &states);
    let position = w.chain.pda(w.lending, position_seed(&w.params.id(), &owner.keys.id(), &SALT));
    Private { w, owner, position, timings: vec![] }
}

impl Private {
    fn programs(&self) -> [(AccountId, &'static [u8]); 4] {
        [(self.w.lending, LENDING_ELF), (self.w.tka, TOKEN_ELF), (self.w.tkb, TOKEN_ELF), (self.w.oracle, ORACLE_ELF)]
    }

    /// The owner's witness, granting its lending actor and its balances at the root.
    fn witness(&self) -> PrivateWitness {
        self.owner.witness(&self.w.chain, Some(&[self.w.lending, self.w.tka, self.w.tkb]))
    }

    fn root(&self) -> Actor {
        self.w.l(self.owner.keys.id())
    }

    /// Proves a lending op at the owner's lending actor, with `witnesses` (the owner's first).
    fn prove(&self, public: Vec<Actor>, witnesses: Vec<PrivateWitness>, message: Message) -> anyhow::Result<PrivacyPreservingTransaction> {
        let programs = self.programs();
        let tx = PrivateTx { root: self.root(), public, signers: &[], witnesses, programs: &programs };
        self.w.chain.prove(tx, message)
    }

    /// Proves and settles a lending op with the owner as its only private account, then checks
    /// that nothing published identifies the owner.
    fn op(&mut self, name: &'static str, public: Vec<Actor>, message: Message) -> anyhow::Result<PrivacyPreservingTransaction> {
        self.w.register();
        let started = Instant::now();
        let tx = self.prove(public, vec![self.witness()], message)?;
        let proving = started.elapsed();
        let bytes = borsh::to_vec(&tx)?;
        self.timings.push((name, proving, bytes.len()));
        self.w.chain.settle(&tx)?;
        self.assert_no_leaks(&tx, &bytes);
        Ok(tx)
    }

    /// The byte scan: the serialised tx, and every public account it touched after settlement.
    fn assert_no_leaks(&self, tx: &PrivacyPreservingTransaction, bytes: &[u8]) {
        let public = public_accounts(tx);
        let mut published = vec![("tx".to_string(), bytes.to_vec())];
        for account in &public {
            let state = self.w.chain.state.get_account_by_id(*account);
            published.push((format!("public account {account}"), borsh::to_vec(&state).unwrap()));
        }
        let mut secrets = self.owner.keys.identifying_bytes();
        secrets.push(("salt", SALT.to_vec()));
        for (what, data) in &published {
            for (secret, needle) in &secrets {
                assert!(!contains(data, needle), "{secret} found in {what}");
            }
        }
        assert!(!public.contains(&self.owner.keys.id()), "owner listed as a public account");
        if self.position == self.owner.keys.id() {
            // E9: a held position leaves no public trace, only the market and its vaults.
            let m = self.w.accounts();
            let market = [m.market, m.loan_vault, m.collateral_vault];
            assert!(public.iter().all(|a| market.contains(a)), "a held op touched {public:?}");
        } else {
            assert!(public.contains(&self.position), "the position is the one public trace of the owner");
        }
    }

    fn balance(&self, token: AccountId) -> u128 {
        bosphorus_token::decode_balance(&self.owner.state_of(token)).unwrap()
    }
}

/// The public accounts a private tx declares.
fn public_accounts(tx: &PrivacyPreservingTransaction) -> Vec<AccountId> {
    let mut out: Vec<AccountId> = tx.message().public_context.actors.keys().map(|a| a.account_id).collect();
    out.dedup();
    out
}

/// The lending actor state of an account holding `shares` of a market (E9).
fn held(market: MarketId, supply_shares: u128, collateral: u128) -> ActorState {
    let position = Position { market_id: market, supply_shares, collateral, ..Position::default() };
    borsh::to_vec(&Shard::Position(position)).unwrap().into()
}

/// E9: the lender's own private account is its position.
fn private_lender() -> Private {
    let mut p = private_world();
    p.position = p.owner.keys.id();
    p
}

/// E9: supply from the private account into itself; its lending actor state holds the shares.
fn held_supply(p: &mut Private, assets: u128) -> u128 {
    let (l, m, lender, tkb) = (p.w.lending, p.w.accounts(), p.owner.keys.id(), p.w.tkb);
    let rs = p.w.ratios().0;
    let shares = claims::supply_shares(assets, &rs).unwrap();
    let message = Message::Supply { params: p.w.params.clone(), assets, rs, window: p.w.window(), funding: None, position: lender };
    let tx = p.op("held_supply", vec![p.w.l(m.market), Actor::new(m.loan_vault, tkb)], message).unwrap();
    let (market, tkb_before) = (p.w.params.id(), p.balance(tkb));
    p.owner.advance(&tx, |a| {
        a.data.set_actor_state(tkb, encode_balance(tkb_before - assets));
        a.data.set_actor_state(l, held(market, shares, 0));
    });
    shares
}

/// E9: withdraw held shares back to the holder's account: `(public actors, message, assets)`.
fn held_withdraw(p: &Private, shares: u128) -> (Vec<Actor>, Message, u128) {
    let (m, tkb) = (p.w.accounts(), p.w.tkb);
    let rs = p.w.ratios().0;
    let assets = claims::withdraw_assets(shares, &rs).unwrap();
    let message = Message::Withdraw { params: p.w.params.clone(), shares, holding: Holding::Held, rs, window: p.w.window(), to: p.owner.payout() };
    (vec![p.w.l(m.market), Actor::new(m.loan_vault, tkb)], message, assets)
}

/// E9: a private lender supplies into its own account, a public borrower pays a day of interest,
/// and the lender withdraws everything back to the same account. Nothing public names a position.
fn held_lifecycle(p: &mut Private) {
    let (l, tkb, market) = (p.w.lending, p.w.tkb, p.w.params.id());
    let supplied = 100_000;
    let total_before = p.w.market().state.total_supply_shares;
    let shares = held_supply(p, supplied);
    assert_eq!(p.w.market().state.total_supply_shares, total_before + shares);
    assert!(p.w.chain.state_of(p.owner.keys.id(), l).is_empty(), "held shares aren't in public state");

    // Alice borrows publicly; a day of interest.
    p.w.supply_collateral(ALICE, p.w.position_of(ALICE), 1_000_000).unwrap();
    p.w.borrow(ALICE, 1_000_000).unwrap();
    p.w.chain.now += 24 * 3_600_000;
    p.w.publish("2.5");

    let (public, message, assets) = held_withdraw(p, shares);
    assert!(assets > supplied, "interest accrued to the held shares");
    let tx = p.op("held_withdraw", public, message).unwrap();
    let tkb_before = p.balance(tkb);
    p.owner.advance(&tx, |a| {
        a.data.set_actor_state(tkb, encode_balance(tkb_before + assets));
        a.data.set_actor_state(l, held(market, 0, 0));
    });
}

/// open → borrow to private → (a day) → repay from private → withdraw collateral to private.
fn lifecycle(p: &mut Private) {
    let (m, position) = (p.w.accounts(), p.position);
    let (tka, tkb, params) = (p.w.tka, p.w.tkb, p.w.params.clone());

    // Open: supply collateral from the private account.
    let message = Message::SupplyCollateral { params: params.clone(), assets: COLLATERAL, funding: None, position };
    let tx = p.op("supply_collateral", vec![p.w.l(position), Actor::new(m.collateral_vault, tka)], message).unwrap();
    p.owner.advance(&tx, |a| a.data.set_actor_state(tka, encode_balance(0)));
    assert_eq!(p.w.position_at(position).collateral, COLLATERAL);
    assert_eq!(p.w.balance(tka, m.collateral_vault), COLLATERAL);

    // Borrow to the owner's own private account.
    let health = p.w.health();
    let shares = claims::borrow_shares(BORROWED, &health.rb).unwrap();
    let message = Message::Borrow { params: params.clone(), assets: BORROWED, salt: SALT, health, to: p.owner.payout() };
    let public = vec![p.w.l(m.market), p.w.l(position), Actor::new(p.w.feed, p.w.oracle), Actor::new(m.loan_vault, tkb)];
    let tx = p.op("borrow", public, message).unwrap();
    let tkb_before = p.balance(tkb);
    p.owner.advance(&tx, |a| a.data.set_actor_state(tkb, encode_balance(tkb_before + BORROWED)));

    // A day of interest; repay every share from the private account.
    p.w.chain.now += 24 * 3_600_000;
    p.w.publish("2.5");
    let rb = p.w.ratios().1;
    let rb = Interval { lo: 0, hi: rb.hi };
    let repaid = claims::repay_assets(shares, &rb).unwrap();
    assert!(repaid > BORROWED, "interest accrued");
    let message = Message::Repay { params: params.clone(), shares, rb, window: p.w.window(), funding: None, position };
    let tx = p.op("repay", vec![p.w.l(m.market), p.w.l(position), Actor::new(m.loan_vault, tkb)], message).unwrap();
    let tkb_before = p.balance(tkb);
    p.owner.advance(&tx, |a| a.data.set_actor_state(tkb, encode_balance(tkb_before - repaid)));

    // Withdraw all the collateral back to the private account (debt-free: no price).
    let holding = Holding::Position(SALT);
    let message = Message::WithdrawCollateral { params, assets: COLLATERAL, holding, health: None, to: p.owner.payout() };
    let tx = p.op("withdraw_collateral", vec![p.w.l(position), Actor::new(m.collateral_vault, tka)], message).unwrap();
    p.owner.advance(&tx, |a| a.data.set_actor_state(tka, encode_balance(COLLATERAL)));
    assert_eq!(p.balance(tka), COLLATERAL);
    assert_eq!(p.w.balance(tka, m.collateral_vault), 0);
}

#[test]
fn a_private_owner_runs_the_lifecycle_without_leaking() {
    require_dev_mode();
    let mut p = private_world();
    lifecycle(&mut p);
}

#[test]
fn a_private_owner_must_authorise_and_own_the_salt() {
    require_dev_mode();
    let mut p = private_world();
    let (m, owner, position) = (p.w.accounts(), p.owner.keys.id(), p.position);
    let (tka, tkb, params) = (p.w.tka, p.w.tkb, p.w.params.clone());
    let message = Message::SupplyCollateral { params: params.clone(), assets: COLLATERAL, funding: None, position };
    let tx = p.op("supply_collateral", vec![p.w.l(position), Actor::new(m.collateral_vault, tka)], message).unwrap();
    p.owner.advance(&tx, |a| a.data.set_actor_state(tka, encode_balance(0)));

    let to = p.owner.payout();
    let borrow = |salt: Salt, health| Message::Borrow { params: params.clone(), assets: 1000, salt, health, to };
    let health = p.w.health();
    let public = |p: &Private, position| vec![p.w.l(m.market), p.w.l(position), Actor::new(p.w.feed, p.w.oracle), Actor::new(m.loan_vault, tkb)];
    // Without `ask`, the owner isn't authorised: refused while proving.
    let no_ask = p.owner.witness(&p.w.chain, None);
    assert!(p.prove(public(&p, position), vec![no_ask], borrow(SALT, health)).is_err());
    // Another salt derives another position, empty: unhealthy.
    let other = p.w.chain.pda(p.w.lending, position_seed(&p.w.params.id(), &owner, &[0; 32]));
    let refused = p.prove(public(&p, other), vec![p.witness()], borrow([0; 32], health));
    assert!(refused.is_err() || p.w.chain.settle(&refused.unwrap()).is_err());
    // A price claim above the feed is refused (the feed's check).
    let mut stale = health;
    stale.price = Interval { lo: health.price.lo + U256::from(1u8), hi: U256::MAX };
    let refused = p.prove(public(&p, position), vec![p.witness()], borrow(SALT, stale));
    assert!(refused.is_err() || p.w.chain.settle(&refused.unwrap()).is_err(), "price claim above the feed");
    assert_eq!(p.w.position_at(position).borrow_shares, 0);
}

#[test]
fn a_private_lender_holds_its_shares_without_a_public_trace() {
    require_dev_mode();
    let mut p = private_lender();
    held_lifecycle(&mut p);
}

/// Held lending in more than one market: the lender's Main account supplies into a fresh private
/// sub-account (created by this tx), which holds the shares; the sub-account later withdraws them
/// back to Main. Nothing public names either account, and no program change.
#[test]
fn a_private_lender_holds_shares_on_a_sub_account() {
    require_dev_mode();
    let mut p = private_world();
    let (l, m, tkb, market) = (p.w.lending, p.w.accounts(), p.w.tkb, p.w.params.id());
    let keys = Keys::new(61);
    let id = keys.id();
    let secrets: Vec<_> = p.owner.keys.identifying_bytes().into_iter().chain(keys.identifying_bytes()).collect();
    let market_only = |tx: &PrivacyPreservingTransaction| {
        let public = public_accounts(tx);
        assert!(public.iter().all(|a| [m.market, m.loan_vault].contains(a)), "touched {public:?}");
        let bytes = borsh::to_vec(tx).unwrap();
        for (secret, needle) in &secrets {
            assert!(!contains(&bytes, needle), "{secret} published");
        }
    };

    // Supply: Main pays, the new sub-account holds the position.
    let assets = 100_000;
    let rs = p.w.ratios().0;
    let shares = claims::supply_shares(assets, &rs).unwrap();
    let message = Message::Supply { params: p.w.params.clone(), assets, rs, window: p.w.window(), funding: None, position: id };
    let init = PrivateWitness {
        vpk: keys.vpk(),
        random_seed: [9; 32],
        kind: WitnessKind::Regular(RegularKey::Nullifying(keys.nsk())),
        nullifier: NullifierWitness::Init { commitment_root: p.w.chain.state.commitment_set_digest() },
        address_openings: Default::default(),
        signer_programs: Default::default(),
    };
    p.w.register();
    let public = vec![p.w.l(m.market), Actor::new(m.loan_vault, tkb)];
    let tx = p.prove(public, vec![p.witness(), init], message).unwrap();
    p.w.chain.settle(&tx).unwrap();
    market_only(&tx);
    let tkb_before = p.balance(tkb);
    p.owner.advance(&tx, |a| a.data.set_actor_state(tkb, encode_balance(tkb_before - assets)));
    // Created by this tx from the empty account.
    let mut sub = PrivateAccount { keys, account: lee::Account::default() };
    sub.advance(&tx, |a| a.data.set_actor_state(l, held(market, shares, 0)));

    // A day of interest, then the sub-account withdraws everything to Main.
    p.w.supply_collateral(ALICE, p.w.position_of(ALICE), 1_000_000).unwrap();
    p.w.borrow(ALICE, 1_000_000).unwrap();
    p.w.chain.now += 24 * 3_600_000;
    p.w.publish("2.5");
    let rs = p.w.ratios().0;
    let out = claims::withdraw_assets(shares, &rs).unwrap();
    assert!(out > assets, "interest accrued");
    let message = Message::Withdraw { params: p.w.params.clone(), shares, holding: Holding::Held, rs, window: p.w.window(), to: p.owner.payout() };
    let witnesses = vec![sub.witness(&p.w.chain, Some(&[l])), p.owner.witness(&p.w.chain, None)];
    let programs = p.programs();
    let public = vec![p.w.l(m.market), Actor::new(m.loan_vault, tkb)];
    let tx = PrivateTx { root: p.w.l(id), public, signers: &[], witnesses, programs: &programs };
    let tx = p.w.chain.prove(tx, message).unwrap();
    p.w.chain.settle(&tx).unwrap();
    market_only(&tx);
    let tkb_before = p.balance(tkb);
    p.owner.advance(&tx, |a| a.data.set_actor_state(tkb, encode_balance(tkb_before + out)));
    sub.advance(&tx, |a| a.data.set_actor_state(l, held(market, 0, 0)));
}

/// E9's money-safety and authorisation: only the holder withdraws held shares, it can't inflate
/// them, and held collateral can't be borrowed against (borrows go to a salted position).
#[test]
fn held_shares_answer_only_to_their_holder() {
    require_dev_mode();
    let mut p = private_lender();
    let (l, m, lender, market) = (p.w.lending, p.w.accounts(), p.owner.keys.id(), p.w.params.id());
    let (tka, tkb, params) = (p.w.tka, p.w.tkb, p.w.params.clone());
    let shares = held_supply(&mut p, 100_000);

    // Without `ask` the holder isn't authorised: refused while proving.
    let (public, message, _) = held_withdraw(&p, shares);
    let no_ask = p.owner.witness(&p.w.chain, None);
    assert!(p.prove(public, vec![no_ask], message).is_err());

    // Anyone else withdrawing runs on its own (empty) position.
    let rs = p.w.ratios().0;
    assert!(p.w.withdraw_as(MALLORY, Some(MALLORY), lender, shares, rs).is_err());

    // A forged plaintext with twice the shares: the proof binds a commitment that isn't on chain.
    let (public, message, _) = held_withdraw(&p, 2 * shares);
    let mut forged = p.witness();
    let NullifierWitness::Update { account, .. } = &mut forged.nullifier else { unreachable!() };
    account.data.set_actor_state(l, held(market, 2 * shares, 0));
    let settled = p.prove(public, vec![forged], message).and_then(|tx| p.w.chain.settle(&tx));
    assert!(settled.is_err(), "inflated held shares were withdrawn");

    // Collateral can sit on a held account, but a borrow goes to a salted position, which has none.
    let message = Message::SupplyCollateral { params: params.clone(), assets: COLLATERAL, funding: None, position: lender };
    let tx = p.op("held_supply_collateral", vec![Actor::new(m.collateral_vault, tka)], message).unwrap();
    p.owner.advance(&tx, |a| {
        a.data.set_actor_state(tka, encode_balance(0));
        a.data.set_actor_state(l, held(market, shares, COLLATERAL));
    });
    let salted = p.w.chain.pda(l, position_seed(&market, &lender, &[0; 32]));
    let message = Message::Borrow { params, assets: 1000, salt: [0; 32], health: p.w.health(), to: p.owner.payout() };
    let public = vec![p.w.l(m.market), p.w.l(salted), Actor::new(p.w.feed, p.w.oracle), Actor::new(m.loan_vault, tkb)];
    let refused = p.prove(public, vec![p.witness()], message);
    assert!(refused.is_err() || p.w.chain.settle(&refused.unwrap()).is_err(), "borrowed against held collateral");
}

/// A single production lending borrow, with public collateral setup outside the timer.
#[test]
#[ignore = "real local proof benchmark"]
fn real_proof_borrow() {
    assert!(std::env::var("RISC0_DEV_MODE").is_err(), "unset RISC0_DEV_MODE for real proofs");
    let mut p = private_world();
    p.w.supply_collateral(ALICE, p.position, COLLATERAL).unwrap();
    let (m, tkb) = (p.w.accounts(), p.w.tkb);
    let health = p.w.health();
    let shares = claims::borrow_shares(BORROWED, &health.rb).unwrap();
    let message = Message::Borrow { params: p.w.params.clone(), assets: BORROWED, salt: SALT, health, to: p.owner.payout() };
    let public = vec![p.w.l(m.market), p.w.l(p.position), Actor::new(p.w.feed, p.w.oracle), Actor::new(m.loan_vault, tkb)];
    let tx = p.op("borrow", public, message).unwrap();
    let before = p.balance(tkb);
    p.owner.advance(&tx, |a| a.data.set_actor_state(tkb, encode_balance(before + BORROWED)));
    assert_eq!(p.w.position_at(p.position).borrow_shares, shares);
    assert_eq!(p.w.balance(tkb, m.loan_vault), 2_000_000 - BORROWED);
    print_timings(&p);
}

/// Plan 4.4: proving time and tx size per private op, with real proofs.
#[test]
#[ignore = "real proofs: minutes per op"]
fn real_proofs() {
    assert!(std::env::var("RISC0_DEV_MODE").is_err(), "unset RISC0_DEV_MODE for real proofs");
    let mut p = private_world();
    lifecycle(&mut p);
    print_timings(&p);
}

/// E9: proving time and tx size of held supply and withdraw, with real proofs.
#[test]
#[ignore = "real proofs: minutes per op"]
fn real_proofs_held() {
    assert!(std::env::var("RISC0_DEV_MODE").is_err(), "unset RISC0_DEV_MODE for real proofs");
    let mut p = private_lender();
    held_lifecycle(&mut p);
    print_timings(&p);
}

fn print_timings(p: &Private) {
    println!("\n| private op | proving | tx bytes |\n|---|---:|---:|");
    for (op, time, bytes) in &p.timings {
        println!("| {op} | {:.1} s | {bytes} |", time.as_secs_f64());
    }
}

#[allow(dead_code, reason = "position ids are derived by the guest; kept for reading tests")]
fn derived(p: &Private, owner: AccountId, salt: &Salt) -> AccountId {
    position_id(&p.w.lending, &p.w.params.id(), &owner, salt)
}

