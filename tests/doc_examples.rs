//! Response examples from the official Bybit V5 API documentation
//! (`bybit-exchange/docs`, branch `master`, 2026-11-26), parsed with the SDK
//! types. Each example must deserialize without error and without silently
//! ignoring any field, so a model that drifts from the docs fails here
//! instead of losing data at runtime.
//!
//! The fixtures in `tests/fixtures/docs/` (REST endpoints in `rest/`,
//! WebSocket messages in `ws/`) are the documentation examples as
//! published, split where one code block holds several, with one fix: the Get Position Info example spells
//! `mmrSysUpdateTime`, while its parameter table (and the live API) use
//! `mmrSysUpdatedTime`.

use bybit::{
    http::*,
    ws::{FastExecutionMsg, IncomingMessage, TickerMsg, TickerSnapshot, TopicMessage},
};
use serde::de::DeserializeOwned;

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/docs/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// Deserialize `name` as `T`, failing on errors and on ignored fields.
fn parse<T: DeserializeOwned>(name: &str) -> T {
    let json = fixture(name);
    let (value, ignored) =
        bybit::__private::unmodelled_fields(&json).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert!(
        ignored.is_empty(),
        "{name}: fields not modelled: {ignored:?}"
    );
    value
}

#[test]
fn rest_responses_match_the_documentation() {
    parse::<Resp<AccountInfo>>("account_info.json");
    parse::<Resp<List<WalletBalance>>>("wallet_balance.json");
    parse::<Resp<CoinInfoResult>>("coin_info.json");
    parse::<Resp<CursorPagination<Position>>>("position_info.json");
}

#[test]
fn instruments_info_matches_the_documentation() {
    let linear = parse::<Resp<InstrumentsInfo>>("instruments_info_linear.json");
    let InstrumentsInfo::Linear { list, .. } = linear.result else {
        panic!("not a linear list");
    };
    assert!(list[0].symbol_id.is_some());
    assert!(list[0].tags.is_empty());

    let pre_listing = parse::<Resp<InstrumentsInfo>>("instruments_info_linear_pre_listing.json");
    let InstrumentsInfo::Linear { list, .. } = pre_listing.result else {
        panic!("not a linear list");
    };
    assert!(list[0].is_pre_listing);
    assert!(list[0].pre_listing_info.is_some());

    parse::<Resp<InstrumentsInfo>>("instruments_info_option.json");

    let spot = parse::<Resp<InstrumentsInfo>>("instruments_info_spot.json");
    let InstrumentsInfo::Spot { list, .. } = spot.result else {
        panic!("not a spot list");
    };
    assert!(list[0].lot_size_filter.max_limit_order_qty.is_some());
    assert!(list[0].lot_size_filter.max_market_order_qty.is_some());
}

/// Parse `ws/<name>` with `IncomingMessage::from_json` and check that the
/// `Deserialize` impl agrees and ignores no field.
fn parse_ws(name: &str) -> IncomingMessage {
    let name = format!("ws/{name}");
    let fast =
        IncomingMessage::from_json(&fixture(&name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert_eq!(fast, parse::<IncomingMessage>(&name), "{name}");
    fast
}

fn parse_topic(name: &str) -> TopicMessage {
    match parse_ws(name) {
        IncomingMessage::Topic(topic) => topic,
        other => panic!("{name}: not a private topic message: {other:?}"),
    }
}

#[test]
fn public_stream_messages_match_the_documentation() {
    let snapshot = |name: &str| match parse_ws(name) {
        IncomingMessage::Ticker(ticker) => match *ticker {
            TickerMsg::Snapshot { data, .. } => data,
            other => panic!("{name}: not a snapshot: {other:?}"),
        },
        other => panic!("{name}: not a ticker: {other:?}"),
    };
    let TickerSnapshot::Linear(perpetual) = snapshot("ticker_linear_perpetual.json") else {
        panic!("not a linear ticker");
    };
    assert!(perpetual.funding_rate.is_some());
    let TickerSnapshot::Linear(futures) = snapshot("ticker_linear_futures.json") else {
        panic!("not a linear ticker");
    };
    assert_eq!(futures.funding_rate, None);
    assert_eq!(futures.delivery_time, Some(1766736000000));
    assert!(matches!(
        snapshot("ticker_option.json"),
        TickerSnapshot::Option(_)
    ));
    assert!(matches!(
        snapshot("ticker_spot.json"),
        TickerSnapshot::Spot(_)
    ));

    assert!(matches!(
        parse_ws("public_trade.json"),
        IncomingMessage::Trade(_)
    ));
    assert!(matches!(parse_ws("kline.json"), IncomingMessage::KLine(_)));
    assert!(matches!(
        parse_ws("orderbook_snapshot.json"),
        IncomingMessage::Orderbook(_)
    ));
    assert!(matches!(
        parse_ws("orderbook_delta.json"),
        IncomingMessage::Orderbook(_)
    ));
    assert!(matches!(
        parse_ws("all_liquidation.json"),
        IncomingMessage::AllLiquidation(_)
    ));
}

#[test]
fn private_stream_messages_match_the_documentation() {
    assert!(matches!(parse_topic("order.json"), TopicMessage::Order(_)));
    assert!(matches!(
        parse_topic("execution.json"),
        TopicMessage::Execution(_)
    ));
    assert!(matches!(
        parse_topic("wallet.json"),
        TopicMessage::Wallet(_)
    ));
    assert!(matches!(
        parse_topic("greeks.json"),
        TopicMessage::Greeks(_)
    ));
    let TopicMessage::Position(position) = parse_topic("position.json") else {
        panic!("not a position message");
    };
    assert!(position.data[0].break_even_price.is_some());

    // `execution.fast` has no bare topic name, so only `from_json` parses
    // it; check its items strictly on their own.
    let json = fixture("ws/fast_execution.json");
    let message = IncomingMessage::from_json(&json).unwrap();
    assert!(matches!(
        message,
        IncomingMessage::Topic(TopicMessage::FastExecution(_))
    ));
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let (_, ignored): (Vec<FastExecutionMsg>, _) =
        bybit::__private::unmodelled_fields(&value["data"].to_string()).unwrap();
    assert!(ignored.is_empty(), "fields not modelled: {ignored:?}");
}

#[test]
fn command_replies_match_the_documentation() {
    for name in [
        "auth.json",
        "ping_reply.json",
        "ping_reply_with_req_id.json",
        "subscribe.json",
        "subscribe_with_req_id.json",
        "subscribe_private.json",
        "trade_pong.json",
    ] {
        assert!(
            matches!(parse_ws(name), IncomingMessage::Command(_)),
            "{name}"
        );
    }

    let IncomingMessage::CommandResp(option) = parse_ws("subscribe_option.json") else {
        panic!("not a COMMAND_RESP");
    };
    assert!(option.success);
    assert_eq!(
        option.data.success_topics,
        ["orderbook.100.BTC-6JAN23-18000-C"]
    );
}

#[test]
fn order_entry_replies_match_the_documentation() {
    /// Parse `json` (a reply's `data` or `retExtInfo`) as `T` strictly.
    fn strict<T: DeserializeOwned>(what: &str, json: &serde_json::Value) {
        let (_, ignored): (T, _) = bybit::__private::unmodelled_fields(&json.to_string())
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        assert!(
            ignored.is_empty(),
            "{what}: fields not modelled: {ignored:?}"
        );
    }
    let reply = |name: &str| match parse_ws(name) {
        IncomingMessage::TradeReply(reply) => reply,
        other => panic!("{name}: not an order entry reply: {other:?}"),
    };

    assert_eq!(reply("trade_auth.json").op, "auth");
    let create = reply("trade_order_create.json");
    strict::<PlaceOrderResponse>("order.create data", create.data.as_ref().unwrap());
    let batch = reply("trade_order_create_batch.json");
    strict::<List<PlaceOrderBatchResult>>("order.create-batch data", batch.data.as_ref().unwrap());
    strict::<RetExtInfo>(
        "order.create-batch retExtInfo",
        batch.ret_ext_info.as_ref().unwrap(),
    );
}

/// Parse `rest/<name>` as `Resp<T>`; describe the problem, if any.
fn check_rest<T: DeserializeOwned>(name: &str) -> Option<String> {
    let json = fixture(&format!("rest/{name}"));
    match bybit::__private::unmodelled_fields::<Resp<T>>(&json) {
        Ok((_, ignored)) if ignored.is_empty() => None,
        Ok((_, ignored)) => Some(format!("{name}: fields not modelled: {ignored:?}")),
        Err(e) => Some(format!("{name}: {e}")),
    }
}

/// The response example of every other REST endpoint the client calls
/// (`tests/fixtures/docs/rest/<method>.json`). The leveraged token
/// endpoints are left out: Bybit shut that API down.
#[test]
fn every_rest_endpoint_matches_the_documentation() {
    let problems: Vec<String> = [
        check_rest::<ServerTime>("get_server_time.json"),
        check_rest::<KLine>("get_kline.json"),
        check_rest::<PriceKLine>("get_mark_price_kline.json"),
        check_rest::<PriceKLine>("get_index_price_kline.json"),
        check_rest::<PriceKLine>("get_premium_index_price_kline.json"),
        check_rest::<Ticker>("get_tickers_0.json"),
        check_rest::<Ticker>("get_tickers_1.json"),
        check_rest::<Ticker>("get_tickers_2.json"),
        check_rest::<Orderbook>("get_orderbook.json"),
        check_rest::<Trade>("get_public_recent_trading_history.json"),
        check_rest::<FundingRateHistory>("get_funding_rate_history.json"),
        check_rest::<OpenInterest>("get_open_interest.json"),
        check_rest::<Vec<HistoricalVolatilityEntry>>("get_historical_volatility.json"),
        check_rest::<Insurance>("get_insurance.json"),
        check_rest::<RiskLimit>("get_risk_limit.json"),
        check_rest::<DeliveryPrice>("get_delivery_price.json"),
        check_rest::<PlaceOrderResponse>("place_order.json"),
        check_rest::<AmendOrderResponse>("amend_order.json"),
        check_rest::<CancelOrderResponse>("cancel_order.json"),
        check_rest::<CursorPagination<Order>>("get_open_closed_orders.json"),
        check_rest::<CancelAllOrdersResponse>("cancel_all_orders.json"),
        check_rest::<CursorPagination<Order>>("get_order_history.json"),
        check_rest::<List<PlaceOrderBatchResult>>("place_orders_batch.json"),
        check_rest::<List<AmendOrderBatchResult>>("amend_orders_batch.json"),
        check_rest::<List<CancelOrderBatchResult>>("cancel_orders_batch.json"),
        check_rest::<SpotBorrowCheck>("get_spot_borrow_check.json"),
        check_rest::<EmptyResult>("set_leverage.json"),
        check_rest::<EmptyResult>("set_trading_stop.json"),
        check_rest::<EmptyResult>("switch_cross_isolated_margin.json"),
        check_rest::<EmptyResult>("switch_position_mode.json"),
        check_rest::<EmptyResult>("set_auto_add_margin.json"),
        check_rest::<SetRiskLimitResponse>("set_risk_limit.json"),
        check_rest::<CursorPagination<ClosedPnl>>("get_closed_pnl.json"),
        check_rest::<CursorPagination<ExecutionEntry>>("get_execution_list.json"),
        check_rest::<CursorPagination<TransactionLog>>("get_transaction_log.json"),
        check_rest::<List<FeeRateEntry>>("get_fee_rate.json"),
        check_rest::<SetMarginModeResponse>("set_margin_mode.json"),
        check_rest::<UpgradeToUtaResult>("upgrade_to_uta.json"),
        check_rest::<CursorPagination<BorrowHistoryEntry>>("get_borrow_history.json"),
        check_rest::<List<CollateralInfoEntry>>("get_collateral_info.json"),
        check_rest::<APIKeyInformation>("get_api_key_information.json"),
        check_rest::<TransferResult>("internal_transfer.json"),
        check_rest::<CursorPagination<InternalTransferEntry>>("get_internal_transfer_records.json"),
        check_rest::<TransferResult>("universal_transfer.json"),
        check_rest::<CursorPagination<UniversalTransferEntry>>(
            "get_universal_transfer_records.json",
        ),
        check_rest::<List<String>>("get_transferable_coins.json"),
        check_rest::<EmptyResult>("save_transfer_sub_member.json"),
        check_rest::<TransferableSubMembers>("get_transferable_sub_members.json"),
        check_rest::<AccountCoinBalance>("get_account_coin_balance.json"),
        check_rest::<AssetInfoResult>("get_asset_info.json"),
        check_rest::<DepositRecords>("get_deposit_records.json"),
        check_rest::<DepositRecords>("get_sub_deposit_records.json"),
        check_rest::<DepositAddress>("get_deposit_address.json"),
        check_rest::<DepositAddress>("get_sub_deposit_address.json"),
        check_rest::<WithdrawRecords>("get_withdrawal_records.json"),
        check_rest::<WithdrawableAmountResult>("get_withdrawable_amount.json"),
        check_rest::<WithdrawResult>("withdraw.json"),
        check_rest::<CancelWithdrawalResult>("cancel_withdrawal.json"),
        check_rest::<ExchangeOrderRecords>("get_exchange_order_record.json"),
        check_rest::<CursorPagination<DeliveryRecord>>("get_delivery_record.json"),
        check_rest::<CursorPagination<SettlementRecord>>("get_settlement_record.json"),
        check_rest::<List<CoinGreeks>>("get_coin_greeks.json"),
        check_rest::<SwitchSpotMarginModeResult>("switch_spot_margin_mode.json"),
        check_rest::<EmptyResult>("set_spot_margin_leverage.json"),
    ]
    .into_iter()
    .flatten()
    .collect();
    assert!(problems.is_empty(), "{problems:#?}");
}
