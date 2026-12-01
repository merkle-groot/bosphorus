//! `faucet` guest. A claim runs on the claimer's own record: it checks and moves the cooldown there,
//! has the config check the claimed drop, and sends the payout.

use bosphorus_faucet::{CLAIM_WINDOW_MS, Config, MAX_DROPS, Message, Record, config_id, config_seed, payout};
use lee_core::{
    account::Actor,
    program::{ReceiveInput, Response, SyncMessage, TimestampValidityWindow},
};

lee_core::actor_entrypoint!(handle);

fn handle(input: &ReceiveInput, message: Message) -> Response {
    let this = input.receiver.program_account_id;
    let config = Actor::new(config_id(&this), this);
    match message {
        Message::Init { drops, cooldown_ms } => {
            assert_eq!(input.receiver.account_id, this, "init runs on this program's header account");
            assert!(input.is_authorized(), "the header account must sign init");
            assert!(!drops.is_empty() && drops.len() <= MAX_DROPS, "1 to {MAX_DROPS} drops");
            for (i, drop) in drops.iter().enumerate() {
                assert!(drop.amount > 0, "zero drop");
                assert!(drops[..i].iter().all(|d| d.asset != drop.asset), "an asset listed twice");
            }
            let init = Message::InitConfig(Config { drops, cooldown_ms });
            Response::keep_state().send(SyncMessage::new(config, &init).with_pda_seeds([config_seed()]))
        }
        Message::InitConfig(data) => {
            assert_eq!(input.from, Some(Actor::new(this, this)), "only the header initialises");
            assert!(input.pre_state.is_empty(), "faucet already initialised");
            Response::set_state(borsh::to_vec(&data).unwrap())
        }
        Message::Claim { asset, amount, cooldown_ms, t, to } => {
            assert!(input.is_authorized(), "claimer must sign");
            assert!(amount > 0, "zero amount");
            let mut record: Record =
                if input.pre_state.is_empty() { Record::default() } else { borsh::from_slice(&input.pre_state).expect("not a faucet record") };
            assert!(t >= record.next_claim(&asset, cooldown_ms), "claimed too soon");
            match record.last.iter_mut().find(|(a, _)| *a == asset) {
                Some(entry) => entry.1 = t,
                None => record.last.push((asset, t)),
            }
            let end = t.checked_add(CLAIM_WINDOW_MS).expect("t overflow");
            Response::set_state(borsh::to_vec(&record).unwrap())
                .timestamp_window(TimestampValidityWindow::try_from(t..end).expect("window > 0"))
                .send_sync(config, &Message::CheckDrop { asset, amount, cooldown_ms })
                .send(payout(&this, asset, to, amount))
        }
        Message::CheckDrop { asset, amount, cooldown_ms } => {
            assert!(input.from_own_program(), "only a claim checks a drop");
            let data: Config = borsh::from_slice(&input.pre_state).expect("faucet not initialised");
            assert_eq!(data.drop_of(&asset), Some(amount), "not this asset's drop");
            assert_eq!(data.cooldown_ms, cooldown_ms, "not the cooldown");
            Response::keep_state()
        }
    }
}
