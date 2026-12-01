//! Essential faucet tests (onboarding), in-process with the real guests. Money safety: a claim pays
//! exactly the configured drop, once per cooldown per (claimer, asset), only on the claimer's
//! authorisation; only this faucet's mint PDA mints. A private account claims privately, its
//! record staying in the proof.
//!
//! `RISC0_DEV_MODE=1 cargo test -p bosphorus-methods --test faucet`.

mod common;

use bosphorus_faucet::{
    CLAIM_WINDOW_MS, Drop, Message, Record, claim_actors, config_id, config_seed, custody_id, mint_authority, mint_seed,
};
use bosphorus_methods::{FAUCET_ELF, TOKEN_ELF};
use common::{
    Chain, Key, addr, key,
    private::{Keys, PrivateTx},
};
use lee::{AccountId, Actor};
use lee_core::native_token::{NATIVE_TOKEN_PROGRAM_ID as NATIVE, decode_balance, encode_balance};

const DEPLOYER: u8 = 1;
const ALICE: u8 = 2;
const BOB: u8 = 3;
const DAY: u64 = 24 * 60 * 60 * 1000;
const USDC_DROP: u128 = 10_000_000_000;
const GAS_DROP: u128 = 5_000_000;

struct World {
    chain: Chain,
    faucet: AccountId,
    usdc: AccountId,
}

fn token(chain: &mut Chain, owner: u8, mint_authority: AccountId, decimals: u8) -> AccountId {
    let token = chain.deploy(TOKEN_ELF, &key(owner));
    let config = Actor::new(chain.pda(token, bosphorus_token::config_seed()), token);
    let init = bosphorus_token::Message::Init { mint_authority, decimals };
    chain.send(Actor::new(token, token), &[config], &[&key(owner)], init).unwrap();
    token
}

fn init(chain: &mut Chain, faucet: AccountId, owner: &Key, drops: Vec<Drop>, cooldown_ms: u64) -> anyhow::Result<u64> {
    let config = Actor::new(chain.pda(faucet, config_seed()), faucet);
    chain.send(Actor::new(faucet, faucet), &[config], &[owner], Message::Init { drops, cooldown_ms })
}

fn setup() -> World {
    let mut chain = Chain::new();
    let faucet = chain.deploy(FAUCET_ELF, &key(10));
    chain.pda(faucet, mint_seed());
    let usdc = token(&mut chain, 11, mint_authority(&faucet), 6);
    let drops = vec![Drop { asset: usdc, amount: USDC_DROP }, Drop { asset: NATIVE, amount: GAS_DROP }];
    init(&mut chain, faucet, &key(10), drops, DAY).unwrap();
    // The custody PDA's native, as a plain transfer would put it there.
    chain.state = chain.state.clone().with_public_account_balances([(custody_id(&faucet), 3 * GAS_DROP)]);
    let _ = DEPLOYER;
    World { chain, faucet, usdc }
}

impl World {
    fn claim_msg(&self, asset: AccountId, amount: u128, cooldown_ms: u64, t: u64, to: AccountId) -> Message {
        Message::Claim { asset, amount, cooldown_ms, t, to }
    }

    fn send_claim(&mut self, faucet: AccountId, signer: Option<u8>, claimer: u8, message: Message) -> anyhow::Result<u64> {
        let Message::Claim { asset, to, .. } = message else { unreachable!() };
        let actors = claim_actors(&faucet, &asset, addr(&key(claimer)), to);
        let signers: Vec<_> = signer.iter().map(|s| key(*s)).collect();
        let signers: Vec<_> = signers.iter().collect();
        self.chain.send(actors[0], &actors[1..], &signers, message)
    }

    fn claim_as(&mut self, signer: Option<u8>, claimer: u8, asset: AccountId, amount: u128, cooldown_ms: u64) -> anyhow::Result<u64> {
        let message = self.claim_msg(asset, amount, cooldown_ms, self.chain.now, addr(&key(claimer)));
        self.send_claim(self.faucet, signer, claimer, message)
    }

    fn claim(&mut self, claimer: u8, asset: AccountId, amount: u128) -> anyhow::Result<u64> {
        self.claim_as(Some(claimer), claimer, asset, amount, DAY)
    }

    fn balance(&self, asset: AccountId, of: AccountId) -> u128 {
        decode_balance(&self.chain.state_of(of, asset)).unwrap_or(0)
    }

    fn native(&self, of: AccountId) -> u128 {
        self.chain.state.get_account_by_id(of).data.native_balance().unwrap_or(0)
    }
}

#[test]
fn a_claim_pays_the_drop_once_per_cooldown() {
    let mut w = setup();
    let (usdc, alice) = (w.usdc, addr(&key(ALICE)));
    w.claim(ALICE, usdc, USDC_DROP).unwrap();
    assert_eq!(w.balance(usdc, alice), USDC_DROP);

    w.chain.now += DAY - 1;
    assert!(w.claim(ALICE, usdc, USDC_DROP).is_err(), "within the cooldown");
    // Another claimer, and another asset for the same claimer, have their own cooldowns.
    w.claim(BOB, usdc, USDC_DROP).unwrap();
    w.chain.now += 1;
    w.claim(ALICE, usdc, USDC_DROP).unwrap();
    assert_eq!(w.balance(usdc, alice), 2 * USDC_DROP);
    let record: Record = borsh::from_slice(&w.chain.state_of(alice, w.faucet)).unwrap();
    assert_eq!(record.last_claim(&usdc), Some(w.chain.now));
    let supply = borsh::from_slice::<bosphorus_token::Config>(&w.chain.state_of(bosphorus_token::config_id(&usdc), usdc));
    assert_eq!(supply.unwrap().total_supply, 3 * USDC_DROP);
}

#[test]
fn claims_must_match_the_config_and_be_signed() {
    let mut w = setup();
    let usdc = w.usdc;
    assert!(w.claim(ALICE, usdc, USDC_DROP + 1).is_err(), "more than the drop");
    assert!(w.claim(ALICE, usdc, USDC_DROP - 1).is_err(), "not the drop");
    assert!(w.claim_as(Some(ALICE), ALICE, usdc, USDC_DROP, 0).is_err(), "cooldown claimed as 0");
    assert!(w.claim_as(None, ALICE, usdc, USDC_DROP, DAY).is_err(), "unsigned");
    assert!(w.claim_as(Some(BOB), ALICE, usdc, USDC_DROP, DAY).is_err(), "signed by someone else");

    // A claimed time in the future is outside the window; one too far back is too.
    let alice = addr(&key(ALICE));
    let late = w.claim_msg(usdc, USDC_DROP, DAY, w.chain.now + 1, alice);
    assert!(w.send_claim(w.faucet, Some(ALICE), ALICE, late).is_err(), "t in the future");
    let early = w.claim_msg(usdc, USDC_DROP, DAY, w.chain.now - CLAIM_WINDOW_MS, alice);
    assert!(w.send_claim(w.faucet, Some(ALICE), ALICE, early).is_err(), "t past its window");
    // The config takes a drop check only from this faucet.
    let forged = Message::CheckDrop { asset: usdc, amount: 1, cooldown_ms: 0 };
    assert!(w.chain.send(Actor::new(config_id(&w.faucet), w.faucet), &[], &[&key(ALICE)], forged).is_err(), "only a claim checks a drop");
    assert_eq!(w.balance(usdc, alice), 0);
}

#[test]
fn only_this_faucets_pda_mints() {
    let mut w = setup();
    // A second faucet on the same bytecode lists USDC, but isn't its mint authority.
    let first = w.chain.header(w.faucet).program_first_segment;
    let other = w.chain.instance(first, &key(20));
    w.chain.pda(other, mint_seed());
    let drops = vec![Drop { asset: w.usdc, amount: USDC_DROP }];
    init(&mut w.chain, other, &key(20), drops, DAY).unwrap();
    let message = w.claim_msg(w.usdc, USDC_DROP, DAY, w.chain.now, addr(&key(ALICE)));
    assert!(w.send_claim(other, Some(ALICE), ALICE, message).is_err(), "not the mint authority");
    // And nobody can re-init the real one.
    let drops = vec![Drop { asset: w.usdc, amount: u128::MAX }];
    let faucet = w.faucet;
    assert!(init(&mut w.chain, faucet, &key(10), drops, 0).is_err());
}

#[test]
fn gas_comes_out_of_custody() {
    let mut w = setup();
    let custody = custody_id(&w.faucet);
    for claimer in [ALICE, BOB, 4] {
        w.claim(claimer, NATIVE, GAS_DROP).unwrap();
        assert_eq!(w.native(addr(&key(claimer))), GAS_DROP);
    }
    assert_eq!(w.native(custody), 0);
    assert!(w.claim(5, NATIVE, GAS_DROP).is_err(), "custody is empty");
    assert!(w.claim(ALICE, NATIVE, GAS_DROP).is_err(), "within the cooldown");
}

#[test]
fn a_private_account_claims_gas_privately() {
    let mut w = setup();
    // Carol's wallet: a public account with no native, and a private account.
    let everyday = addr(&key(6));
    let private = w.chain.private_account(Keys::new(7), &[]);
    let claimer = private.keys.id();
    let actors = claim_actors(&w.faucet, &NATIVE, claimer, everyday);
    let message = w.claim_msg(NATIVE, GAS_DROP, DAY, w.chain.now, everyday);
    let faucet = w.faucet;
    let claim = |w: &World, witness| {
        let tx = PrivateTx { root: actors[0], public: actors[1..].to_vec(), signers: &[], witnesses: vec![witness], programs: &[(faucet, FAUCET_ELF)] };
        w.chain.prove(tx, message.clone())
    };
    let tx = claim(&w, private.witness(&w.chain, Some(&[faucet]))).unwrap();
    w.chain.settle(&tx).unwrap();
    assert_eq!(w.native(everyday), GAS_DROP);
    // Nothing public says who claimed: the record is in the private account.
    assert!(w.chain.state_of(claimer, w.faucet).is_empty());

    // An unauthorised private account can't claim (no authorisation key).
    let stranger = w.chain.private_account(Keys::new(8), &[]);
    let actors = claim_actors(&w.faucet, &NATIVE, stranger.keys.id(), everyday);
    let tx = PrivateTx { root: actors[0], public: actors[1..].to_vec(), signers: &[], witnesses: vec![stranger.witness(&w.chain, None)], programs: &[(faucet, FAUCET_ELF)] };
    let unsigned = w.chain.prove(tx, message.clone());
    assert!(unsigned.is_err() || w.chain.settle(&unsigned.unwrap()).is_err());
    assert_eq!(w.native(everyday), GAS_DROP);
}

#[test]
fn a_private_account_claims_tokens_into_itself() {
    let mut w = setup();
    let mut private = w.chain.private_account(Keys::new(9), &[]);
    let id = private.keys.id();
    let (usdc, faucet) = (w.usdc, w.faucet);
    let actors = claim_actors(&faucet, &usdc, id, id);
    let message = w.claim_msg(usdc, USDC_DROP, DAY, w.chain.now, id);
    // The root and `to` are the private account itself; the rest is public.
    let public: Vec<Actor> = actors[1..].iter().filter(|a| a.account_id != id).copied().collect();
    let programs = [(faucet, FAUCET_ELF), (usdc, TOKEN_ELF)];
    let tx = PrivateTx { root: actors[0], public: public.clone(), signers: &[], witnesses: vec![private.witness(&w.chain, Some(&[faucet]))], programs: &programs };
    let tx = w.chain.prove(tx, message.clone()).unwrap();
    w.chain.settle(&tx).unwrap();
    let now = w.chain.now;
    private.advance(&tx, |a| {
        a.data.set_actor_state(usdc, encode_balance(USDC_DROP));
        a.data.set_actor_state(faucet, borsh::to_vec(&Record { last: vec![(usdc, now)] }).unwrap().into());
    });
    // Nothing public holds the drop, and the second claim within a day is refused.
    assert_eq!(w.balance(usdc, id), 0);
    let tx = PrivateTx { root: actors[0], public, signers: &[], witnesses: vec![private.witness(&w.chain, Some(&[faucet]))], programs: &programs };
    let again = w.chain.prove(tx, message);
    assert!(again.is_err() || w.chain.settle(&again.unwrap()).is_err(), "within the cooldown");
}
