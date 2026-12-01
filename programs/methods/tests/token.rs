//! Essential `token` tests (plan Phase 1): authorisation of debits and mints, PDA seeds,
//! canonical balances.

mod common;

use bosphorus_methods::{TEST_CALLER_ELF, TOKEN_ELF};
use bosphorus_token::{Config, Message, config_id, encode_balance};
use common::{Chain, Key, addr, key};
use lee::{AccountId, Actor};
use lee_core::{native_token, program::PdaSeed};

struct Token {
    chain: Chain,
    token: AccountId,
}

/// A token instance initialised with `key(1)` as mint authority, and 100 minted to alice (`key(2)`).
fn setup() -> Token {
    let mut chain = Chain::new();
    let deployer = key(9);
    let token = chain.deploy(TOKEN_ELF, &deployer);
    let init = Message::Init { mint_authority: addr(&key(1)), decimals: 6 };
    chain.pda(token, bosphorus_token::config_seed());
    chain.send(Actor::new(token, token), &[Actor::new(config_id(&token), token)], &[&deployer], init).unwrap();
    let mut t = Token { chain, token };
    t.mint(&key(1), addr(&key(2)), 100).unwrap();
    t
}

impl Token {
    fn actor(&self, account: AccountId) -> Actor {
        Actor::new(account, self.token)
    }

    fn mint_as(&mut self, authority: AccountId, signers: &[&Key], to: AccountId, amount: u128) -> anyhow::Result<()> {
        let actors = [self.actor(config_id(&self.token)), self.actor(to)];
        self.chain.send(self.actor(authority), &actors, signers, Message::Mint { to, amount }).map(drop)
    }

    fn mint(&mut self, authority: &Key, to: AccountId, amount: u128) -> anyhow::Result<()> {
        self.mint_as(addr(authority), &[authority], to, amount)
    }

    fn transfer(&mut self, from: AccountId, to: AccountId, signers: &[&Key], amount: u128) -> anyhow::Result<()> {
        let to_actor = self.actor(to);
        self.chain.send(self.actor(from), &[to_actor], signers, Message::Transfer { to, amount }).map(drop)
    }

    fn balance(&self, of: AccountId) -> u128 {
        bosphorus_token::decode_balance(&self.chain.state_of(of, self.token)).unwrap()
    }

    fn config(&self) -> Config {
        borsh::from_slice(&self.chain.state_of(config_id(&self.token), self.token)).unwrap()
    }
}

#[test]
fn a_debit_needs_the_senders_authorisation() {
    let mut t = setup();
    let (alice, bob) = (addr(&key(2)), addr(&key(3)));
    assert!(t.transfer(alice, bob, &[], 10).is_err(), "unsigned");
    assert!(t.transfer(alice, bob, &[&key(3)], 10).is_err(), "signed by the recipient");
    t.transfer(alice, bob, &[&key(2)], 10).unwrap();
    assert_eq!((t.balance(alice), t.balance(bob)), (90, 10));
    assert!(t.transfer(alice, bob, &[&key(2)], 91).is_err(), "overdraft");
    assert_eq!((t.balance(alice), t.balance(bob)), (90, 10));
}

#[test]
fn only_this_token_credits() {
    let mut t = setup();
    let alice = addr(&key(2));
    // A credit sent straight to a holder, as the tx's root: not from this token.
    assert!(t.chain.send(t.actor(alice), &[], &[&key(2)], Message::Credit(1_000)).is_err());
    assert_eq!(t.balance(alice), 100);
}

#[test]
fn a_pda_debit_needs_the_right_seed() {
    let mut t = setup();
    let caller = t.chain.deploy(TEST_CALLER_ELF, &key(20));
    let seed = [0x51; 32];
    let vault = t.chain.pda(caller, PdaSeed::new(seed));
    t.mint(&key(1), vault, 50).unwrap();
    let bob = addr(&key(3));
    let token = t.token;
    let pay = |t: &mut Token, program: AccountId, from: AccountId, seed: [u8; 32], amount: u128| {
        let actors = [Actor::new(from, token), Actor::new(bob, token)];
        t.chain.send(Actor::new(bob, program), &actors, &[], (token, seed, amount, from, bob))
    };

    assert!(pay(&mut t, caller, vault, [0x52; 32], 5).is_err(), "wrong seed");
    assert!(pay(&mut t, caller, addr(&key(2)), seed, 5).is_err(), "seed of another account");
    pay(&mut t, caller, vault, seed, 5).unwrap();
    assert_eq!((t.balance(vault), t.balance(bob)), (45, 5));

    // Another program can't move it: the PDA belongs to `caller`.
    let other = t.chain.instance(t.chain.header(caller).program_first_segment, &key(21));
    assert!(pay(&mut t, other, vault, seed, 5).is_err());
    assert_eq!(t.balance(vault), 45);
}

#[test]
fn minting_needs_the_authority() {
    let mut t = setup();
    let alice = addr(&key(2));
    assert!(t.mint(&key(2), alice, 1).is_err(), "signed, but not the authority");
    assert!(t.mint_as(addr(&key(1)), &[], alice, 1).is_err(), "authority didn't sign");
    // The config takes a mint only from this token's own mint path.
    let forged = Message::MintBy { authority: addr(&key(1)), to: alice, amount: 1 };
    let config = t.actor(config_id(&t.token));
    assert!(t.chain.send(config, &[t.actor(alice)], &[&key(1)], forged).is_err(), "straight to the config");
    t.mint(&key(1), alice, 1).unwrap();
    assert_eq!(t.balance(alice), 101);
    assert_eq!(t.config().total_supply, 101);
}

#[test]
fn only_the_header_key_can_init_once() {
    let mut chain = Chain::new();
    let deployer = key(9);
    let token = chain.deploy(TOKEN_ELF, &deployer);
    let config = Actor::new(chain.pda(token, bosphorus_token::config_seed()), token);
    let init = |authority: u8| Message::Init { mint_authority: addr(&key(authority)), decimals: 6 };

    assert!(chain.send(Actor::new(token, token), &[config], &[], init(5)).is_err(), "unsigned");
    let squatter = Actor::new(addr(&key(5)), token);
    assert!(chain.send(squatter, &[config], &[&key(5)], init(5)).is_err(), "signed by someone else");
    let forged = Message::InitConfig(Config { mint_authority: addr(&key(5)), decimals: 6, total_supply: 0 });
    assert!(chain.send(config, &[], &[&key(5)], forged).is_err(), "straight to the config");
    chain.send(Actor::new(token, token), &[config], &[&deployer], init(1)).unwrap();
    assert!(chain.send(Actor::new(token, token), &[config], &[&deployer], init(5)).is_err(), "second init");
}

#[test]
fn balances_use_the_native_encoding() {
    let mut t = setup();
    let (alice, bob) = (addr(&key(2)), addr(&key(3)));
    assert_eq!(t.chain.state_of(alice, t.token), encode_balance(100).into_inner());
    t.transfer(alice, bob, &[&key(2)], 100).unwrap();
    assert!(t.chain.state_of(alice, t.token).is_empty(), "zero balance is an empty state");
    assert_eq!(t.chain.state_of(bob, t.token), encode_balance(100).into_inner());
    // `lending` moves native and custom tokens with the same message bytes.
    assert_eq!(
        borsh::to_vec(&Message::Transfer { to: bob, amount: 7 }).unwrap(),
        borsh::to_vec(&native_token::Message::Transfer { to: bob, amount: 7 }).unwrap(),
    );
}
