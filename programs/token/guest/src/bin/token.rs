use bosphorus_token::{Config, Message, config_id, config_seed, decode_balance, encode_balance};
use lee_core::{
    account::Actor,
    program::{ReceiveInput, Response, StateReply, SyncMessage},
};

lee_core::actor_entrypoint!(handle);

fn balance(input: &ReceiveInput) -> u128 {
    decode_balance(&input.pre_state).expect("non-canonical balance")
}

fn handle(input: &ReceiveInput, message: Message) -> Response {
    let this = input.receiver.program_account_id;
    let at = input.receiver.account_id;
    match message {
        // Same rules as the native token.
        Message::Transfer { to, amount } => {
            assert!(input.is_authorized(), "sender is not authorised");
            assert_ne!(at, to, "transfer to self");
            let post = balance(input).checked_sub(amount).expect("insufficient balance");
            Response::set_state(encode_balance(post)).send_async(Actor::new(to, this), &Message::Credit(amount))
        }
        Message::Credit(amount) => {
            assert!(input.from_own_program(), "a credit comes from this token only");
            Response::set_state(encode_balance(balance(input).checked_add(amount).expect("balance overflow")))
        }
        Message::ReadState => {
            let reader = input.from.expect("a read replies to its sender");
            Response::keep_state().send(SyncMessage::new(reader, &StateReply::from(input)).with_lent_grant(input))
        }
        Message::Init { mint_authority, decimals } => {
            assert_eq!(at, this, "init runs on this token's header account");
            assert!(input.is_authorized(), "the header account must sign init");
            let config = Config { mint_authority, decimals, total_supply: 0 };
            let to = Actor::new(config_id(&this), this);
            Response::keep_state().send(SyncMessage::new(to, &Message::InitConfig(config)).with_pda_seeds([config_seed()]))
        }
        Message::Mint { to, amount } => {
            assert!(input.is_authorized(), "mint authority must sign");
            let config = Actor::new(config_id(&this), this);
            Response::keep_state().send_sync(config, &Message::MintBy { authority: at, to, amount })
        }
        Message::InitConfig(config) => {
            assert_eq!(input.from, Some(Actor::new(this, this)), "only the header initialises");
            assert!(input.pre_state.is_empty(), "token already initialised");
            Response::set_state(borsh::to_vec(&config).unwrap())
        }
        Message::MintBy { authority, to, amount } => {
            assert!(input.from_own_program(), "a mint comes from this token only");
            assert_eq!(at, config_id(&this), "not the config");
            let mut config: Config = borsh::from_slice(&input.pre_state).expect("token not initialised");
            assert_eq!(authority, config.mint_authority, "not the mint authority");
            config.total_supply = config.total_supply.checked_add(amount).expect("supply overflow");
            Response::set_state(borsh::to_vec(&config).unwrap()).send_async(Actor::new(to, this), &Message::Credit(amount))
        }
    }
}
