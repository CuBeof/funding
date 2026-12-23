# Funding arbitrage DEMO

This Rust strategy scans explicitly configured Binance USDⓈ-M and Bybit linear USDT perpetual pairs and trades at most one pair at a time. Both NautilusTrader adapters select their DEMO environment. The node uses the Nautilus live event loop for venue connectivity.

## Run

Use Rust 1.100.1 or later. Copy `funding.example.toml` to `funding.toml`, set your pairs, fees and risk thresholds, and provide DEMO credentials through environment variables or an untracked `.env` file.

```text
BINANCE_DEMO_API_KEY
BINANCE_DEMO_API_SECRET
BYBIT_DEMO_API_KEY
BYBIT_DEMO_API_SECRET
```

```sh
cargo run --locked -- funding.toml
```

Use dedicated demo accounts with USDT collateral and Binance One-way mode. The Bybit client requests one-way mode for configured symbols. The clients request configured leverage at startup. Verify these account settings on the venues before trading. The strategy skips pairs that already have a reconciled position or working order.

## Lifecycle

- Subscribe to quotes, managed L2 books, mark prices and funding rates for all configured instruments. While flat, quote and funding updates trigger a check of the affected pair at most once per 500 ms. When a pair qualifies, compare all available candidates before opening. Evaluate both long/short directions and windows around the published next settlements. Eligibility uses maker fees, a funding and basis stress buffer, and a book-based exit estimate.
- Calculate each venue's initial margin allocation as `min(margin_cap_usdt, free_usdt * free_margin_pct / 100)`. The shared target and epsilon are converted from USDT to base quantity using each initial mark and frozen for the cycle. Target is rounded down to a quantity that fits both venues. The strategy currently accepts linear perpetuals with unit base multiplier.
- Run the 500 ms chase timer during entry, entry cleanup and closing. Manage one post-only order per instrument. Inventory, orders and account data come from Nautilus Portfolio and Cache. Both opening and closing enforce the frozen quantity gap. An epsilon that cannot fit a minimum executable order on both venues causes the candidate to be skipped.
- Leave entry when the target is filled or time runs out. During holding, replace the chase timer with a 1 s timer for funding, USDT stop loss and take profit, and the planned exit. Restart the chase timer when closing starts and cancel it once both positions and working orders are cleared. Use post-only reduce-only orders for every exit. A stop starts a maker exit and the price can keep moving while the orders wait for fills.
- Closing PnL uses Nautilus position and realized PnL data, a current book-based exit valuation and estimated closing fees. Streaming funding rates score the opportunity. Confirmed funding cash flows are reflected where the adapter emits position adjustments; this strategy has no separate private funding-ledger reconciliation.

On shutdown the strategy requests cancellation of its working orders. Review any remaining demo positions on the venues before restarting. The strategy does not resume a prior cycle from existing positions.
