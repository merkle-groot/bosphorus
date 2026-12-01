//! The lending test world: TKA (collateral) and TKB (loan) token instances, an oracle feed, a
//! lending instance with LLTV 0.8 and one IRM, and a TKB/TKA market. Shared by the lending and
//! private-mode tests.

use bosphorus_core::{WAD, claims, scale_price};
use bosphorus_lending::{
    Claimed, HealthClaim, Holding, Interval, IrmParams, Liquidation, LiquidationAmount, Market, MarketAccounts, MarketParams,
    Message, Position, Shard, U256, Window, collateral_vault_seed, config_id, config_seed, loan_vault_seed, market_seed,
    position_id, position_seed,
};
use bosphorus_methods::{LENDING_ELF, ORACLE_ELF, TOKEN_ELF};
use lee::{AccountId, Actor};

use super::{Chain, Key, addr, key};

pub const ALICE: u8 = 2; // borrower
pub const BOB: u8 = 3; // lender
pub const MALLORY: u8 = 4;
pub const ADMIN: u8 = 5;
pub const MINTER: u8 = 1;
pub const PUBLISHER: u8 = 6;
pub const LENDING: u8 = 7;
pub const KEEPER: u8 = 8;
pub const W: u64 = 60_000;
pub const ZERO: [u8; 32] = [0; 32];

#[derive(Clone)]
pub struct World {
    pub chain: Chain,
    /// Collateral.
    pub tka: AccountId,
    /// Loan asset.
    pub tkb: AccountId,
    pub oracle: AccountId,
    pub feed: AccountId,
    pub lending: AccountId,
    pub params: MarketParams,
}

pub fn irm() -> IrmParams {
    IrmParams::linear_kink_apr(WAD / 50, WAD / 10, 3 * WAD, 8 * WAD / 10)
}

/// Inits `token` (deployed by `deployer`) with `MINTER` as mint authority, and mints to `holders`.
pub fn init_token(chain: &mut Chain, token: AccountId, deployer: &Key, holders: &[AccountId], amount: u128) {
    let config = Actor::new(chain.pda(token, bosphorus_token::config_seed()), token);
    let init = bosphorus_token::Message::Init { mint_authority: addr(&key(MINTER)), decimals: 6 };
    chain.send(Actor::new(token, token), &[config], &[deployer], init).unwrap();
    for holder in holders {
        let mint = bosphorus_token::Message::Mint { to: *holder, amount };
        chain.send(Actor::new(addr(&key(MINTER)), token), &[config, Actor::new(*holder, token)], &[&key(MINTER)], mint).unwrap();
    }
}

/// TKA (collateral) and TKB (loan) minted to alice, bob, mallory and the keeper, TKA/TKB = 2.5,
/// lending initialised by the admin with LLTV 0.8, one IRM and both tokens, and a market created.
pub fn setup() -> World {
    let mut chain = Chain::new();
    let tka = chain.deploy(TOKEN_ELF, &key(10));
    let tkb = chain.instance(chain.header(tka).program_first_segment, &key(11));
    let holders: Vec<AccountId> = [ALICE, BOB, MALLORY, KEEPER].iter().map(|k| addr(&key(*k))).collect();
    for (token, deployer) in [(tka, key(10)), (tkb, key(11))] {
        init_token(&mut chain, token, &deployer, &holders, 1_000_000_000_000);
    }

    let oracle = chain.deploy(ORACLE_ELF, &key(12));
    let publisher = addr(&key(PUBLISHER));
    let feed = chain.pda(oracle, bosphorus_oracle::feed_seed(&publisher, "TKA/TKB"));
    let create = bosphorus_oracle::Message::CreateFeed { name: "TKA/TKB".into() };
    chain.send(Actor::new(publisher, oracle), &[Actor::new(feed, oracle)], &[&key(PUBLISHER)], create).unwrap();

    let lending = chain.deploy(LENDING_ELF, &key(LENDING));
    let config = Actor::new(chain.pda(lending, config_seed()), lending);
    let init = Message::Init { admin: addr(&key(ADMIN)), fee_recipient: addr(&key(ADMIN)) };
    chain.send(Actor::new(lending, lending), &[config], &[&key(LENDING)], init).unwrap();
    let params = MarketParams {
        loan_asset: tkb,
        collateral_asset: tka,
        oracle_program: oracle,
        oracle_feed: feed,
        irm: irm(),
        lltv: 8 * WAD / 10,
        max_price_age: 3_600_000,
        pool: None,
    };
    let mut world = World { chain, tka, tkb, oracle, feed, lending, params };
    world.admin(Message::EnableLltv { lltv: world.params.lltv }).unwrap();
    world.admin(Message::EnableIrm { irm: world.params.irm }).unwrap();
    world.admin(Message::EnableAsset { asset: tka }).unwrap();
    world.admin(Message::EnableAsset { asset: tkb }).unwrap();
    world.publish("2.5");
    world.create_market().unwrap();
    world
}

impl World {
    pub fn accounts(&self) -> MarketAccounts {
        MarketAccounts::new(&self.lending, &self.params.id())
    }

    pub fn position_of(&self, owner: u8) -> AccountId {
        position_id(&self.lending, &self.params.id(), &addr(&key(owner)), &ZERO)
    }

    /// `account`'s lending actor.
    pub fn l(&self, account: AccountId) -> Actor {
        Actor::new(account, self.lending)
    }

    /// Registers this market's PDAs and the zero-salt positions of every test key, so txs that
    /// create them carry their evidence.
    pub fn register(&mut self) {
        let (l, id) = (self.lending, self.params.id());
        self.chain.pda(l, market_seed(&id));
        self.chain.pda(l, loan_vault_seed(&id));
        self.chain.pda(l, collateral_vault_seed(&id));
        for k in 0..32 {
            self.chain.pda(l, position_seed(&id, &addr(&key(k)), &ZERO));
        }
    }

    pub fn market(&self) -> Market {
        match borsh::from_slice(&self.chain.state_of(self.accounts().market, self.lending)).unwrap() {
            Shard::Market(market) => market,
            other => panic!("{other:?}"),
        }
    }

    pub fn position(&self, owner: u8) -> Position {
        self.position_at(self.position_of(owner))
    }

    pub fn position_at(&self, at: AccountId) -> Position {
        match borsh::from_slice(&self.chain.state_of(at, self.lending)).unwrap() {
            Shard::Position(position) => position,
            other => panic!("{other:?}"),
        }
    }

    pub fn balance(&self, token: AccountId, of: AccountId) -> u128 {
        bosphorus_token::decode_balance(&self.chain.state_of(of, token)).unwrap()
    }

    /// Publishes at `now + 1 ms` (feed timestamps strictly increase).
    pub fn publish(&mut self, price: &str) {
        self.chain.now += 1;
        let price = scale_price(price, 6, 6).unwrap();
        let publish = bosphorus_oracle::Message::Publish { price, timestamp: self.chain.now };
        let publisher = Actor::new(addr(&key(PUBLISHER)), self.oracle);
        self.chain.send(Actor::new(self.feed, self.oracle), &[publisher], &[&key(PUBLISHER)], publish).unwrap();
    }

    pub fn price(&self) -> U256 {
        let feed: bosphorus_oracle::Feed = borsh::from_slice(&self.chain.state_of(self.feed, self.oracle)).unwrap();
        feed.price
    }

    pub fn window(&self) -> Window {
        Window { t: self.chain.now, w: W }
    }

    /// The tightest ratio claims at the current time: `(rs, rb)`.
    pub fn ratios(&self) -> (Interval<u128>, Interval<u128>) {
        claims::ratio_claims(&self.market().state, &self.params.irm, self.chain.now, 0, 0).unwrap()
    }

    pub fn health(&self) -> HealthClaim {
        HealthClaim { price: Interval::exact(self.price()), rb: self.ratios().1, window: self.window() }
    }

    /// Sends a lending message to `root`, reaching `actors`; returns the charged cycles.
    pub fn lend(&mut self, root: Actor, message: Message, actors: Vec<Actor>, signers: &[&Key]) -> anyhow::Result<u64> {
        self.register();
        self.chain.send(root, &actors, signers, message)
    }

    /// An admin op at the config, signed by `ADMIN`.
    pub fn admin(&mut self, message: Message) -> anyhow::Result<u64> {
        self.admin_as(ADMIN, Some(ADMIN), message)
    }

    /// An admin op naming `admin` as the signer actor, signed by `signer` (if anyone).
    pub fn admin_as(&mut self, admin: u8, signer: Option<u8>, message: Message) -> anyhow::Result<u64> {
        let config = self.l(config_id(&self.lending));
        let mut actors = vec![self.l(addr(&key(admin)))];
        if matches!(message, Message::SetFee { .. }) {
            actors.push(self.l(self.accounts().market));
        }
        let signer = signer.map(key);
        self.lend(config, message, actors, &signer.iter().collect::<Vec<_>>())
    }

    pub fn create_market(&mut self) -> anyhow::Result<u64> {
        let message = Message::CreateMarket { params: self.params.clone(), window: self.window() };
        let market = self.l(self.accounts().market);
        self.lend(self.l(config_id(&self.lending)), message, vec![market], &[])
    }

    pub fn supply(&mut self, payer: u8, position: AccountId, assets: u128) -> anyhow::Result<u64> {
        let (m, tkb, payer_id) = (self.accounts(), self.tkb, addr(&key(payer)));
        let actors = vec![self.l(m.market), self.l(position), Actor::new(payer_id, tkb), Actor::new(m.loan_vault, tkb)];
        let message = Message::Supply { params: self.params.clone(), assets, rs: self.ratios().0, window: self.window(), funding: None, position };
        self.lend(self.l(payer_id), message, actors, &[&key(payer)])
    }

    pub fn supply_collateral(&mut self, payer: u8, position: AccountId, assets: u128) -> anyhow::Result<u64> {
        let (m, tka, payer_id) = (self.accounts(), self.tka, addr(&key(payer)));
        let actors = vec![self.l(position), Actor::new(payer_id, tka), Actor::new(m.collateral_vault, tka)];
        let message = Message::SupplyCollateral { params: self.params.clone(), assets, funding: None, position };
        self.lend(self.l(payer_id), message, actors, &[&key(payer)])
    }

    /// The holding of `owner`'s that `position` names: its own account, or its zero-salt PDA.
    fn holding(&self, owner: u8, position: AccountId) -> Holding {
        if position == addr(&key(owner)) { Holding::Held } else { Holding::Position(ZERO) }
    }

    /// `owner` is whose actor the tx runs at, `signer` who actually signs (if anyone); `position`
    /// is declared, and the owner's own zero-salt position too.
    pub fn withdraw_as(&mut self, owner: u8, signer: Option<u8>, position: AccountId, shares: u128, rs: Interval<u128>) -> anyhow::Result<u64> {
        let (m, tkb, owner_id) = (self.accounts(), self.tkb, addr(&key(owner)));
        let actors = vec![
            self.l(m.market),
            self.l(position),
            self.l(self.position_of(owner)),
            Actor::new(m.loan_vault, tkb),
            Actor::new(owner_id, tkb),
        ];
        let holding = self.holding(owner, position);
        let message = Message::Withdraw { params: self.params.clone(), shares, holding, rs, window: self.window(), to: owner_id };
        let signer = signer.map(key);
        self.lend(self.l(owner_id), message, actors, &signer.iter().collect::<Vec<_>>())
    }

    pub fn withdraw(&mut self, owner: u8, shares: u128) -> anyhow::Result<u64> {
        let rs = self.ratios().0;
        self.withdraw_as(owner, Some(owner), self.position_of(owner), shares, rs)
    }

    pub fn borrow_as(&mut self, owner: u8, signer: Option<u8>, position: AccountId, assets: u128, health: HealthClaim) -> anyhow::Result<u64> {
        let (m, tkb, owner_id) = (self.accounts(), self.tkb, addr(&key(owner)));
        let actors = vec![
            self.l(m.market),
            self.l(position),
            self.l(self.position_of(owner)),
            Actor::new(self.feed, self.oracle),
            Actor::new(m.loan_vault, tkb),
            Actor::new(owner_id, tkb),
        ];
        let message = Message::Borrow { params: self.params.clone(), assets, salt: ZERO, health, to: owner_id };
        let signer = signer.map(key);
        self.lend(self.l(owner_id), message, actors, &signer.iter().collect::<Vec<_>>())
    }

    pub fn borrow(&mut self, owner: u8, assets: u128) -> anyhow::Result<u64> {
        let health = self.health();
        self.borrow_as(owner, Some(owner), self.position_of(owner), assets, health)
    }

    pub fn withdraw_collateral_as(&mut self, owner: u8, signer: Option<u8>, position: AccountId, assets: u128, health: Option<HealthClaim>) -> anyhow::Result<u64> {
        let (m, tka, owner_id) = (self.accounts(), self.tka, addr(&key(owner)));
        let mut actors = vec![self.l(position), self.l(self.position_of(owner)), Actor::new(m.collateral_vault, tka), Actor::new(owner_id, tka)];
        if health.is_some() {
            actors.extend([self.l(m.market), Actor::new(self.feed, self.oracle)]);
        }
        let holding = self.holding(owner, position);
        let message = Message::WithdrawCollateral { params: self.params.clone(), assets, holding, health, to: owner_id };
        let signer = signer.map(key);
        self.lend(self.l(owner_id), message, actors, &signer.iter().collect::<Vec<_>>())
    }

    pub fn withdraw_collateral(&mut self, owner: u8, assets: u128) -> anyhow::Result<u64> {
        let health = self.health();
        self.withdraw_collateral_as(owner, Some(owner), self.position_of(owner), assets, Some(health))
    }

    /// What a keeper submits: exact position claim, price `[0, feed]`, tight ratios.
    pub fn liquidation_claims(&self, owner: u8) -> (Claimed, Interval<U256>, Interval<u128>) {
        let p = self.position(owner);
        let claimed = Claimed { collateral: p.collateral, borrow_shares: p.borrow_shares };
        (claimed, Interval { lo: U256::ZERO, hi: self.price() }, self.ratios().1)
    }

    pub fn liquidate_with(
        &mut self,
        owner: u8,
        claimed: Claimed,
        amount: LiquidationAmount,
        price: Interval<U256>,
        rb: Interval<u128>,
    ) -> anyhow::Result<u64> {
        let (m, keeper) = (self.accounts(), addr(&key(KEEPER)));
        let position = self.position_of(owner);
        let actors = vec![
            self.l(m.market),
            self.l(position),
            Actor::new(self.feed, self.oracle),
            Actor::new(keeper, self.tkb),
            Actor::new(m.loan_vault, self.tkb),
            Actor::new(m.collateral_vault, self.tka),
            Actor::new(keeper, self.tka),
        ];
        let message = Message::Liquidate {
            params: self.params.clone(),
            claimed,
            amount,
            price,
            rb,
            window: self.window(),
            funding: None,
            position,
            to: keeper,
        };
        self.lend(self.l(keeper), message, actors, &[&key(KEEPER)])
    }

    /// A full liquidation as the keeper would size it; returns what core derived.
    pub fn liquidate(&mut self, owner: u8) -> anyhow::Result<(u64, Liquidation)> {
        let (claimed, price, rb) = self.liquidation_claims(owner);
        let amount = claims::full_liquidation(&claimed, &price, &rb, self.params.lltv)?;
        let derived = claims::liquidation(amount, &claimed, &price, &rb, self.params.lltv)?;
        Ok((self.liquidate_with(owner, claimed, amount, price, rb)?, derived))
    }

    pub fn claim_fees(&mut self, recipient: AccountId, shares: u128) -> anyhow::Result<u64> {
        let l = self.lending;
        let id = self.params.id();
        let position = self.chain.pda(l, position_seed(&id, &recipient, &ZERO));
        let actors = vec![self.l(self.accounts().market), self.l(position)];
        let message = Message::ClaimFees { params: self.params.clone(), recipient, shares };
        self.lend(self.l(config_id(&l)), message, actors, &[])
    }

    pub fn repay(&mut self, payer: u8, position: AccountId, shares: u128) -> anyhow::Result<u64> {
        let (m, tkb, payer_id) = (self.accounts(), self.tkb, addr(&key(payer)));
        let actors = vec![self.l(m.market), self.l(position), Actor::new(payer_id, tkb), Actor::new(m.loan_vault, tkb)];
        let message = Message::Repay { params: self.params.clone(), shares, rb: self.ratios().1, window: self.window(), funding: None, position };
        self.lend(self.l(payer_id), message, actors, &[&key(payer)])
    }
}

/// Bob lends 1,000,000 TKB; alice posts 1,000,000 TKA (worth 2.5M TKB, 2M borrowable).
pub fn funded() -> World {
    let mut w = setup();
    w.supply(BOB, w.position_of(BOB), 1_000_000).unwrap();
    w.supply_collateral(ALICE, w.position_of(ALICE), 1_000_000).unwrap();
    w
}

/// Alice at her LLTV limit: bob lends 3,000,000, alice borrows 2,000,000 against 1,000,000 TKA at 2.5.
pub fn at_the_limit() -> World {
    let mut w = funded();
    w.supply(BOB, w.position_of(BOB), 2_000_000).unwrap();
    w.borrow(ALICE, 2_000_000).unwrap();
    w
}
