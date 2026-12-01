//! Essential `oracle` test (plan Phase 1): only the feed's publisher can publish.

mod common;

use bosphorus_core::Interval;
use bosphorus_methods::ORACLE_ELF;
use bosphorus_oracle::{Feed, Message, PUBLISH_WINDOW_MS, U256, feed_seed};
use common::{Chain, addr, key};
use lee::Actor;

#[test]
fn publishing_needs_the_publishers_signature() {
    let mut chain = Chain::new();
    let oracle = chain.deploy(ORACLE_ELF, &key(9));
    let (publisher, other) = (key(1), key(2));
    let feed = Actor::new(chain.pda(oracle, feed_seed(&addr(&publisher), "TKA/TKB")), oracle);
    let as_ = |k| Actor::new(addr(k), oracle);
    chain.send(as_(&publisher), &[feed], &[&publisher], Message::CreateFeed { name: "TKA/TKB".into() }).unwrap();
    assert!(chain.send(as_(&publisher), &[feed], &[&publisher], Message::CreateFeed { name: "TKA/TKB".into() }).is_err(), "twice");
    let forged = Message::Create { publisher: addr(&other) };
    assert!(chain.send(feed, &[as_(&other)], &[&other], forged).is_err(), "straight to the feed");

    let at = chain.now;
    let publish = |price: u64| Message::Publish { price: U256::from(price), timestamp: at };
    assert!(chain.send(feed, &[as_(&publisher)], &[], publish(5)).is_err(), "unsigned");
    assert!(chain.send(feed, &[as_(&other)], &[&other], publish(5)).is_err(), "someone else signs");
    chain.send(feed, &[as_(&publisher)], &[&publisher], publish(7)).unwrap();
    let read: Feed = borsh::from_slice(&chain.state_of(feed.account_id, oracle)).unwrap();
    assert_eq!((read.price, read.updated_at, read.round), (U256::from(7u8), at, 1));

    // `Check` asserts a claim and changes nothing.
    let check = |lo: u64, hi: u64| Message::Check { claim: Interval { lo: U256::from(lo), hi: U256::from(hi) }, max_age: 60_000, window_end: at };
    chain.send(feed, &[], &[], check(7, 7)).unwrap();
    assert!(chain.send(feed, &[], &[], check(8, 9)).is_err(), "price outside the claim");

    // Replaying the same timestamp, post-dating, and publishing too late all fail.
    assert!(chain.send(feed, &[as_(&publisher)], &[&publisher], publish(8)).is_err(), "not newer");
    let future = Message::Publish { price: U256::from(8u8), timestamp: at + 1 };
    assert!(chain.send(feed, &[as_(&publisher)], &[&publisher], future).is_err(), "post-dated");
    chain.now += PUBLISH_WINDOW_MS + 1;
    let late = Message::Publish { price: U256::from(8u8), timestamp: at + 1 };
    assert!(chain.send(feed, &[as_(&publisher)], &[&publisher], late).is_err(), "expired");
}
