use nautilus_model::{
    data::FundingRateUpdate,
    enums::OrderSide,
    instruments::{Instrument, InstrumentAny},
    orderbook::OrderBook,
    types::{Currency, Price, Quantity},
};
use rust_decimal::Decimal;

use crate::config::Config;

pub const SECOND: u64 = 1_000_000_000;

#[derive(Clone, Copy, Debug)]
pub struct Market<'a> {
    pub instrument: &'a InstrumentAny,
    pub book: &'a OrderBook,
    pub bid: Price,
    pub ask: Price,
    pub mark: Price,
    pub funding: FundingRateUpdate,
    pub fallback_interval_minutes: Option<u16>,
}

#[derive(Clone, Copy, Debug)]
pub struct Plan {
    pub long: usize,
    pub target: Decimal,
    pub epsilon: Decimal,
    pub entry_deadline: u64,
    pub exit_at: u64,
    pub edge: Decimal,
}

pub fn compatible(markets: &[Market<'_>; 2]) -> bool {
    let usdt = Currency::USDT();
    let base = markets[0].instrument.base_currency();
    base.is_some()
        && markets.iter().all(|market| {
            let inst = market.instrument;
            matches!(inst, InstrumentAny::CryptoPerpetual(_))
            && !inst.is_inverse()
            && inst.base_currency() == base
            && inst.quote_currency() == usdt
            && inst.settlement_currency() == usdt
            // Supported adapters expose these linear USDT instruments in base units.
            && inst.multiplier().as_decimal() == Decimal::ONE
        })
}

pub fn floor_qty(instrument: &InstrumentAny, qty: Decimal) -> Option<Quantity> {
    let increment = instrument.size_increment().as_decimal();
    if qty < increment || increment <= Decimal::ZERO {
        return None;
    }
    let aligned = (qty / increment).floor() * increment;
    let qty = instrument
        .try_make_qty_from_decimal(aligned, Some(true))
        .ok()?;
    instrument.try_normalize_qty(qty).ok()
}

fn common_qty(markets: &[Market<'_>; 2], cap: Decimal) -> Option<Decimal> {
    let step = shared_step(
        markets[0].instrument.size_increment().as_decimal(),
        markets[1].instrument.size_increment().as_decimal(),
    )?;
    let amount = (cap / step).floor() * step;
    markets
        .iter()
        .all(|market| {
            floor_qty(market.instrument, amount).is_some_and(|qty| qty.as_decimal() == amount)
        })
        .then_some(amount)
}

fn shared_step(a: Decimal, b: Decimal) -> Option<Decimal> {
    let (a, b) = (a.normalize(), b.normalize());
    if a <= Decimal::ZERO || b <= Decimal::ZERO {
        return None;
    }
    let scale = a.scale().max(b.scale());
    let units = |step: Decimal| {
        step.mantissa()
            .checked_mul(10_i128.pow(scale - step.scale()))
    };
    let (a, b) = (units(a)?, units(b)?);
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    Decimal::try_from_i128_with_scale((a / x).checked_mul(b)?, scale).ok()
}

pub fn valid_order(instrument: &InstrumentAny, qty: Quantity, price: Price, closing: bool) -> bool {
    if qty.as_decimal() <= Decimal::ZERO
        || instrument.min_quantity().is_some_and(|min| qty < min)
        || instrument.max_quantity().is_some_and(|max| qty > max)
    {
        return false;
    }
    let Ok(notional) = instrument.try_calculate_notional_value(qty, price, None) else {
        return false;
    };
    (closing
        || instrument
            .min_notional()
            .is_none_or(|min| notional.as_decimal() >= min.as_decimal()))
        && instrument
            .max_notional()
            .is_none_or(|max| notional.as_decimal() <= max.as_decimal())
}

pub fn maker_price(market: &Market<'_>, side: OrderSide) -> Price {
    match side {
        OrderSide::Buy => market.bid,
        _ => market.ask,
    }
}

pub fn book_vwap(book: &OrderBook, qty: Quantity, side: OrderSide) -> Option<Decimal> {
    let worst = book.get_worst_px_for_quantity(qty, side)?;
    if book.get_quantity_for_price(worst, side) < qty.as_f64() {
        return None;
    }
    Decimal::try_from(book.get_avg_px_for_quantity(qty, side)).ok()
}

pub fn funding_edge(
    markets: &[Market<'_>; 2],
    cfg: &Config,
    long: usize,
    qty: Decimal,
    now: u64,
    through: u64,
) -> Option<Decimal> {
    let adverse_rate = cfg.adverse_funding_bps / Decimal::from(10_000);
    let mut total = Decimal::ZERO;
    for (i, market) in markets.iter().enumerate() {
        let first = market.funding.next_funding_ns?.as_u64();
        // A past "next" timestamp means the feed hasn't rolled to the next event yet.
        if first <= now {
            return None;
        }
        if first > through {
            continue;
        }
        let minutes = market.funding.interval.or(market.fallback_interval_minutes);
        let count = match minutes {
            Some(m) if m > 0 => 1 + (through - first) / (u64::from(m) * 60 * SECOND),
            _ if through - first <= cfg.settlement_buffer_secs * SECOND => 1,
            _ => return None,
        };
        let signed_rate = if i == long {
            -market.funding.rate
        } else {
            market.funding.rate
        };
        total +=
            qty * market.mark.as_decimal() * (signed_rate - adverse_rate) * Decimal::from(count);
    }
    Some(total)
}

pub fn entry_edge(
    markets: &[Market<'_>; 2],
    cfg: &Config,
    long: usize,
    qty: Decimal,
    now: u64,
    through: u64,
) -> Option<Decimal> {
    let mut edge = funding_edge(markets, cfg, long, qty, now, through)?;
    let adverse_basis = cfg.adverse_basis_bps / Decimal::from(10_000);
    for (i, market) in markets.iter().enumerate() {
        let (entry_side, exit_side, direction) = if i == long {
            (OrderSide::Buy, OrderSide::Sell, Decimal::ONE)
        } else {
            (OrderSide::Sell, OrderSide::Buy, -Decimal::ONE)
        };
        let entry = maker_price(market, entry_side).as_decimal();
        let qty_on_venue = floor_qty(market.instrument, qty)?;
        let exit = book_vwap(market.book, qty_on_venue, exit_side)?;
        let fee_rate = cfg.maker_fee(i);
        edge += qty
            * (direction * (exit - entry)
                - (entry + exit) * fee_rate
                - market.mark.as_decimal() * adverse_basis / Decimal::TWO);
    }
    Some(edge)
}

pub fn best_plan(
    markets: &[Market<'_>; 2],
    balances: [Decimal; 2],
    cfg: &Config,
    now: u64,
) -> Option<Plan> {
    if !compatible(markets) || balances.iter().any(|balance| *balance <= Decimal::ZERO) {
        return None;
    }
    let sizing = |i: usize| {
        let market = &markets[i];
        let margin = cfg
            .margin_cap_usdt
            .min(balances[i] * cfg.free_margin_pct / Decimal::from(100));
        margin * Decimal::from(cfg.leverage) / market.mark.as_decimal()
    };
    let target = common_qty(markets, sizing(0).min(sizing(1)))?;
    let epsilon = (cfg.epsilon_usdt / markets[0].mark.as_decimal())
        .min(cfg.epsilon_usdt / markets[1].mark.as_decimal());
    let settlements = [
        markets[0].funding.next_funding_ns?.as_u64(),
        markets[1].funding.next_funding_ns?.as_u64(),
    ];
    let buffer = cfg.settlement_buffer_secs * SECOND;
    let deadline = settlements[0].min(settlements[1]).saturating_sub(buffer);
    if now.saturating_add(cfg.entry_budget_secs * SECOND) > deadline {
        return None;
    }

    let mut best = None::<Plan>;
    for long in [0, 1] {
        let first_orders_valid = markets.iter().enumerate().all(|(i, market)| {
            let side = if i == long {
                OrderSide::Buy
            } else {
                OrderSide::Sell
            };
            floor_qty(market.instrument, target.min(epsilon)).is_some_and(|qty| {
                valid_order(market.instrument, qty, maker_price(market, side), false)
            })
        });
        if !first_orders_valid {
            continue;
        }
        for settlement in settlements {
            let exit_at = settlement.saturating_add(buffer);
            // A second settlement inside the exit buffer is an ambiguous exit window.
            if settlements.iter().any(|t| *t > settlement && *t <= exit_at) {
                continue;
            }
            if let Some(edge) = entry_edge(markets, cfg, long, target, now, exit_at)
                && edge >= cfg.min_edge_usdt
                && best.is_none_or(|plan| edge > plan.edge)
            {
                best = Some(Plan {
                    long,
                    target,
                    epsilon,
                    entry_deadline: deadline,
                    exit_at,
                    edge,
                });
            }
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::shared_step;
    use rust_decimal::Decimal;

    #[test]
    fn common_step_is_an_exact_multiple_of_both_venue_steps() {
        assert_eq!(
            shared_step(Decimal::new(2, 2), Decimal::new(3, 2)),
            Some(Decimal::new(6, 2)),
        );
        assert_eq!(
            shared_step(Decimal::new(1, 3), Decimal::new(1, 2)),
            Some(Decimal::new(1, 2)),
        );
    }
}
