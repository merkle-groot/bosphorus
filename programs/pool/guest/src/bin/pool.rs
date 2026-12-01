//! `pool` guest (E10). A holder's own actor runs its withdrawals: it verifies each spent label's
//! Merkle path against the claimed root, burns the lots in its own state, and has the config check
//! the root. Messages between this program's actors carry checked values; each receiver checks
//! them against its own state (constraints §6).

use bosphorus_pool::{
    Config, DepositRecord, Lot, Lots, MAX_MARKETS, Message, Shard, approved_id, approved_seed, config_id,
    config_seed, decode_lots, deposit_label, encode_lots, escrow_id, escrow_seed, market_label, record_id, record_seed,
    sha256, transfer,
};
use bosphorus_provenance::{MAX_APPROVE, MAX_REMOVE, MAX_SPENDS, push_root, verify};
use lee_core::{
    account::{AccountId, Actor},
    program::{ReceiveInput, Response, SyncMessage},
};

lee_core::actor_entrypoint!(handle);

fn ok<T>(result: bosphorus_provenance::Result<T>) -> T {
    result.unwrap_or_else(|e| panic!("{e}"))
}

fn decode(input: &ReceiveInput) -> Shard {
    borsh::from_slice(&input.pre_state).expect("not a pool account")
}

fn state(shard: Shard) -> Response {
    Response::set_state(borsh::to_vec(&shard).unwrap())
}

fn config(input: &ReceiveInput) -> Config {
    match decode(input) {
        Shard::Config(config) => config,
        _ => panic!("not the config"),
    }
}

fn lots(input: &ReceiveInput) -> Lots {
    decode_lots(&input.pre_state).unwrap_or_else(|e| panic!("{e}"))
}

fn internal(input: &ReceiveInput) {
    assert!(input.from_own_program(), "only this program sends this");
}

/// The config, checking the root holds the ASP's grant.
fn asp_config(input: &ReceiveInput, this: AccountId) -> Config {
    assert_eq!(input.receiver.account_id, config_id(&this), "not the config");
    let config = config(input);
    assert!(input.grants.contains(&Actor::new(config.asp, this)), "ASP must sign");
    config
}

fn handle(input: &ReceiveInput, message: Message) -> Response {
    let this = input.receiver.program_account_id;
    let at = input.receiver.account_id;
    let actor = |account| Actor::new(account, this);
    match message {
        Message::Init { asp } => {
            assert_eq!(at, this, "init runs on this program's header account");
            assert!(input.is_authorized(), "the header account must sign init");
            let config = Config { asp, roots: vec![], markets: vec![] };
            Response::keep_state()
                .send(SyncMessage::new(actor(config_id(&this)), &Message::InitConfig(config)).with_pda_seeds([config_seed()]))
                .send(SyncMessage::new(actor(approved_id(&this)), &Message::InitApproved).with_pda_seeds([approved_seed()]))
        }
        Message::InitConfig(config) => {
            assert_eq!(input.from, Some(actor(this)), "only the header initialises");
            assert!(input.pre_state.is_empty(), "already initialised");
            state(Shard::Config(config))
        }
        Message::InitApproved => {
            assert_eq!(input.from, Some(actor(this)), "only the header initialises");
            assert!(input.pre_state.is_empty(), "already initialised");
            state(Shard::Approved(Default::default()))
        }
        Message::Approve { labels, root } => {
            assert!(!labels.is_empty() && labels.len() <= MAX_APPROVE, "approve 1 to {MAX_APPROVE} labels");
            let mut config = asp_config(input, this);
            push_root(&mut config.roots, root, false);
            state(Shard::Config(config)).send_sync(actor(approved_id(&this)), &Message::ApproveLabels { labels, root })
        }
        Message::Remove { removals, root } => {
            assert!(!removals.is_empty() && removals.len() <= MAX_REMOVE, "remove 1 to {MAX_REMOVE} labels");
            let mut config = asp_config(input, this);
            push_root(&mut config.roots, root, true);
            state(Shard::Config(config)).send_sync(actor(approved_id(&this)), &Message::RemoveLabels { removals, root })
        }
        Message::ApproveLabels { labels, root } => {
            internal(input);
            let Shard::Approved(mut approved) = decode(input) else { panic!("not the approved list") };
            ok(approved.approve(sha256, &labels));
            assert_eq!(approved.root, root, "root doesn't match the approved list");
            state(Shard::Approved(approved))
        }
        Message::RemoveLabels { removals, root } => {
            internal(input);
            let Shard::Approved(mut approved) = decode(input) else { panic!("not the approved list") };
            for removal in &removals {
                ok(approved.remove(sha256, removal));
            }
            assert_eq!(approved.root, root, "root doesn't match the approved list");
            state(Shard::Approved(approved))
        }
        Message::Deposit { asset, amount, nonce, holder } => {
            assert!(input.is_authorized(), "depositor must sign");
            assert!(amount > 0, "zero amount");
            let label = deposit_label(&this, &asset, &at, &nonce);
            let record = DepositRecord { label, asset, depositor: at, amount, exited: false };
            Response::keep_state()
                .send(SyncMessage::new(actor(record_id(&this, &label)), &Message::Record(record)).with_pda_seeds([record_seed(&label)]))
                .send_sync(actor(holder), &Message::Credit(Lot { asset: *asset.value(), label, amount }))
                .send(transfer(asset, at, escrow_id(&this, &asset), amount, None))
        }
        Message::Record(record) => {
            internal(input);
            assert_eq!(at, record_id(&this, &record.label), "record is not derived from this deposit");
            assert!(input.pre_state.is_empty(), "deposit already recorded (reused nonce)");
            state(Shard::Record(record))
        }
        Message::Credit(lot) => {
            internal(input);
            let mut lots = lots(input);
            ok(lots.credit(lot));
            Response::set_state(encode_lots(lots))
        }
        Message::Withdraw { asset, spends, root, to } => {
            assert!(input.is_authorized(), "holder must sign");
            assert!(!spends.is_empty() && spends.len() <= MAX_SPENDS, "spend 1 to {MAX_SPENDS} lots");
            let mut lots = lots(input);
            let mut total: u128 = 0;
            let mut proved = false;
            for spend in &spends {
                assert!(spend.amount > 0, "zero amount");
                match &spend.path {
                    Some(path) => {
                        ok(verify(sha256, &spend.label, path, &root));
                        proved = true;
                    }
                    None => assert_eq!(spend.label, market_label(&asset), "only the market lot spends without a path"),
                }
                ok(lots.debit(asset.value(), &spend.label, spend.amount));
                total = total.checked_add(spend.amount).expect("amount overflow");
            }
            let mut response = Response::set_state(encode_lots(lots));
            if proved {
                response = response.send_sync(actor(config_id(&this)), &Message::CheckRoot { root });
            }
            response.send(transfer(asset, escrow_id(&this, &asset), to, total, Some(escrow_seed(&asset))))
        }
        Message::CheckRoot { root } => {
            internal(input);
            assert!(config(input).roots.contains(&root), "root not accepted (stale, or a label was removed)");
            Response::keep_state()
        }
        Message::Ragequit { asset, label, amount, depositor } => {
            assert!(input.is_authorized(), "holder must sign");
            assert!(input.grants.contains(&actor(depositor)), "depositor must sign");
            assert!(amount > 0, "zero amount");
            assert_ne!(label, market_label(&asset), "a market lot has no depositor");
            let mut lots = lots(input);
            ok(lots.take(asset.value(), &label, amount));
            Response::set_state(encode_lots(lots))
                .send_sync(actor(record_id(&this, &label)), &Message::Exit { depositor, asset })
                .send(transfer(asset, escrow_id(&this, &asset), depositor, amount, Some(escrow_seed(&asset))))
        }
        Message::Exit { depositor, asset } => {
            internal(input);
            let Shard::Record(mut record) = decode(input) else { panic!("not a deposit record") };
            assert_eq!(record.depositor, depositor, "not the depositor");
            assert_eq!(record.asset, asset, "deposit was of another asset");
            assert!(!record.exited, "already taken back");
            record.exited = true;
            state(Shard::Record(record))
        }
        Message::SetMarket { lending, registered } => {
            let mut config = asp_config(input, this);
            let known = config.markets.contains(&lending);
            if registered {
                assert!(!known, "already registered");
                assert!(config.markets.len() < MAX_MARKETS, "too many markets");
                config.markets.push(lending);
            } else {
                assert!(known, "not registered");
                config.markets.retain(|m| *m != lending);
            }
            state(Shard::Config(config))
        }
        Message::Pay { asset, amount, holder } => {
            let caller = input.from.expect("only a lending instance pays");
            assert_eq!(at, config_id(&this), "not the config");
            assert!(config(input).markets.contains(&caller.program_account_id), "caller isn't a registered lending instance");
            assert!(amount > 0, "zero amount");
            Response::keep_state().send_sync(actor(holder), &Message::Merge(Lot { asset: *asset.value(), label: market_label(&asset), amount }))
        }
        Message::Merge(lot) => {
            internal(input);
            let mut lots = lots(input);
            ok(lots.merge(lot));
            Response::set_state(encode_lots(lots))
        }
    }
}
