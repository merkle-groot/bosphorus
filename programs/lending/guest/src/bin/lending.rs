//! `lending` guest. A user's op runs on its lending actor `(user, lending)`: it checks the user's
//! authorisation, derives amounts from the claims (`bosphorus_core::claims`), and sends the same
//! deltas to every actor that needs them; the market and position actors take them only from this
//! program, check the claims against their own state and apply them (constraints §6).

use bosphorus_core::{claims, validate_lltv};
use bosphorus_lending::{
    Config, Event, Funding, HealthClaim, Holding, MAX_ASSETS, MAX_IRMS, MAX_LLTVS, Market, MarketAccounts, MarketId,
    MarketOp, MarketParams, MarketState, Message, Position, PositionOp, Shard, Window, collateral_vault_seed, config_id,
    config_seed, loan_vault_seed, market_seed, pool_pay, pool_withdraw, position_id, transfer,
};
use bosphorus_oracle::Message as OracleMessage;
use lee_core::{
    account::{AccountId, Actor},
    program::{PdaSeed, ProgramEvent, ReceiveInput, Response, SyncMessage, TimestampValidityWindow},
};

lee_core::actor_entrypoint!(handle);

fn ok<T>(result: bosphorus_core::Result<T>) -> T {
    result.unwrap_or_else(|e| panic!("{e}"))
}

fn decode(input: &ReceiveInput) -> Shard {
    borsh::from_slice(&input.pre_state).expect("not a lending account")
}

fn state(shard: &Shard) -> Vec<u8> {
    borsh::to_vec(shard).unwrap()
}

fn config(input: &ReceiveInput) -> Config {
    match decode(input) {
        Shard::Config(config) => config,
        _ => panic!("not the config"),
    }
}

fn internal(input: &ReceiveInput) {
    assert!(input.from_own_program(), "only this program sends this");
}

/// An op's response, built up as it goes: the root actor's own state (when it holds the position)
/// and the messages it sends.
struct Op<'a> {
    input: &'a ReceiveInput,
    this: AccountId,
    response: Response,
}

impl<'a> Op<'a> {
    fn new(input: &'a ReceiveInput) -> Self {
        Self { input, this: input.receiver.program_account_id, response: Response::keep_state() }
    }

    fn user(&self) -> AccountId {
        self.input.receiver.account_id
    }

    fn actor(&self, account: AccountId) -> Actor {
        Actor::new(account, self.this)
    }

    fn send(&mut self, message: SyncMessage) {
        self.response.sync_messages.push(message);
    }

    /// Sets `[t, t + w)` and returns its end.
    fn window(&mut self, window: Window) -> u64 {
        let end = ok(window.end());
        let window = TimestampValidityWindow::try_from(window.t..end).expect("w > 0");
        self.response.validity.timestamps = self.response.validity.timestamps.intersect(window).expect("windows overlap");
        end
    }

    fn event(&mut self, event: Event) {
        self.response.events.push(ProgramEvent { selector: event.selector(), data: borsh::to_vec(&event).unwrap() });
    }

    /// The market's accounts, for these params.
    fn market(&self, params: &MarketParams) -> (MarketId, MarketAccounts) {
        let id = params.id();
        (id, MarketAccounts::new(&self.this, &id))
    }

    fn market_op(&mut self, market_id: MarketId, accounts: &MarketAccounts, t: u64, op: MarketOp) {
        let market = self.actor(accounts.market);
        self.send(SyncMessage::new(market, &Message::Market { market_id, t, op }));
    }

    /// Applies `op` to `position`: in this actor's own state when the position is held here,
    /// otherwise by a message to it.
    fn position_op(&mut self, position: AccountId, market_id: MarketId, op: PositionOp) {
        if position == self.user() {
            let pre = self.response.post_state.as_deref().unwrap_or(self.input.pre_state.as_ref()).to_vec();
            let next = apply_position(&pre, market_id, &op);
            self.response.post_state = Some(next.into());
        } else {
            let to = self.actor(position);
            self.send(SyncMessage::new(to, &Message::Position { market_id, op }));
        }
    }

    /// Design §4: an owner-only op needs the user (the owner) authorised; the position is the PDA of
    /// `(owner, salt)`, or the owner's own account.
    fn owned(&self, market_id: &MarketId, holding: Holding) -> AccountId {
        assert!(self.input.is_authorized(), "owner must authorise");
        match holding {
            Holding::Position(salt) => position_id(&self.this, market_id, &self.user(), &salt),
            Holding::Held => self.user(),
        }
    }

    /// The payer authorises its own payment.
    fn payer(&self) {
        assert!(self.input.is_authorized(), "payer must authorise");
    }

    /// An inflow of `amount` into `vault`: a transfer from the user, or in a screened market the
    /// user's lots (`funding`, summing to `amount`) through the pool.
    fn pay_in(&mut self, params: &MarketParams, asset: AccountId, vault: AccountId, amount: u128, funding: Option<Funding>) {
        let payer = self.user();
        match (params.pool, funding) {
            (None, None) => self.send(transfer(asset, payer, vault, amount, None)),
            (Some(pool), Some(funding)) => {
                let total = funding.spends.iter().try_fold(0u128, |sum, s| sum.checked_add(s.amount)).expect("amount overflow");
                assert_eq!(total, amount, "the lots don't sum to the amount paid");
                self.send(pool_withdraw(pool, asset, payer, vault, funding));
            }
            (None, Some(_)) => panic!("not a screened market: pay without funding"),
            (Some(_), None) => panic!("a screened market is paid from pool lots: funding needed"),
        }
    }

    /// An outflow of `amount` from `vault` (`seed`) to `to`: a transfer, or in a screened market into
    /// `to`'s market lot through the pool.
    fn pay_out(&mut self, params: &MarketParams, asset: AccountId, vault: AccountId, seed: PdaSeed, to: AccountId, amount: u128) {
        match params.pool {
            None => self.send(transfer(asset, vault, to, amount, Some(seed))),
            Some(pool) => {
                for message in pool_pay(pool, asset, vault, seed, to, amount) {
                    self.send(message);
                }
            }
        }
    }

    /// The feed checks the claimed price is in it and fresh at the window's end.
    fn price_check(&mut self, params: &MarketParams, health: &HealthClaim, end: u64) {
        let feed = Actor::new(params.oracle_feed, params.oracle_program);
        let check = OracleMessage::Check { claim: health.price, max_age: params.max_price_age, window_end: end };
        self.send(SyncMessage::new(feed, &check));
    }
}

fn apply_position(pre: &[u8], market_id: MarketId, op: &PositionOp) -> Vec<u8> {
    let mut position = if pre.is_empty() {
        Position { market_id, ..Position::default() }
    } else {
        let Shard::Position(position) = borsh::from_slice(pre).expect("not a lending account") else { panic!("not a position") };
        position
    };
    assert_eq!(position.market_id, market_id, "position belongs to another market");
    ok(position.apply(op));
    state(&Shard::Position(position))
}

/// The config, checking the root holds the admin's grant.
fn admin(input: &ReceiveInput) -> Config {
    let this = input.receiver.program_account_id;
    assert_eq!(input.receiver.account_id, config_id(&this), "not the config");
    let config = config(input);
    assert!(input.grants.contains(&Actor::new(config.admin, this)), "admin must sign");
    config
}

fn set_config(config: Config) -> Response {
    Response::set_state(state(&Shard::Config(config)))
}

fn handle(input: &ReceiveInput, message: Message) -> Response {
    let this = input.receiver.program_account_id;
    let at = input.receiver.account_id;
    match message {
        Message::Init { admin, fee_recipient } => {
            assert_eq!(at, this, "init runs on this program's header account");
            assert!(input.is_authorized(), "the header account must sign init");
            let config = Config { admin, fee_recipient, enabled_lltvs: vec![], enabled_irms: vec![], enabled_assets: vec![] };
            let to = Actor::new(config_id(&this), this);
            Response::keep_state().send(SyncMessage::new(to, &Message::InitConfig(config)).with_pda_seeds([config_seed()]))
        }
        Message::InitConfig(config) => {
            assert_eq!(input.from, Some(Actor::new(this, this)), "only the header initialises");
            assert!(input.pre_state.is_empty(), "already initialised");
            set_config(config)
        }
        Message::EnableLltv { lltv } => {
            ok(validate_lltv(lltv));
            let mut config = admin(input);
            assert!(!config.enabled_lltvs.contains(&lltv), "already enabled");
            assert!(config.enabled_lltvs.len() < MAX_LLTVS, "too many LLTVs");
            config.enabled_lltvs.push(lltv);
            set_config(config)
        }
        Message::EnableIrm { irm } => {
            ok(irm.validate());
            let mut config = admin(input);
            assert!(!config.enabled_irms.contains(&irm), "already enabled");
            assert!(config.enabled_irms.len() < MAX_IRMS, "too many IRMs");
            config.enabled_irms.push(irm);
            set_config(config)
        }
        Message::EnableAsset { asset } => {
            let mut config = admin(input);
            assert!(!config.enabled_assets.contains(&asset), "already enabled");
            assert!(config.enabled_assets.len() < MAX_ASSETS, "too many assets");
            config.enabled_assets.push(asset);
            set_config(config)
        }
        Message::SetFeeRecipient { fee_recipient } => {
            let mut config = admin(input);
            config.fee_recipient = fee_recipient;
            set_config(config)
        }
        Message::SetFee { params, fee, window: w } => {
            admin(input);
            let mut op = Op::new(input);
            let (market_id, m) = op.market(&params);
            op.market_op(market_id, &m, w.t, MarketOp::SetFee { fee });
            op.window(w);
            op.response
        }
        Message::CreateMarket { params, window: w } => {
            ok(validate_lltv(params.lltv));
            ok(params.irm.validate());
            assert!(params.max_price_age > 0, "max_price_age must be positive");
            assert_eq!(at, config_id(&this), "not the config");
            let config = config(input);
            assert!(config.enabled_lltvs.contains(&params.lltv), "LLTV not enabled");
            assert!(config.enabled_irms.contains(&params.irm), "IRM not enabled");
            // Each non-native asset is an instance the admin checked: enabled, immutable bytecode
            // (findings F1).
            assert!(params.checked_assets().iter().all(|a| config.enabled_assets.contains(a)), "asset not enabled");
            let mut op = Op::new(input);
            let (market_id, m) = op.market(&params);
            let create = Message::CreateMarketAt { params: params.clone(), t: w.t };
            op.send(SyncMessage::new(op.actor(m.market), &create).with_pda_seeds([market_seed(&market_id)]));
            op.window(w);
            op.event(Event::MarketCreated { market_id, params });
            op.response
        }
        Message::CreateMarketAt { params, t } => {
            assert_eq!(input.from, Some(Actor::new(config_id(&this), this)), "only the config creates markets");
            assert_eq!(at, MarketAccounts::new(&this, &params.id()).market, "market account is not derived from these params");
            assert!(input.pre_state.is_empty(), "market already exists");
            Response::set_state(state(&Shard::Market(Market { params, state: MarketState::new(t) })))
        }
        Message::Market { market_id, t, op } => {
            internal(input);
            let Shard::Market(mut market) = decode(input) else { panic!("not a market") };
            assert_eq!(market.params.id(), market_id, "not this market");
            ok(market.state.apply(&market.params.irm, t, &op));
            Response::set_state(state(&Shard::Market(market)))
        }
        Message::Position { market_id, op } => {
            internal(input);
            Response::set_state(apply_position(&input.pre_state, market_id, &op))
        }
        Message::Supply { params, assets, rs, window: w, funding, position } => {
            let mut op = Op::new(input);
            op.payer();
            let (market_id, m) = op.market(&params);
            let shares = ok(claims::supply_shares(assets, &rs));
            op.market_op(market_id, &m, w.t, MarketOp::Supply { rs, assets, shares });
            op.position_op(position, market_id, PositionOp::Supply { shares });
            op.pay_in(&params, params.loan_asset, m.loan_vault, assets, funding);
            op.window(w);
            op.event(Event::Supply { market_id, position, assets, shares });
            op.response
        }
        Message::Withdraw { params, shares, holding, rs, window: w, to } => {
            let mut op = Op::new(input);
            let (market_id, m) = op.market(&params);
            let position = op.owned(&market_id, holding);
            let assets = ok(claims::withdraw_assets(shares, &rs));
            op.market_op(market_id, &m, w.t, MarketOp::Withdraw { rs, shares, assets });
            op.position_op(position, market_id, PositionOp::Withdraw { shares });
            op.pay_out(&params, params.loan_asset, m.loan_vault, loan_vault_seed(&market_id), to, assets);
            op.window(w);
            op.event(Event::Withdraw { market_id, position, assets, shares });
            op.response
        }
        Message::SupplyCollateral { params, assets, funding, position } => {
            assert!(assets > 0, "zero amount");
            let mut op = Op::new(input);
            op.payer();
            let (market_id, m) = op.market(&params);
            op.position_op(position, market_id, PositionOp::SupplyCollateral { assets });
            op.pay_in(&params, params.collateral_asset, m.collateral_vault, assets, funding);
            op.event(Event::SupplyCollateral { market_id, position, assets });
            op.response
        }
        Message::WithdrawCollateral { params, assets, holding, health, to } => {
            assert!(assets > 0, "zero amount");
            let mut op = Op::new(input);
            let (market_id, m) = op.market(&params);
            let position = op.owned(&market_id, holding);
            let health = health.map(|claim| {
                let end = op.window(claim.window);
                op.price_check(&params, &claim, end);
                op.market_op(market_id, &m, claim.window.t, MarketOp::Check { rb: claim.rb });
                ok(claims::health(&claim.price, &claim.rb, params.lltv))
            });
            op.position_op(position, market_id, PositionOp::WithdrawCollateral { assets, health });
            op.pay_out(&params, params.collateral_asset, m.collateral_vault, collateral_vault_seed(&market_id), to, assets);
            op.event(Event::WithdrawCollateral { market_id, position, assets });
            op.response
        }
        Message::Borrow { params, assets, salt, health: claim, to } => {
            let mut op = Op::new(input);
            let (market_id, m) = op.market(&params);
            let position = op.owned(&market_id, Holding::Position(salt));
            let end = op.window(claim.window);
            let shares = ok(claims::borrow_shares(assets, &claim.rb));
            let health = ok(claims::health(&claim.price, &claim.rb, params.lltv));
            op.price_check(&params, &claim, end);
            op.market_op(market_id, &m, claim.window.t, MarketOp::Borrow { rb: claim.rb, assets, shares });
            op.position_op(position, market_id, PositionOp::Borrow { shares, health });
            op.pay_out(&params, params.loan_asset, m.loan_vault, loan_vault_seed(&market_id), to, assets);
            op.event(Event::Borrow { market_id, position, assets, shares });
            op.response
        }
        Message::Liquidate { params, claimed, amount, price, rb, window: w, funding, position, to } => {
            let mut op = Op::new(input);
            op.payer();
            let (market_id, m) = op.market(&params);
            let liquidation = ok(claims::liquidation(amount, &claimed, &price, &rb, params.lltv));
            let health = ok(claims::liquidation_health(&price, &rb, params.lltv));
            let end = op.window(w);
            let feed = Actor::new(params.oracle_feed, params.oracle_program);
            op.send(SyncMessage::new(feed, &OracleMessage::Check { claim: price, max_age: params.max_price_age, window_end: end }));
            let market_op = MarketOp::Liquidate {
                rb,
                repaid_shares: liquidation.repaid_shares,
                repaid_assets: liquidation.repaid_assets,
                bad_shares: liquidation.bad_shares,
            };
            op.market_op(market_id, &m, w.t, market_op);
            op.position_op(position, market_id, PositionOp::Liquidate { claimed, health, liquidation });
            op.pay_in(&params, params.loan_asset, m.loan_vault, liquidation.repaid_assets, funding);
            if liquidation.seized != 0 {
                op.pay_out(&params, params.collateral_asset, m.collateral_vault, collateral_vault_seed(&market_id), to, liquidation.seized);
            }
            op.event(Event::Liquidate { market_id, position, liquidation });
            op.response
        }
        Message::ClaimFees { params, recipient, shares } => {
            assert!(shares > 0, "zero amount");
            assert_eq!(at, config_id(&this), "not the config");
            assert_eq!(config(input).fee_recipient, recipient, "not the fee recipient");
            let mut op = Op::new(input);
            let (market_id, m) = op.market(&params);
            let position = position_id(&this, &market_id, &recipient, &[0; 32]);
            // t = 0: no accrual (the shares claimed were read before this tx).
            op.market_op(market_id, &m, 0, MarketOp::ClaimFees { shares });
            op.position_op(position, market_id, PositionOp::Supply { shares });
            op.event(Event::FeesClaimed { market_id, position, shares });
            op.response
        }
        Message::Repay { params, shares, rb, window: w, funding, position } => {
            let mut op = Op::new(input);
            op.payer();
            let (market_id, m) = op.market(&params);
            let assets = ok(claims::repay_assets(shares, &rb));
            op.market_op(market_id, &m, w.t, MarketOp::Repay { rb, shares, assets });
            op.position_op(position, market_id, PositionOp::Repay { shares });
            op.pay_in(&params, params.loan_asset, m.loan_vault, assets, funding);
            op.window(w);
            op.event(Event::Repay { market_id, position, assets, shares });
            op.response
        }
    }
}
