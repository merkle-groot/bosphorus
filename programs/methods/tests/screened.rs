//! Essential screened-market tests (design/screened-markets.md), in-process with the real guests.
//! Money safety: a screened market takes inflows only from approved lots (or market lots) summing to
//! the amount, pays outflows only into market lots, and only a lending instance the pool registered
//! can credit them; the pool must be an enabled instance at market creation. Authorisation: only the
//! lots' holder spends them. Privacy: a private lender's screened supply publishes no holder.
//!
//! `RISC0_DEV_MODE=1 cargo test -p bosphorus-methods --test screened`.

mod common;

use bosphorus_core::{WAD, claims};
use bosphorus_lending::{Claimed, Funding, Holding, Interval, MarketAccounts, Message, U256};
use bosphorus_methods::{LENDING_ELF, ORACLE_ELF, POOL_ELF, TOKEN_ELF};
use bosphorus_pool::{
    Approved, Label, Lots, Message as PoolMessage, Shard, Spend, approved_id, approved_seed, config_id, config_seed,
    decode_lots, deposit_label, escrow_id, escrow_seed, market_label, record_seed, sha256,
};
use common::{
    addr, key,
    private::{Keys, PrivateTx},
    world::{ALICE, BOB, KEEPER, MALLORY, World, ZERO, setup},
};
use lee::{AccountId, Actor};

const ASP: u8 = 21;

struct S {
    w: World,
    pool: AccountId,
}

/// The lending world with its market screened by a pool whose ASP is `ASP`, lending registered.
fn screened() -> S {
    assert!(std::env::var("RISC0_DEV_MODE").is_ok_and(|v| v == "1" || v == "true"), "run with RISC0_DEV_MODE=1");
    let mut w = setup();
    let pool = deploy_pool(&mut w, 20);
    w.admin(Message::EnableAsset { asset: pool }).unwrap();
    let mut s = S { w, pool };
    s.set_market(s.w.lending, true).unwrap();
    s.w.params.pool = Some(pool);
    s.w.create_market().unwrap();
    s
}

fn deploy_pool(w: &mut World, owner: u8) -> AccountId {
    let pool = w.chain.deploy(POOL_ELF, &key(owner));
    let actors = [Actor::new(w.chain.pda(pool, config_seed()), pool), Actor::new(w.chain.pda(pool, approved_seed()), pool)];
    w.chain.send(Actor::new(pool, pool), &actors, &[&key(owner)], PoolMessage::Init { asp: addr(&key(ASP)) }).unwrap();
    for asset in [w.tka, w.tkb] {
        w.chain.pda(pool, escrow_seed(&asset));
    }
    pool
}

impl S {
    fn m(&self) -> MarketAccounts {
        self.w.accounts()
    }

    fn p(&self, account: AccountId) -> Actor {
        Actor::new(account, self.pool)
    }

    fn escrow(&self, asset: AccountId) -> Actor {
        Actor::new(escrow_id(&self.pool, &asset), asset)
    }

    fn config(&self) -> Actor {
        self.p(config_id(&self.pool))
    }

    fn set_market_as(&mut self, signer: u8, lending: AccountId, registered: bool) -> anyhow::Result<u64> {
        let actors = [self.p(addr(&key(signer)))];
        self.w.chain.send(self.config(), &actors, &[&key(signer)], PoolMessage::SetMarket { lending, registered })
    }

    fn set_market(&mut self, lending: AccountId, registered: bool) -> anyhow::Result<u64> {
        self.set_market_as(ASP, lending, registered)
    }

    fn approved(&self) -> Approved {
        match borsh::from_slice(&self.w.chain.state_of(approved_id(&self.pool), self.pool)).unwrap() {
            Shard::Approved(approved) => approved,
            other => panic!("{other:?}"),
        }
    }

    fn lots(&self, of: AccountId) -> Lots {
        decode_lots(&self.w.chain.state_of(of, self.pool)).unwrap()
    }

    fn market_lot(&self, of: AccountId, asset: AccountId) -> u128 {
        self.lots(of).0.iter().find(|l| l.label == market_label(&asset)).map_or(0, |l| l.amount)
    }

    fn approve(&mut self, label: Label) {
        let mut set = self.approved();
        set.approve(sha256, &[label]).unwrap();
        let actors = [self.p(addr(&key(ASP))), self.p(approved_id(&self.pool))];
        self.w.chain.send(self.config(), &actors, &[&key(ASP)], PoolMessage::Approve { labels: vec![label], root: set.root }).unwrap();
    }

    /// `from` deposits publicly into lots on its own public account (a keeper's way in); approved
    /// unless `pending`.
    fn deposit(&mut self, from: u8, asset: AccountId, amount: u128, nonce: u8, pending: bool) -> Label {
        let (pool, depositor) = (self.pool, addr(&key(from)));
        let label = deposit_label(&pool, &asset, &depositor, &[nonce; 32]);
        let record = self.w.chain.pda(pool, record_seed(&label));
        let actors = [self.p(record), Actor::new(depositor, asset), self.escrow(asset)];
        let message = PoolMessage::Deposit { asset, amount, nonce: [nonce; 32], holder: depositor };
        self.w.chain.send(self.p(depositor), &actors, &[&key(from)], message).unwrap();
        if !pending {
            self.approve(label);
        }
        label
    }

    /// Spends `(label, amount)`: the market lot without a path, others with their path (a label
    /// outside the set gets the first leaf's).
    fn funding(&self, spends: &[(Label, u128)]) -> Funding {
        let set = self.approved();
        let spends = spends
            .iter()
            .map(|(label, amount)| {
                let market = [self.w.tka, self.w.tkb].iter().any(|a| market_label(a) == *label);
                let path = (!market).then(|| set.path(sha256, set.index_of(label).unwrap_or(0)).unwrap());
                Spend { label: *label, amount: *amount, path }
            })
            .collect();
        Funding { spends, root: set.root }
    }

    /// The actors a screened op on `asset` reaches besides the market's: the pool's config and
    /// escrow, and `user`'s lots.
    fn tail(&self, asset: AccountId, user: u8) -> [Actor; 3] {
        [self.config(), self.escrow(asset), self.p(addr(&key(user)))]
    }

    fn user(&self, k: u8) -> Actor {
        self.w.l(addr(&key(k)))
    }

    fn supply(&mut self, payer: u8, position: AccountId, assets: u128, funding: Option<Funding>) -> anyhow::Result<u64> {
        let (m, tkb) = (self.m(), self.w.tkb);
        let mut actors = vec![self.w.l(m.market), self.w.l(position), Actor::new(m.loan_vault, tkb)];
        actors.extend(self.tail(tkb, payer));
        let message = Message::Supply { params: self.w.params.clone(), assets, rs: self.w.ratios().0, window: self.w.window(), funding, position };
        self.w.lend(self.user(payer), message, actors, &[&key(payer)])
    }

    fn supply_collateral(&mut self, payer: u8, assets: u128, funding: Funding) -> anyhow::Result<u64> {
        let (m, tka, position) = (self.m(), self.w.tka, self.w.position_of(payer));
        let mut actors = vec![self.w.l(position), Actor::new(m.collateral_vault, tka)];
        actors.extend(self.tail(tka, payer));
        let message = Message::SupplyCollateral { params: self.w.params.clone(), assets, funding: Some(funding), position };
        self.w.lend(self.user(payer), message, actors, &[&key(payer)])
    }

    fn borrow(&mut self, owner: u8, assets: u128) -> anyhow::Result<u64> {
        let (m, tkb) = (self.m(), self.w.tkb);
        let mut actors =
            vec![self.w.l(m.market), self.w.l(self.w.position_of(owner)), Actor::new(self.w.feed, self.w.oracle), Actor::new(m.loan_vault, tkb)];
        actors.extend(self.tail(tkb, owner));
        let to = addr(&key(owner));
        let message = Message::Borrow { params: self.w.params.clone(), assets, salt: ZERO, health: self.w.health(), to };
        self.w.lend(self.user(owner), message, actors, &[&key(owner)])
    }

    fn repay(&mut self, payer: u8, shares: u128, funding: Funding) -> anyhow::Result<u64> {
        let (m, tkb, position) = (self.m(), self.w.tkb, self.w.position_of(payer));
        let mut actors = vec![self.w.l(m.market), self.w.l(position), Actor::new(m.loan_vault, tkb)];
        actors.extend(self.tail(tkb, payer));
        let rb = self.w.ratios().1;
        let message = Message::Repay { params: self.w.params.clone(), shares, rb, window: self.w.window(), funding: Some(funding), position };
        self.w.lend(self.user(payer), message, actors, &[&key(payer)])
    }

    fn withdraw(&mut self, owner: u8, shares: u128) -> anyhow::Result<u64> {
        let (m, tkb) = (self.m(), self.w.tkb);
        let mut actors = vec![self.w.l(m.market), self.w.l(self.w.position_of(owner)), Actor::new(m.loan_vault, tkb)];
        actors.extend(self.tail(tkb, owner));
        let (rs, to) = (self.w.ratios().0, addr(&key(owner)));
        let message = Message::Withdraw { params: self.w.params.clone(), shares, holding: Holding::Position(ZERO), rs, window: self.w.window(), to };
        self.w.lend(self.user(owner), message, actors, &[&key(owner)])
    }

    fn withdraw_collateral(&mut self, owner: u8, assets: u128) -> anyhow::Result<u64> {
        let (m, tka) = (self.m(), self.w.tka);
        let mut actors = vec![
            self.w.l(m.market),
            self.w.l(self.w.position_of(owner)),
            Actor::new(self.w.feed, self.w.oracle),
            Actor::new(m.collateral_vault, tka),
        ];
        actors.extend(self.tail(tka, owner));
        let to = addr(&key(owner));
        let health = Some(self.w.health());
        let message = Message::WithdrawCollateral { params: self.w.params.clone(), assets, holding: Holding::Position(ZERO), health, to };
        self.w.lend(self.user(owner), message, actors, &[&key(owner)])
    }

    /// Alice borrows against 1,000,000 TKA from lots; bob lends 3,000,000 TKB from lots.
    fn funded(&mut self) {
        let (tka, tkb) = (self.w.tka, self.w.tkb);
        let lent = self.deposit(BOB, tkb, 3_000_000, 1, false);
        self.supply(BOB, self.w.position_of(BOB), 3_000_000, Some(self.funding(&[(lent, 3_000_000)]))).unwrap();
        let collateral = self.deposit(ALICE, tka, 1_000_000, 2, false);
        self.supply_collateral(ALICE, 1_000_000, self.funding(&[(collateral, 1_000_000)])).unwrap();
    }
}

/// Inflows: only approved lots (or a market lot), only summing to the amount, never a direct
/// transfer, only the holder's own lots.
#[test]
fn a_screened_market_takes_only_approved_lots() {
    let mut s = screened();
    let tkb = s.w.tkb;
    let approved = s.deposit(BOB, tkb, 1_000, 1, false);
    let pending = s.deposit(BOB, tkb, 500, 2, true);
    let position = s.w.position_of(BOB);
    assert!(s.supply(BOB, position, 1_000, None).is_err(), "a direct payment into a screened market");
    let m = s.m();
    let direct = vec![s.w.l(m.market), s.w.l(position), Actor::new(addr(&key(BOB)), tkb), Actor::new(m.loan_vault, tkb)];
    let message = Message::Supply { params: s.w.params.clone(), assets: 1_000, rs: s.w.ratios().0, window: s.w.window(), funding: None, position };
    assert!(s.w.lend(s.user(BOB), message, direct, &[&key(BOB)]).is_err(), "a direct payment without the pool");
    assert!(s.supply(BOB, position, 500, Some(s.funding(&[(pending, 500)]))).is_err(), "a pending lot paid");
    assert!(s.supply(BOB, position, 600, Some(s.funding(&[(approved, 500), (pending, 100)]))).is_err(), "a pending lot mixed in");
    assert!(s.supply(BOB, position, 1_000, Some(s.funding(&[(approved, 900)]))).is_err(), "lots short of the amount");
    assert!(s.supply(BOB, position, 900, Some(s.funding(&[(approved, 1_000)]))).is_err(), "lots above the amount");
    assert!(s.supply(BOB, position, 1_001, Some(s.funding(&[(approved, 1_001)]))).is_err(), "more than the lot holds");
    assert!(s.supply(MALLORY, position, 1_000, Some(s.funding(&[(approved, 1_000)]))).is_err(), "someone else's lot");
    let fake = Spend { label: approved, amount: 1_000, path: None };
    let no_path = Funding { spends: vec![fake], root: s.approved().root };
    assert!(s.supply(BOB, position, 1_000, Some(no_path)).is_err(), "a deposit's lot spent without a path");

    s.supply(BOB, position, 600, Some(s.funding(&[(approved, 600)]))).unwrap();
    assert_eq!((s.w.balance(tkb, s.m().loan_vault), s.w.balance(tkb, s.escrow(tkb).account_id)), (600, 900));
    assert_eq!(s.lots(addr(&key(BOB))).total(tkb.value()), 900);
    assert!(s.w.position(BOB).supply_shares > 0);
}

/// Outflows land as market lots; a market lot pays back in without a path and out of the pool;
/// it has no ragequit.
#[test]
fn outflows_land_as_market_lots_and_pay_back_in() {
    let mut s = screened();
    s.funded();
    let (tka, tkb, alice) = (s.w.tka, s.w.tkb, addr(&key(ALICE)));
    let tkb_before = s.w.balance(tkb, alice);
    s.borrow(ALICE, 1_000_000).unwrap();
    assert_eq!(s.market_lot(alice, tkb), 1_000_000, "the borrow is alice's market lot");
    assert_eq!(s.w.balance(tkb, alice), tkb_before, "nothing paid to her balance");
    assert_eq!(s.w.balance(tkb, s.escrow(tkb).account_id), 1_000_000);

    let shares = s.w.position(ALICE).borrow_shares;
    let assets = claims::repay_assets(shares, &s.w.ratios().1).unwrap();
    // The borrowed lot, topped up from an approved lot for the rounding (repay pays up).
    let extra = s.deposit(ALICE, tkb, 10, 9, false);
    let mut spends = vec![(market_label(&tkb), assets.min(1_000_000))];
    if assets > 1_000_000 {
        spends.push((extra, assets - 1_000_000));
    }
    let funding = s.funding(&spends);
    s.repay(ALICE, shares, funding).unwrap();
    assert_eq!(s.w.position(ALICE).borrow_shares, 0);
    assert_eq!(s.market_lot(alice, tkb), 0);

    s.withdraw_collateral(ALICE, 400_000).unwrap();
    assert_eq!(s.market_lot(alice, tka), 400_000, "collateral back as a market lot");
    let bob_shares = s.w.position(BOB).supply_shares;
    s.withdraw(BOB, bob_shares / 2).unwrap();
    assert!(s.market_lot(addr(&key(BOB)), tkb) > 0, "a lender's withdrawal as a market lot");

    // Out of the pool: the market lot pays out without a path.
    let to = addr(&key(30));
    let spends = vec![Spend { label: market_label(&tka), amount: 400_000, path: None }];
    let message = PoolMessage::Withdraw { asset: tka, spends, root: [0; 32], to };
    s.w.chain.send(s.p(alice), &[s.config(), s.escrow(tka), Actor::new(to, tka)], &[&key(ALICE)], message).unwrap();
    assert_eq!(s.w.balance(tka, to), 400_000);
    assert_eq!(s.market_lot(alice, tka), 0);

    s.withdraw_collateral(ALICE, 100_000).unwrap();
    let message = PoolMessage::Ragequit { asset: tka, label: market_label(&tka), amount: 100_000, depositor: alice };
    assert!(s.w.chain.send(s.p(alice), &[s.escrow(tka), Actor::new(alice, tka)], &[&key(ALICE)], message).is_err(), "a market lot ragequit");
}

/// Only a lending instance the pool registered pays into market lots; nobody calls `Pay` directly.
#[test]
fn only_a_registered_lending_pays_into_lots() {
    let mut s = screened();
    s.funded();
    s.set_market(s.w.lending, false).unwrap();
    assert!(s.borrow(ALICE, 1_000).is_err(), "an unregistered lending paid into a lot");
    s.set_market(s.w.lending, true).unwrap();
    s.borrow(ALICE, 1_000).unwrap();

    // Sent straight to the pool, `Pay` comes from no lending instance.
    let tkb = s.w.tkb;
    let mallory = addr(&key(MALLORY));
    let pay = PoolMessage::Pay { asset: tkb, amount: 1, holder: mallory };
    assert!(s.w.chain.send(s.config(), &[s.p(mallory)], &[&key(MALLORY)], pay).is_err(), "a direct Pay");
    assert!(s.set_market_as(MALLORY, mallory, true).is_err(), "only the ASP registers");
}

/// The pool's escrow holds the vaults' tokens, so a screened market needs its pool instance enabled;
/// another instance of the same bytecode isn't.
#[test]
fn create_market_checks_the_pool() {
    let mut w = setup();
    let pool = deploy_pool(&mut w, 20);
    w.params.pool = Some(pool);
    w.params.lltv = 7 * WAD / 10; // a new market id
    w.admin(Message::EnableLltv { lltv: w.params.lltv }).unwrap();
    assert!(w.create_market().is_err(), "a screened market with a pool not enabled");
    w.admin(Message::EnableAsset { asset: pool }).unwrap();
    let other = deploy_pool(&mut w, 22);
    w.params.pool = Some(other);
    assert!(w.create_market().is_err(), "another pool instance");
    w.params.pool = Some(pool);
    w.create_market().unwrap();
}

/// A liquidator repays from its lots; the seized collateral lands as its market lot.
#[test]
fn a_screened_liquidation() {
    let mut s = screened();
    s.funded();
    s.borrow(ALICE, 2_000_000).unwrap();
    s.w.publish("2.0");
    let (tka, tkb, keeper) = (s.w.tka, s.w.tkb, addr(&key(KEEPER)));
    let p = s.w.position(ALICE);
    let claimed = Claimed { collateral: p.collateral, borrow_shares: p.borrow_shares };
    let (price, rb) = (Interval { lo: U256::ZERO, hi: s.w.price() }, s.w.ratios().1);
    let amount = claims::full_liquidation(&claimed, &price, &rb, s.w.params.lltv).unwrap();
    let l = claims::liquidation(amount, &claimed, &price, &rb, s.w.params.lltv).unwrap();
    let lot = s.deposit(KEEPER, tkb, l.repaid_assets, 7, false);
    let m = s.m();
    let position = s.w.position_of(ALICE);
    let actors = vec![
        s.w.l(m.market),
        s.w.l(position),
        Actor::new(s.w.feed, s.w.oracle),
        Actor::new(m.loan_vault, tkb),
        Actor::new(m.collateral_vault, tka),
        s.config(),
        s.escrow(tkb),
        s.escrow(tka),
        s.p(keeper),
    ];
    let (params, window) = (s.w.params.clone(), s.w.window());
    let message = |funding| Message::Liquidate { params: params.clone(), claimed, amount, price, rb, window, funding, position, to: keeper };
    assert!(s.w.lend(s.user(KEEPER), message(None), actors.clone(), &[&key(KEEPER)]).is_err(), "a liquidation paid directly");
    let funding = s.funding(&[(lot, l.repaid_assets)]);
    s.w.lend(s.user(KEEPER), message(Some(funding)), actors, &[&key(KEEPER)]).unwrap();
    assert_eq!(s.market_lot(keeper, tka), l.seized);
    assert_eq!(s.lots(keeper).total(tkb.value()), 0);
}

/// A private lender supplies from its lots into shares held on the same private account, and
/// withdraws them back into its market lot. Nothing published names the lender or its labels.
#[test]
fn a_private_screened_lender() {
    let mut s = screened();
    let (pool, tkb, l, m) = (s.pool, s.w.tkb, s.w.lending, s.m());
    let mut lender = s.w.chain.private_account(Keys::new(60), &[]);
    let id = lender.keys.id();
    let programs = [(l, LENDING_ELF), (s.w.tka, TOKEN_ELF), (tkb, TOKEN_ELF), (s.w.oracle, ORACLE_ELF), (pool, POOL_ELF)];
    // Bob's public deposit lands in the lender's lots (as the app's screened dive does), at its
    // blinded address.
    let bob = addr(&key(BOB));
    let label = deposit_label(&pool, &tkb, &bob, &[5; 32]);
    let record = s.w.chain.pda(pool, record_seed(&label));
    let message = PoolMessage::Deposit { asset: tkb, amount: 5_000, nonce: [5; 32], holder: lender.payout() };
    let public = vec![s.p(record), Actor::new(bob, tkb), s.escrow(tkb)];
    let tx = PrivateTx { root: s.p(bob), public, signers: &[&key(BOB)], witnesses: vec![lender.witness(&s.w.chain, None)], programs: &programs };
    let tx = s.w.chain.prove(tx, message).unwrap();
    s.w.chain.settle(&tx).unwrap();
    let mut lots = Lots::default();
    lots.credit(bosphorus_pool::Lot { asset: *tkb.value(), label, amount: 5_000 }).unwrap();
    lender.advance(&tx, |a| a.data.set_actor_state(pool, bosphorus_pool::encode_lots(lots.clone()).into()));
    s.approve(label);

    let secrets: Vec<_> = lender.keys.identifying_bytes().into_iter().chain([("label", label.to_vec())]).collect();
    let unlinked = |tx: &lee::PrivacyPreservingTransaction| {
        for actor in tx.message().public_context.actors.keys() {
            assert!([m.market, m.loan_vault, config_id(&pool), escrow_id(&pool, &tkb)].contains(&actor.account_id), "touched {actor:?}");
        }
        let bytes = borsh::to_vec(tx).unwrap();
        for (what, needle) in &secrets {
            assert!(!bytes.windows(needle.len()).any(|w| w == needle), "{what} published");
        }
    };
    let rs = s.w.ratios().0;
    let funding = Some(s.funding(&[(label, 5_000)]));
    let message = Message::Supply { params: s.w.params.clone(), assets: 5_000, rs, window: s.w.window(), funding, position: id };
    let public = vec![s.w.l(m.market), Actor::new(m.loan_vault, tkb), s.config(), s.escrow(tkb)];
    let witness = lender.witness(&s.w.chain, Some(&[l, pool]));
    s.w.register();
    let tx = PrivateTx { root: s.w.l(id), public, signers: &[], witnesses: vec![witness], programs: &programs };
    let tx = s.w.chain.prove(tx, message).unwrap();
    s.w.chain.settle(&tx).unwrap();
    unlinked(&tx);
    assert_eq!(s.w.balance(tkb, m.loan_vault), 5_000);
    let shares = claims::supply_shares(5_000, &rs).unwrap();
    let market_id = s.w.params.id();
    let position = |supply_shares| {
        let p = bosphorus_lending::Position { market_id, supply_shares, ..Default::default() };
        borsh::to_vec(&bosphorus_lending::Shard::Position(p)).unwrap()
    };
    lender.advance(&tx, |a| {
        a.data.set_actor_state(pool, Vec::new().into());
        a.data.set_actor_state(l, position(shares).into());
    });

    let rs = s.w.ratios().0;
    let assets = claims::withdraw_assets(shares, &rs).unwrap();
    let message = Message::Withdraw { params: s.w.params.clone(), shares, holding: Holding::Held, rs, window: s.w.window(), to: lender.payout() };
    let public = vec![s.w.l(m.market), Actor::new(m.loan_vault, tkb), s.config(), s.escrow(tkb)];
    let witness = lender.witness(&s.w.chain, Some(&[l, pool]));
    let tx = PrivateTx { root: s.w.l(id), public, signers: &[], witnesses: vec![witness], programs: &programs };
    let tx = s.w.chain.prove(tx, message).unwrap();
    s.w.chain.settle(&tx).unwrap();
    unlinked(&tx);
    let mut lots = Lots::default();
    lots.merge(bosphorus_pool::Lot { asset: *tkb.value(), label: market_label(&tkb), amount: assets }).unwrap();
    lender.advance(&tx, |a| {
        a.data.set_actor_state(pool, bosphorus_pool::encode_lots(lots).into());
        a.data.set_actor_state(l, position(0).into());
    });
    assert_eq!(s.w.balance(tkb, escrow_id(&pool, &tkb)), assets);
}
