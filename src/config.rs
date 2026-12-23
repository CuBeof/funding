use std::{collections::HashSet, fs, path::Path};

use anyhow::{Context, Result, ensure};
use nautilus_model::identifiers::InstrumentId;
use rust_decimal::Decimal;
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub leverage: u32,
    pub margin_cap_usdt: Decimal,
    pub free_margin_pct: Decimal,
    pub epsilon_usdt: Decimal,
    pub min_edge_usdt: Decimal,
    pub entry_budget_secs: u64,
    pub settlement_buffer_secs: u64,
    pub quotes_max_age_ms: u64,
    pub funding_max_age_secs: u64,
    pub stop_loss_usdt: Decimal,
    pub max_maintenance_margin_pct: Decimal,
    pub take_profit_usdt: Decimal,
    pub adverse_funding_bps: Decimal,
    pub adverse_basis_bps: Decimal,
    pub binance_maker_fee_bps: Decimal,
    pub bybit_maker_fee_bps: Decimal,
    pub pairs: Vec<PairConfig>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairConfig {
    pub binance: InstrumentId,
    pub bybit: InstrumentId,
    pub binance_funding_interval_minutes: Option<u16>,
    pub bybit_funding_interval_minutes: Option<u16>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let config: Self = toml::from_str(&fs::read_to_string(path)?)
            .with_context(|| format!("Reading {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn maker_fee(&self, venue_index: usize) -> Decimal {
        [self.binance_maker_fee_bps, self.bybit_maker_fee_bps][venue_index] / Decimal::from(10_000)
    }

    fn validate(&self) -> Result<()> {
        ensure!(!self.pairs.is_empty(), "At least one pair is required");
        ensure!(self.leverage > 0, "Leverage must be positive");
        ensure!(
            self.free_margin_pct > Decimal::ZERO && self.free_margin_pct <= Decimal::from(100),
            "free_margin_pct must be in (0, 100]",
        );
        ensure!(
            self.margin_cap_usdt > Decimal::ZERO
                && self.epsilon_usdt > Decimal::ZERO
                && self.stop_loss_usdt > Decimal::ZERO
                && self.take_profit_usdt > Decimal::ZERO
                && self.max_maintenance_margin_pct > Decimal::ZERO
                && self.max_maintenance_margin_pct < Decimal::from(100)
                && self.min_edge_usdt >= Decimal::ZERO
                && self.adverse_funding_bps >= Decimal::ZERO
                && self.adverse_basis_bps >= Decimal::ZERO,
            "Invalid USDT limits or stress parameters",
        );
        ensure!(
            [self.binance_maker_fee_bps, self.bybit_maker_fee_bps]
                .iter()
                .all(|fee| fee.abs() < Decimal::from(10_000)),
            "Invalid maker fee in basis points",
        );
        ensure!(
            (1..=3600).contains(&self.entry_budget_secs)
                && (6..=300).contains(&self.settlement_buffer_secs)
                && (1..=60_000).contains(&self.quotes_max_age_ms)
                && (1..=3600).contains(&self.funding_max_age_secs),
            "Invalid entry, settlement or data age window",
        );

        let mut instruments = HashSet::new();
        for pair in &self.pairs {
            ensure!(
                pair.binance.venue.as_str() == "BINANCE"
                    && pair.bybit.venue.as_str() == "BYBIT"
                    && pair.binance.symbol.as_str().ends_with("-PERP")
                    && pair.bybit.symbol.as_str().ends_with("-LINEAR"),
                "Expected Binance USD-M and Bybit linear perpetual IDs: {pair:?}",
            );
            ensure!(
                instruments.insert(pair.binance) && instruments.insert(pair.bybit),
                "An instrument can only occur in one pair: {pair:?}",
            );
            for interval in [
                pair.binance_funding_interval_minutes,
                pair.bybit_funding_interval_minutes,
            ]
            .into_iter()
            .flatten()
            {
                ensure!(
                    (1..=1440).contains(&interval),
                    "Invalid funding interval for {pair:?}"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn sample_config_loads() {
        let config: Config = toml::from_str(include_str!("../funding.example.toml")).unwrap();
        config.validate().unwrap();
        assert_eq!(config.pairs.len(), 1);
    }
}
