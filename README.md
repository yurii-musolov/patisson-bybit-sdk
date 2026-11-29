# Bybit SDK

[![Crates.io](https://img.shields.io/crates/v/patisson-bybit-sdk.svg)](https://crates.io/crates/patisson-bybit-sdk)
[![Documentation](https://docs.rs/patisson-bybit-sdk/badge.svg)](https://docs.rs/patisson-bybit-sdk)
[![MIT licensed](https://img.shields.io/crates/l/patisson-bybit-sdk.svg)](LICENSE)

Unofficial Rust SDK for the [Bybit exchange API](https://bybit-exchange.github.io/docs/v5/intro).

## Disclaimer

### Stability & Versioning Policy

No stability or backward-compatibility guarantees are provided.

Every version change must be treated as a breaking change, including minor and patch releases.

Users are strongly advised to pin an exact version, for example:

```toml
patisson-bybit-sdk = "=0.5.0"
```

### Maintenance Policy

This package is developed only in the author's free time.

Releases are best-effort and not planned in advance.

The scope of the package is intentionally limited to the most commonly used functionality.

## Features

- REST API support
- Websocket API support
- Only async clients
- All categories: Spot, Linear, Inverse, Option
- New response fields don't break parsing: a field Bybit adds is ignored and
  logged once per type and field with `tracing::warn!`, so you know an SDK
  update may expose it

## TLS

REST and WebSocket share one TLS backend, selected with a Cargo feature
(enable exactly one):

- `rustls` (default): rustls with aws-lc-rs and the operating system's root
  certificates; no OpenSSL needed.
- `native-tls`: the platform TLS library (OpenSSL on Linux, Schannel on
  Windows, Security.framework on macOS).

```toml
patisson-bybit-sdk = { version = "=0.5.0", default-features = false, features = ["native-tls"] }
```

## Examples

See [`examples/`](examples) for runnable programs.

### Get tickers

```rust
use bybit::{
    Category, Environment,
    http::{Client, Config, GetTickersParams},
};

let cfg = Config::for_env(Environment::Mainnet);
let client = Client::new(cfg)?;
// If category=option, symbol or baseCoin must be passed.
let params = GetTickersParams::new(Category::Linear).with_symbol("BTCUSDT");
let response = client.get_tickers(&params).await?;
println!("{response:#?}");
```

### Private endpoints, timeouts and rate limiting

```rust
use std::time::Duration;

use bybit::{
    Environment,
    http::{Client, Config, RateLimiterConfig},
};

let cfg = Config::for_env(Environment::Demo)
    .credentials(api_key, api_secret)
    .recv_window(5_000) // Milliseconds.
    .timeout(Some(Duration::from_secs(10)))
    .rate_limiter(RateLimiterConfig::bybit_base_tier_defaults());
let client = Client::new(cfg)?;
```

Calling a private endpoint on a client without credentials returns
`Error::MissingCredentials`.

REST requests honour the `HTTP(S)_PROXY` environment variables; set a proxy
explicitly with `Config::proxy("http://127.0.0.1:8080")`.

### Clock synchronization

Bybit rejects signed requests whose timestamp is more than `recv_window` behind
(or 1 s ahead of) its own clock (`retCode` 10002). `Client::sync_time` measures
the offset to the server clock and applies it to every signed request; call it
after creating the client and periodically in long-running programs. When a
signed request is rejected with 10002 anyway, the client re-synchronizes and
retries it once (`Config::resync_time_on_timestamp_error`, enabled by default).
`Client::clock()` shares the offset with WebSocket streams (see below).

`Error` has helpers for common decisions: `api_code()` (compare with the
constants in `bybit::ret_code`), `is_retryable()`, `is_rate_limited()`,
`is_timestamp_error()` and `is_not_modified()`.

```rust
let offset_ms = client.sync_time().await?;
```

### Subscribe to public channel 'ticker'

Topics subscribed with `Handle::subscribe` are restored automatically after
every reconnect.

```rust
use bybit::{Category, Environment, Topic, ws};

let config = ws::Config::public(Environment::Mainnet, Category::Linear);
let (handle, mut events) = ws::Stream::new(config);
handle.subscribe(vec![Topic::Ticker(String::from("BTCUSDT"))]).await?;
handle.connect().await?;

while let Some(event) = events.recv().await {
    match event {
        ws::Event::Message(msg) => println!("{msg:?}"),
        // Data events were dropped because the event queue was full.
        ws::Event::Lagged { dropped } => eprintln!("lagged: {dropped} events dropped"),
        ws::Event::SubscribeFailed { topics, ret_msg } => eprintln!("{topics:?}: {ret_msg:?}"),
        ws::Event::Disconnected { .. } => break,
        _ => {}
    }
}
```

### Subscribe to private channels

With credentials the driver sends `auth` on every (re)connect and subscribes
once it succeeded. Pass the REST client's clock so that `auth` uses the server
time measured by `sync_time`.

```rust
use bybit::{Environment, Topic, ws};

let config = ws::Config::private(Environment::Demo)
    .credentials(api_key, api_secret)
    .server_clock(client.clock());
let (handle, mut events) = ws::Stream::new(config);
handle
    .subscribe(vec![
        Topic::ExecutionAllCategory,
        Topic::OrderAllCategory,
        Topic::PositionAllCategory,
        Topic::Wallet,
    ])
    .await?;
handle.connect().await?;

while let Some(event) = events.recv().await {
    match event {
        ws::Event::Authenticated => println!("authenticated"),
        ws::Event::AuthFailed { ret_msg } => {
            eprintln!("auth rejected: {ret_msg:?}");
            break;
        }
        ws::Event::Message(msg) => println!("{msg:?}"),
        ws::Event::Disconnected { .. } => break,
        _ => {}
    }
}
```

### Order entry over WebSocket

`ws::TradeClient` places, amends and cancels orders over the order entry
stream (`/v5/trade`), matching replies to requests. It is not available on
demo trading (use testnet or mainnet). A reply only means Bybit accepted the
request; the order stream confirms the status. Requests in flight when the
connection drops fail with `ws::Error::ConnectionLost` and are not resent.

> **Not yet tested on a live account.** `TradeClient` is covered by tests
> against a local server that speaks the order entry protocol, but it has not
> been run against Bybit itself (mainnet or testnet). Try it with small,
> far-from-market post-only orders first (`examples/ws-trade.rs`) and please
> report any problem.

```rust
use bybit::{
    Category, Environment, OrderType, Side,
    http::PlaceOrderRequest,
    ws::{self, TradeClient},
};
use rust_decimal::dec;

let config = ws::Config::trade(Environment::Testnet)?
    .credentials(api_key, api_secret)
    .server_clock(client.clock());
let (trade, mut events) = TradeClient::new(config)?;
trade.connect().await?;
// Requests are accepted after ws::Event::Authenticated.

let mut order = PlaceOrderRequest::new(Category::Linear, "BTCUSDT", Side::Buy, OrderType::Limit, dec!(0.001));
order.price = Some(dec!(10000));
let reply = trade.place_order(&order).await?;
println!("order id: {}", reply.data.order_id);
```

### Local account state

`AccountState` keeps open orders, positions and wallet balances from REST
snapshots and the private stream, ignoring stale updates. Reload the snapshots
after every authentication and after `Event::Lagged`:

```rust
use bybit::{AccountScope, AccountState, AccountType, ws};

let scope = AccountScope::new().linear("USDT").wallet(AccountType::UNIFIED);
let mut state = AccountState::new();

while let Some(event) = events.recv().await {
    match event {
        ws::Event::Authenticated | ws::Event::Lagged { .. } => {
            state.reload(&client, &scope).await?;
        }
        ws::Event::Message(ws::IncomingMessage::Topic(msg)) => {
            for change in state.apply(msg) {
                println!("{change:?}");
            }
        }
        ws::Event::Disconnected { .. } => break,
        _ => {}
    }
}
```

See `examples/account-state.rs` for a complete program.

## Migration from 0.4

0.5.0 has breaking changes. It fixes the public spot and option streams,
checked on mainnet:

- **`TradeSnapshotMsg::tick_direction`** is `Option`: spot and option
  trades have no tick direction, and every one of them failed to parse
  in 0.4.
- **`OrderbookMsg::Snapshot` and `Delta`** have an `id` (option stream);
  struct literals of them must set it.

The public spot and option streams (tickers, trades, klines, order books,
subscribe replies) and the linear futures ticker were checked on mainnet.
The other linear and inverse streams, private streams and REST responses
still follow the docs only.

## Migration from 0.3

0.4.0 has breaking changes. The response models now follow the official
Bybit V5 docs, and several of them did not parse real responses before:

- **Tickers (WebSocket).** `TickerMsg::Snapshot` has an `id` and its `data` is
  `TickerSnapshot::{Linear, Option, Spot}`: spot and option tickers have
  their own fields (`SpotTickerMsg`, `OptionTickerMsg`).
  `TickerSnapshotMsg::funding_rate` is `Option` (futures send `""`).
- **`FastExecutionMsg`** has only the fields `execution.fast` sends.
- **`IncomingMessage::CommandResp`** is the subscribe reply of the option
  and spread public streams; add a `_` arm to exhaustive matches.
- **`Topic::Greek`** subscribes to `greeks` (it sent `greek`, which Bybit
  rejected).
- **`CancelAllOrdersResponse`** is a struct with `list` and `success`.
- **Now `Option`:** `ExecutionEntry::closed_size`,
  `TransactionLog::bonus_change` and `funding`, `DepositRecord::deposit_fee`,
  `DeliveryRecord::entry_price`, `SpotAsset::withdraw`.
  `APIKeyInformation::deadline_day` is `i64`.
- **New public fields** on many response structs, `Resp` and `List`: struct
  literals of these types must set them.
- **Deprecated:** `switch_cross_isolated_margin`, `set_risk_limit`,
  `save_transfer_sub_member` and `get_asset_info`; the docs list their
  endpoints as abandoned.

New: a field Bybit adds to a response is logged once with `tracing::warn!`
(per type and field), so you know an SDK update may expose it. Fixed:
`txID` of deposit and withdrawal records (and the `tx_id` filters),
`DepositStatus`, `execution.fast`, linear futures tickers.

The changes follow the official docs and are not yet checked against the
live API.

## Migration from 0.2

0.3.0 has breaking changes:

- **TLS features.** REST and WebSocket now share one TLS backend. `rustls` is
  the default; 0.2 built WebSocket with native-tls. To keep the platform TLS
  library, use `default-features = false, features = ["native-tls"]`.
- **`Environment`.** Pick URLs with `http::Config::for_env(env)`,
  `ws::Config::public(env, category)` and `ws::Config::private(env)` instead of
  `BASE_URL_*` + `Path`. The `BASE_URL_*` constants are deprecated.
- **WebSocket subscriptions and auth.** Use `Handle::subscribe` /
  `Handle::unsubscribe` and `ws::Config::credentials`: the driver
  authenticates and restores the subscriptions on every reconnect, so there
  is no need to resend them after `Event::Connected`. `ws::Command` and
  `ws::Event` have new variants (`Authenticated`, `AuthFailed`,
  `SubscribeFailed`, `Lagged`); add a `_` arm to exhaustive matches.
- **String parameters.** `with_*` setters and `new(..)` constructors take
  `impl Into<String>`: pass `"BTCUSDT"` directly; `"BTCUSDT".into()` no longer
  infers a type.
- **Response models aligned with the live API.**
  `get_mark_price_kline`, `get_index_price_kline` and
  `get_premium_index_price_kline` return `PriceKLine` (rows of five values);
  `Position::position_status` and the withdrawal fees and limits of
  `CoinChain` are `Option`; `DepositCoinConfig::block_confirm_number` is a
  number; `OptionInstrumentsInfo` follows the option instruments response.
- **Deprecated:** the spot leveraged token methods (Bybit shut that API down
  on 2025-07-04).

New: `ws::TradeClient` (order entry over WebSocket), `AccountState::load` /
`reload` with `AccountScope`, automatic retry of timestamp errors (10002)
after `sync_time`, `Error` helpers and the `ret_code` constants, and
documentation for every public item.

## License

This project is licensed under the [MIT license](LICENSE).
