use std::collections::HashMap;

use anyhow::{Result, ensure};
use nautilus_common::{
    actor::{DataActor, DataActorNative},
    cache::Cache,
    timer::TimeEvent,
};
use nautilus_core::DurationNanos;
use nautilus_model::{
    accounts::{Account, AccountAny},
    data::{FundingRateUpdate, QuoteTick},
    enums::{BookType, OrderSide},
    identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId},
    instruments::Instrument,
    orders::Order,
    types::{Currency, Price, Quantity},
};
use nautilus_trading::{
    nautilus_strategy,
    strategy::{Strategy, StrategyConfig, StrategyCore},
};
use rust_decimal::Decimal;

use crate::{
    config::{Config, PairConfig},
    opportunity::{self, Market, Plan, SECOND},
};

const CHASE_TIMER: &str = "funding-chase";
const HOLDING_TIMER: &str = "funding-holding";
const SCAN_INTERVAL_NS: u64 = 500_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Entering,
    FinishingEntry,
    Holding,
    Closing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CycleTimer {
    Chase,
    Holding,
}

impl CycleTimer {
    fn for_phase(phase: Phase) -> Self {
        match phase {
            Phase::Entering | Phase::FinishingEntry | Phase::Closing => Self::Chase,
            Phase::Holding => Self::Holding,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Chase => CHASE_TIMER,
            Self::Holding => HOLDING_TIMER,
        }
    }

    fn interval_ms(self) -> u64 {
        match self {
            Self::Chase => 500,
            Self::Holding => 1_000,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Cycle {
    pair: usize,
    plan: Plan,
    realized_at_start: Decimal,
    phase: Phase,
}

#[derive(Clone, Copy, Debug)]
struct WorkingOrder {
    id: ClientOrderId,
    price: Option<Price>,
    total: Quantity,
    filled: Quantity,
    pending: bool,
    reduce_only: bool,
}

#[derive(Debug)]
pub struct FundingStrategy {
    core: StrategyCore,
    config: Config,
    accounts: [AccountId; 2],
    cycle: Option<Cycle>,
    scan_after: Vec<u64>,
    next_scan_at: Vec<u64>,
    pair_by_instrument: HashMap<InstrumentId, usize>,
}

nautilus_strategy!(FundingStrategy);

impl FundingStrategy {
    pub fn new(config: Config, accounts: [AccountId; 2]) -> Result<Self> {
        let pair_by_instrument = config
            .pairs
            .iter()
            .copied()
            .enumerate()
            .flat_map(|(index, pair)| Self::ids(pair).map(|id| (id, index)))
            .collect();
        Ok(Self {
            core: StrategyCore::new_checked(StrategyConfig {
                strategy_id: Some(StrategyId::from("FUNDING-001")),
                ..Default::default()
            })?,
            scan_after: vec![0; config.pairs.len()],
            next_scan_at: vec![0; config.pairs.len()],
            pair_by_instrument,
            config,
            accounts,
            cycle: None,
        })
    }

    fn ids(pair: PairConfig) -> [InstrumentId; 2] {
        [pair.binance, pair.bybit]
    }

    fn free_balance(cache: &Cache, account: &AccountId) -> Option<Decimal> {
        let usdt = Currency::USDT();
        let account = cache.account_ref(account)?;
        let free = account.balance_free(Some(usdt))?.as_decimal();
        // The Bybit UTA adapter publishes wallet locks and futures initial margin separately.
        if account.id().get_issuer().as_str() == "BYBIT"
            && let AccountAny::Margin(margin) = &*account
        {
            if margin.margins_in(Currency::USD()).next().is_some() {
                return None;
            }
            let reserved: Decimal = margin
                .margins_in(usdt)
                .map(|balance| balance.initial.as_decimal())
                .sum();
            return Some((free - reserved).max(Decimal::ZERO));
        }
        Some(free)
    }

    fn market<'a>(
        &self,
        cache: &'a Cache,
        id: &InstrumentId,
        now: u64,
        fallback_interval_minutes: Option<u16>,
    ) -> Option<Market<'a>> {
        let quote = cache.quote(id)?;
        let mark = cache.mark_price(id)?;
        let funding = *cache.funding_rate(id)?;
        let book = cache.order_book(id)?;
        let max_age = self.config.quotes_max_age_ms * 1_000_000;
        if now.saturating_sub(quote.ts_init.as_u64()) > max_age
            || now.saturating_sub(book.ts_last.as_u64()) > max_age
            || now.saturating_sub(mark.ts_init.as_u64()) > self.config.funding_max_age_secs * SECOND
            || now.saturating_sub(funding.ts_init.as_u64())
                > self.config.funding_max_age_secs * SECOND
            || quote.bid_price >= quote.ask_price
            || quote.bid_price.as_decimal() <= Decimal::ZERO
            || mark.value.as_decimal() <= Decimal::ZERO
        {
            return None;
        }
        Some(Market {
            instrument: cache.instrument(id)?,
            book,
            mark: mark.value,
            bid: quote.bid_price,
            ask: quote.ask_price,
            funding,
            fallback_interval_minutes,
        })
    }

    fn markets<'a>(&self, cache: &'a Cache, pair: PairConfig, now: u64) -> Option<[Market<'a>; 2]> {
        Some([
            self.market(
                cache,
                &pair.binance,
                now,
                pair.binance_funding_interval_minutes,
            )?,
            self.market(cache, &pair.bybit, now, pair.bybit_funding_interval_minutes)?,
        ])
    }

    fn realized(&self, ids: &[InstrumentId; 2]) -> Decimal {
        let portfolio = self.portfolio();
        ids.iter()
            .zip(&self.accounts)
            .filter_map(|(id, account)| portfolio.realized_pnl_for_account(id, Some(account)))
            .filter(|pnl| pnl.currency == Currency::USDT())
            .map(|pnl| pnl.as_decimal())
            .sum()
    }

    fn margin_limit_reached(&self, ids: &[InstrumentId; 2]) -> bool {
        let cache = self.cache_ref();
        let portfolio = self.portfolio();
        let usdt = Currency::USDT();
        ids.iter().enumerate().any(|(i, id)| {
            if portfolio.net_position(id).is_zero() {
                return false;
            }
            let Some(account) = cache.account_ref(&self.accounts[i]) else {
                return false;
            };
            let AccountAny::Margin(margin) = &*account else {
                return false;
            };
            let maintenance: Decimal = margin
                .margins_in(usdt)
                .map(|balance| balance.maintenance.as_decimal())
                .sum();
            if maintenance <= Decimal::ZERO {
                return false;
            }
            portfolio
                .equity(&id.venue, Some(&self.accounts[i]))
                .get(&usdt)
                .is_some_and(|equity| {
                    maintenance * Decimal::from(100)
                        >= equity.as_decimal() * self.config.max_maintenance_margin_pct
                })
        })
    }

    fn find_plan(&self, now: u64, trigger_pair: usize) -> Option<Cycle> {
        let cache = self.cache_ref();
        let balances = [
            Self::free_balance(&cache, &self.accounts[0])?,
            Self::free_balance(&cache, &self.accounts[1])?,
        ];
        let portfolio = self.portfolio();
        let evaluate = |index: usize| {
            let pair = self.config.pairs[index];
            let ids = Self::ids(pair);
            if now < self.scan_after[index]
                || ids.iter().enumerate().any(|(i, id)| {
                    portfolio.net_position(id) != Decimal::ZERO
                        || !cache
                            .orders_open_refs(None, Some(id), None, Some(&self.accounts[i]), None)
                            .is_empty()
                        || !cache
                            .orders_inflight_refs(None, Some(id), None, None, None)
                            .is_empty()
                })
            {
                return None;
            }
            let markets = self.markets(&cache, pair, now)?;
            let plan = opportunity::best_plan(&markets, balances, &self.config, now)?;
            Some((index, ids, plan))
        };

        // Most market updates only need to check the affected pair. Once one qualifies,
        // compare all ready candidates to preserve the best-edge selection.
        let trigger = evaluate(trigger_pair)?;
        let (pair, ids, plan) = (0..self.config.pairs.len())
            .filter(|&index| index != trigger_pair)
            .filter_map(evaluate)
            .chain(std::iter::once(trigger))
            .max_by_key(|(index, _, plan)| (plan.edge, *index))?;
        drop(cache);
        Some(Cycle {
            pair,
            plan,
            realized_at_start: self.realized(&ids),
            phase: Phase::Entering,
        })
    }

    fn sync_timer(&self, active: Option<CycleTimer>) -> Result<()> {
        let clock = self.clock();
        if let Some(timer) = active
            && clock.next_time_ns(timer.name()).is_none()
        {
            // Keep the previous timer until the new one has registered.
            clock.set_timer_ns(
                timer.name(),
                DurationNanos::from_millis(timer.interval_ms()),
                None,
                None,
                None,
                None,
                None,
            )?;
        }
        for timer in [CycleTimer::Chase, CycleTimer::Holding] {
            if Some(timer) != active && clock.next_time_ns(timer.name()).is_some() {
                clock.cancel_timer(timer.name());
            }
        }
        Ok(())
    }

    fn scan_on_market_update(&mut self, instrument_id: InstrumentId) -> Result<()> {
        if self.cycle.is_some() {
            return Ok(());
        }
        let Some(&pair) = self.pair_by_instrument.get(&instrument_id) else {
            return Ok(());
        };
        let now = self.clock().timestamp_ns().as_u64();
        if now < self.next_scan_at[pair].max(self.scan_after[pair]) {
            return Ok(());
        }
        self.next_scan_at[pair] = now.saturating_add(SCAN_INTERVAL_NS);

        let Some(cycle) = self.find_plan(now, pair) else {
            return Ok(());
        };
        self.sync_timer(Some(CycleTimer::Chase))?;
        self.cycle = Some(cycle);
        log::info!(
            "{:?}: long venue index {}, target {}, epsilon {}, estimated edge {} USDT",
            self.config.pairs[cycle.pair],
            cycle.plan.long,
            cycle.plan.target,
            cycle.plan.epsilon,
            cycle.plan.edge,
        );
        self.advance_and_sync(cycle, now)
    }

    fn advance_and_sync(&mut self, cycle: Cycle, now: u64) -> Result<()> {
        let result = self.advance(cycle, now);
        let next = self.cycle.map(|cycle| CycleTimer::for_phase(cycle.phase));
        let timer_result = if next == Some(CycleTimer::for_phase(cycle.phase)) {
            Ok(())
        } else {
            self.sync_timer(next)
        };
        result.and(timer_result)
    }

    fn working_order(&self, id: &InstrumentId) -> Result<Option<WorkingOrder>> {
        let strategy_id = self.strategy_id().expect("registered strategy");
        let cache = self.cache_ref();
        // An order may have no account ID before the venue acknowledges it.
        let orders = cache.orders_refs(None, Some(id), Some(&strategy_id), None, None);
        let mut active = orders.iter().filter(|order| !order.is_closed());
        let Some(order) = active.next() else {
            return Ok(None);
        };
        ensure!(
            active.next().is_none(),
            "Multiple working strategy orders for {id}"
        );
        Ok(Some(WorkingOrder {
            id: order.client_order_id(),
            price: order.price(),
            total: order.quantity(),
            filled: order.filled_qty(),
            pending: order.is_inflight() || !order.is_open(),
            reduce_only: order.is_reduce_only(),
        }))
    }

    fn clear_orders(&mut self, ids: &[InstrumentId; 2], only_entry: bool) -> Result<bool> {
        let mut clear = true;
        for id in ids {
            if let Some(order) = self.working_order(id)?
                && (!only_entry || !order.reduce_only)
            {
                clear = false;
                if !order.pending {
                    self.cancel_order(order.id, None, None)?;
                }
            }
        }
        Ok(clear)
    }

    fn manage_order(
        &mut self,
        i: usize,
        id: InstrumentId,
        side: OrderSide,
        budget: Decimal,
        closing: bool,
        now: u64,
    ) -> Result<()> {
        let order = self.working_order(&id)?;
        if order.is_some_and(|order| order.pending) {
            return Ok(());
        }
        if budget <= Decimal::ZERO {
            if let Some(order) = order {
                self.cancel_order(order.id, None, None)?;
            }
            return Ok(());
        }

        let desired = {
            let cache = self.cache_ref();
            let Some(instrument) = cache.instrument(&id) else {
                return Ok(());
            };
            let Some(quote) = cache.quote(&id) else {
                return Ok(());
            };
            if now.saturating_sub(quote.ts_init.as_u64())
                > self.config.quotes_max_age_ms * 1_000_000
                || quote.bid_price >= quote.ask_price
            {
                return Ok(());
            }
            let price = if side == OrderSide::Buy {
                quote.bid_price
            } else {
                quote.ask_price
            };
            let remaining = opportunity::floor_qty(instrument, budget);
            let filled = order.map_or(Decimal::ZERO, |order| order.filled.as_decimal());
            let total = remaining
                .and_then(|qty| opportunity::floor_qty(instrument, filled + qty.as_decimal()));

            // Existing orders already reserve margin. Check only the incremental size.
            total
                .filter(|total| {
                    let previous = order.map_or(Decimal::ZERO, |order| order.total.as_decimal());
                    let increase = (total.as_decimal() - previous).max(Decimal::ZERO);
                    closing
                        || increase.is_zero()
                        || Self::free_balance(&cache, &self.accounts[i]).is_some_and(|free| {
                            let notional = increase * price.as_decimal();
                            notional / Decimal::from(self.config.leverage)
                                + notional * self.config.maker_fee(i).max(Decimal::ZERO)
                                <= free
                        })
                })
                .filter(|total| opportunity::valid_order(instrument, *total, price, closing))
                .map(|total| (price, total))
        };

        match (order, desired) {
            (Some(order), Some((price, quantity)))
                if order.price != Some(price) || order.total != quantity =>
            {
                self.modify_order(order.id, Some(quantity), Some(price), None, None, None)?;
            }
            (Some(order), None) => {
                // Keep a valid resting remainder if the new amend fails the venue filters.
                // Cancel a remainder that exceeds the current position cap.
                if order.total.as_decimal() - order.filled.as_decimal() > budget {
                    self.cancel_order(order.id, None, None)?;
                }
            }
            (None, Some((price, quantity))) => {
                let position_id = if closing {
                    let strategy_id = self.strategy_id().expect("registered strategy");
                    let cache = self.cache_ref();
                    let positions = cache.positions_open_refs(
                        None,
                        Some(&id),
                        Some(&strategy_id),
                        Some(&self.accounts[i]),
                        None,
                    );
                    ensure!(
                        positions.len() == 1,
                        "Expected one netting position for {id}"
                    );
                    Some(positions[0].id)
                } else {
                    None
                };
                let order = self.order().limit(
                    id,
                    side,
                    quantity,
                    price,
                    None,
                    None,
                    Some(true),
                    Some(closing),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                );
                self.submit_order(order, position_id, None, None)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn pnl_to_close(&self, ids: &[InstrumentId; 2], cycle: Cycle, now: u64) -> Option<Decimal> {
        let realized = self.realized(ids) - cycle.realized_at_start;
        let cache = self.cache_ref();
        let mut pnl = realized;
        for (i, id) in ids.iter().enumerate() {
            if self.portfolio().net_position(id).is_zero() {
                continue;
            }
            let book = cache.order_book(id)?;
            if now.saturating_sub(book.ts_last.as_u64()) > self.config.quotes_max_age_ms * 1_000_000
            {
                return None;
            }
            let inst = cache.instrument(id)?;
            let qty = opportunity::floor_qty(inst, self.portfolio().net_position(id).abs())?;
            let side = if i == cycle.plan.long {
                OrderSide::Sell
            } else {
                OrderSide::Buy
            };
            let price = inst
                .try_make_price_from_decimal(opportunity::book_vwap(book, qty, side)?)
                .ok()?;
            let strategy_id = self.strategy_id()?;
            let positions = cache.positions_open_refs(
                None,
                Some(id),
                Some(&strategy_id),
                Some(&self.accounts[i]),
                None,
            );
            if positions.is_empty() {
                return None;
            }
            for position in positions {
                pnl += position.unrealized_pnl(price).ok()?.as_decimal();
            }
            let notional = inst.try_calculate_notional_value(qty, price, None).ok()?;
            pnl -= notional.as_decimal() * self.config.maker_fee(i);
        }
        Some(pnl)
    }

    fn advance(&mut self, mut cycle: Cycle, now: u64) -> Result<()> {
        let pair = self.config.pairs[cycle.pair];
        let ids = Self::ids(pair);
        let long = cycle.plan.long;
        let short = 1 - long;
        let positions = ids.map(|id| self.portfolio().net_position(&id));

        if positions[long] < Decimal::ZERO || positions[short] > Decimal::ZERO {
            self.clear_orders(&ids, false)?;
            anyhow::bail!("Position side changed outside the strategy for {pair:?}");
        }
        let (l, s) = (positions[long], -positions[short]);
        let both_open = l > Decimal::ZERO && s > Decimal::ZERO;

        if cycle.phase != Phase::Closing {
            let pnl = self.pnl_to_close(&ids, cycle, now);
            let reason = if now >= cycle.plan.exit_at {
                Some("planned exit")
            } else if self.margin_limit_reached(&ids) {
                Some("maintenance margin limit")
            } else if pnl.is_some_and(|pnl| pnl <= -self.config.stop_loss_usdt) {
                Some("stop loss")
            } else if pnl.is_some_and(|pnl| pnl >= self.config.take_profit_usdt) {
                Some("take profit")
            } else {
                None
            };
            if let Some(reason) = reason {
                log::info!("{pair:?}: {reason}; estimated PnL {pnl:?} USDT");
                cycle.phase = Phase::Closing;
            }
        }

        if cycle.phase == Phase::Entering {
            let still_worth_entering = {
                let cache = self.cache_ref();
                self.markets(&cache, pair, now)
                    .and_then(|markets| {
                        opportunity::entry_edge(
                            &markets,
                            &self.config,
                            long,
                            cycle.plan.target,
                            now,
                            cycle.plan.exit_at,
                        )
                    })
                    .is_some_and(|edge| edge >= self.config.min_edge_usdt)
            };
            if !still_worth_entering {
                cycle.phase = Phase::Closing;
            } else if now >= cycle.plan.entry_deadline
                || (l >= cycle.plan.target && s >= cycle.plan.target)
            {
                cycle.phase = Phase::FinishingEntry;
            }
        }
        // Persist the phase before issuing orders so an adapter error cannot reopen entry.
        self.cycle = Some(cycle);

        match cycle.phase {
            Phase::Entering => {
                let l_budget = entry_budget(l, s, cycle.plan.target, cycle.plan.epsilon);
                let s_budget = entry_budget(s, l, cycle.plan.target, cycle.plan.epsilon);
                self.manage_order(long, ids[long], OrderSide::Buy, l_budget, false, now)?;
                self.manage_order(short, ids[short], OrderSide::Sell, s_budget, false, now)?;
            }
            Phase::FinishingEntry => {
                if self.clear_orders(&ids, true)? {
                    let still_worth_holding = {
                        let cache = self.cache_ref();
                        self.markets(&cache, pair, now)
                            .and_then(|markets| {
                                opportunity::funding_edge(
                                    &markets,
                                    &self.config,
                                    long,
                                    l.min(s),
                                    now,
                                    cycle.plan.exit_at,
                                )
                            })
                            .is_some_and(|edge| edge > Decimal::ZERO)
                    };
                    cycle.phase = if both_open
                        && (l - s).abs() <= cycle.plan.epsilon
                        && still_worth_holding
                    {
                        Phase::Holding
                    } else {
                        Phase::Closing
                    };
                    log::info!("{pair:?}: {:?} with long={l}, short={s}", cycle.phase);
                    self.cycle = Some(cycle);
                }
            }
            Phase::Holding => {
                let future_edge = {
                    let cache = self.cache_ref();
                    self.markets(&cache, pair, now).and_then(|markets| {
                        opportunity::funding_edge(
                            &markets,
                            &self.config,
                            long,
                            l.min(s),
                            now,
                            cycle.plan.exit_at,
                        )
                    })
                };
                // A zero-value future window in the post-settlement buffer exits on schedule.
                if !both_open
                    || (l - s).abs() > cycle.plan.epsilon
                    || future_edge.is_some_and(|edge| edge < Decimal::ZERO)
                {
                    cycle.phase = Phase::Closing;
                    log::info!("{pair:?}: hedge or remaining funding deteriorated");
                    self.cycle = Some(cycle);
                }
            }
            Phase::Closing => {
                if !self.clear_orders(&ids, true)? {
                    return Ok(());
                }
                if l.is_zero() && s.is_zero() {
                    if self.clear_orders(&ids, false)? {
                        log::info!("{pair:?}: flat on both venues");
                        self.scan_after[cycle.pair] = cycle.plan.exit_at;
                        self.cycle = None;
                    }
                    return Ok(());
                }
                let l_budget = exit_budget(l, s, cycle.plan.epsilon);
                let s_budget = exit_budget(s, l, cycle.plan.epsilon);
                self.manage_order(long, ids[long], OrderSide::Sell, l_budget, true, now)?;
                self.manage_order(short, ids[short], OrderSide::Buy, s_budget, true, now)?;
            }
        }
        Ok(())
    }
}

impl DataActor for FundingStrategy {
    fn on_start(&mut self) -> Result<()> {
        for pair in self.config.pairs.clone() {
            for id in Self::ids(pair) {
                self.subscribe_quotes(id, None, None);
                self.subscribe_book_deltas(id, BookType::L2_MBP, None, None, true, None);
                self.subscribe_mark_prices(id, None, None);
                self.subscribe_funding_rates(id, None, None);
            }
        }
        Ok(())
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> Result<()> {
        self.scan_on_market_update(quote.instrument_id)
    }

    fn on_funding_rate(&mut self, rate: &FundingRateUpdate) -> Result<()> {
        self.scan_on_market_update(rate.instrument_id)
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> Result<()> {
        if !matches!(event.name.as_str(), CHASE_TIMER | HOLDING_TIMER) {
            return Ok(());
        }
        let Some(cycle) = self.cycle else {
            return self.sync_timer(None);
        };
        let timer = CycleTimer::for_phase(cycle.phase);
        if event.name.as_str() != timer.name() {
            // Ignore already queued events from a canceled timer.
            return self.sync_timer(Some(timer));
        }
        let now = self.clock().timestamp_ns().as_u64();
        self.advance_and_sync(cycle, now)
    }

    fn on_stop(&mut self) -> Result<()> {
        self.sync_timer(None)?;
        if let Some(cycle) = self.cycle {
            self.clear_orders(&Self::ids(self.config.pairs[cycle.pair]), false)?;
            log::warn!(
                "Strategy stopped during an active cycle; existing positions require review"
            );
        }
        Ok(())
    }
}

fn entry_budget(own: Decimal, other: Decimal, target: Decimal, epsilon: Decimal) -> Decimal {
    (target.min(other + epsilon) - own).max(Decimal::ZERO)
}

fn exit_budget(own: Decimal, other: Decimal, epsilon: Decimal) -> Decimal {
    own.min(own - other + epsilon).max(Decimal::ZERO)
}

#[cfg(test)]
mod tests {
    use super::{CycleTimer, Phase, entry_budget, exit_budget};
    use rust_decimal::Decimal;

    #[test]
    fn execution_phases_chase_and_holding_uses_its_own_timer() {
        for phase in [Phase::Entering, Phase::FinishingEntry, Phase::Closing] {
            assert_eq!(CycleTimer::for_phase(phase), CycleTimer::Chase);
            assert_eq!(CycleTimer::for_phase(phase).interval_ms(), 500);
        }
        assert_eq!(CycleTimer::for_phase(Phase::Holding), CycleTimer::Holding);
        assert_eq!(CycleTimer::for_phase(Phase::Holding).interval_ms(), 1_000);
    }

    #[test]
    fn independent_fills_do_not_exceed_the_position_gap() {
        let target = Decimal::from(2000);
        let epsilon = Decimal::from(100);
        for long in [0, 50, 100, 1950, 2000].map(Decimal::from) {
            for short in [0, 50, 100, 1950, 2000].map(Decimal::from) {
                if (long - short).abs() <= epsilon {
                    assert!(long + entry_budget(long, short, target, epsilon) - short <= epsilon);
                    assert!(short + entry_budget(short, long, target, epsilon) - long <= epsilon);
                    assert!(short - (long - exit_budget(long, short, epsilon)) <= epsilon);
                    assert!(long - (short - exit_budget(short, long, epsilon)) <= epsilon);
                }
            }
        }
        assert_eq!(
            entry_budget(0.into(), 50.into(), target, epsilon),
            150.into()
        );
        assert_eq!(exit_budget(50.into(), 100.into(), epsilon), 50.into());
    }
}
