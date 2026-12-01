use bosphorus_core::claims;
use bosphorus_oracle::{Feed, MAX_NAME_LEN, Message, PUBLISH_WINDOW_MS, feed_seed};
use lee_core::{
    account::{AccountId, Actor},
    program::{ReceiveInput, Response, SyncMessage, TimestampValidityWindow},
};

lee_core::actor_entrypoint!(handle);

fn feed(input: &ReceiveInput) -> Feed {
    borsh::from_slice(&input.pre_state).expect("no feed here")
}

fn handle(input: &ReceiveInput, message: Message) -> Response {
    let this = input.receiver.program_account_id;
    match message {
        Message::CreateFeed { name } => {
            assert!(input.is_authorized(), "publisher must sign");
            assert!(name.len() <= MAX_NAME_LEN, "feed name too long");
            let publisher = input.receiver.account_id;
            let seed = feed_seed(&publisher, &name);
            let feed = Actor::new(AccountId::for_public_pda(&this, &seed), this);
            Response::keep_state().send(SyncMessage::new(feed, &Message::Create { publisher }).with_pda_seeds([seed]))
        }
        Message::Create { publisher } => {
            assert_eq!(input.from, Some(Actor::new(publisher, this)), "only the publisher creates its feed");
            assert!(input.pre_state.is_empty(), "feed already exists");
            let feed = Feed { price: Default::default(), updated_at: 0, round: 0, publisher };
            Response::set_state(borsh::to_vec(&feed).unwrap())
        }
        Message::Publish { price, timestamp } => {
            let feed = feed(input);
            assert!(input.grants.contains(&Actor::new(feed.publisher, this)), "publisher must sign");
            assert!(!price.is_zero(), "zero price");
            assert!(timestamp > feed.updated_at, "stale publish");
            let end = timestamp.checked_add(PUBLISH_WINDOW_MS).expect("timestamp overflow");
            let next = Feed { price, updated_at: timestamp, round: feed.round + 1, publisher: feed.publisher };
            Response::set_state(borsh::to_vec(&next).unwrap())
                .timestamp_window(TimestampValidityWindow::try_from(timestamp..end).unwrap())
        }
        Message::Check { claim, max_age, window_end } => {
            let feed = feed(input);
            claims::check_price(&claim, feed.price, feed.updated_at, max_age, window_end).unwrap_or_else(|e| panic!("{e}"));
            Response::keep_state()
        }
    }
}
