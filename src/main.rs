mod config;
mod opportunity;
mod strategy;

use std::{collections::HashMap, env, path::PathBuf};

use anyhow::Result;
use config::Config;
use nautilus_binance::{
    common::enums::{BinanceEnvironment, BinanceProductType},
    config::{BinanceDataClientConfig, BinanceExecutionClientConfig},
    factories::{BinanceDataClientFactory, BinanceExecutionClientFactory},
};
use nautilus_bybit::{
    common::enums::{BybitEnvironment, BybitPositionMode, BybitProductType},
    config::{BybitDataClientConfig, BybitExecutionClientConfig},
    factories::{BybitDataClientFactory, BybitExecutionClientFactory},
};
use nautilus_common::enums::Environment;
use nautilus_live::{config::LiveExecutionEngineConfig, node::LiveNode};
use nautilus_model::identifiers::{AccountId, TraderId};
use strategy::FundingStrategy;

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
    let config_file = env::args_os()
        .nth(1)
        .map_or_else(|| PathBuf::from("funding.toml"), PathBuf::from);
    let config = Config::load(&config_file)?;
    let binance_account = AccountId::from("BINANCE-FUNDING-DEMO");
    let bybit_account = AccountId::from("BYBIT-FUNDING-DEMO");

    let binance_leverages = config
        .pairs
        .iter()
        .map(|pair| {
            (
                pair.binance
                    .symbol
                    .as_str()
                    .trim_end_matches("-PERP")
                    .to_owned(),
                config.leverage,
            )
        })
        .collect();
    let bybit_leverages: HashMap<_, _> = config
        .pairs
        .iter()
        .map(|pair| {
            (
                pair.bybit
                    .symbol
                    .as_str()
                    .trim_end_matches("-LINEAR")
                    .to_owned(),
                config.leverage,
            )
        })
        .collect();
    let bybit_modes = bybit_leverages
        .keys()
        .map(|symbol| (symbol.clone(), BybitPositionMode::MergedSingle))
        .collect();

    let binance_data = BinanceDataClientConfig {
        product_type: BinanceProductType::UsdM,
        environment: BinanceEnvironment::Demo,
        ..Default::default()
    };
    let binance_exec = BinanceExecutionClientConfig {
        account_id: binance_account,
        product_type: BinanceProductType::UsdM,
        environment: BinanceEnvironment::Demo,
        futures_leverages: Some(binance_leverages),
        ..Default::default()
    };
    let bybit_data = BybitDataClientConfig {
        product_types: vec![BybitProductType::Linear],
        environment: BybitEnvironment::Demo,
        ..Default::default()
    };
    let bybit_exec = BybitExecutionClientConfig {
        account_id: Some(bybit_account),
        product_types: vec![BybitProductType::Linear],
        environment: BybitEnvironment::Demo,
        futures_leverages: Some(bybit_leverages),
        position_mode: Some(bybit_modes),
        ..Default::default()
    };

    // The node uses the live event loop. Both adapters explicitly select DEMO endpoints.
    let mut node = LiveNode::builder(TraderId::from("FUNDING-001"), Environment::Live)?
        .with_name("Funding-DEMO")
        .with_exec_engine_config(LiveExecutionEngineConfig {
            open_check_interval_secs: Some(10.0),
            position_check_interval_secs: Some(30.0),
            ..Default::default()
        })
        .add_data_client(
            None,
            Box::new(BinanceDataClientFactory::new()),
            Box::new(binance_data),
        )?
        .add_data_client(
            None,
            Box::new(BybitDataClientFactory::new()),
            Box::new(bybit_data),
        )?
        .add_exec_client(
            None,
            Box::new(BinanceExecutionClientFactory::new()),
            Box::new(binance_exec),
        )?
        .add_exec_client(
            None,
            Box::new(BybitExecutionClientFactory::new()),
            Box::new(bybit_exec),
        )?
        .with_reconciliation(true)
        .with_timeout_connection_secs(45)
        .with_delay_post_stop_secs(5)
        .build()?;

    node.add_strategy(FundingStrategy::new(
        config,
        [binance_account, bybit_account],
    )?)?;
    node.run().await
}
